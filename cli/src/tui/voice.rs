//! Voice input: record and transcribe with the commands the user configured
//! in `[runtime.voice]`.
//!
//! The CLI never touches the audio itself. `record` writes it to the file
//! named by `$SAKANA_VOICE_FILE`, and `transcribe` prints the text of that
//! file.

use std::future::Future;
use std::io::{PipeWriter, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sakanacode_core::project_config::load_runtime_section;
use sakanacode_core::transcript::new_session_id;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use super::ui;

const FILE_VAR: &str = "SAKANA_VOICE_FILE";

const STOP_GRACE: Duration = Duration::from_secs(3);

const RECORDING_LIMIT: Duration = Duration::from_secs(10 * 60);

const TRANSCRIPT_GRACE: Duration = Duration::from_secs(1);

const DETAIL_MAX_CHARS: usize = 200;

const DELETE_PASSES: usize = 3;
const DELETE_RETRY: Duration = Duration::from_millis(20);

/// The shell script around a command: `$0` is the command's config key, `$1`
/// the recording's directory, `$2` the command, which the script becomes.
///
/// A line on its stdin interrupts the command. The end of its stdin deletes
/// the recording and kills the process group.
const SUPERVISOR: &str = concat!(
    "exec 3<&0 </dev/null; ",
    "{ trap '' INT TERM; ",
    // Once. A second interrupt would end the clean-up of a recorder that
    // takes its time over the file, a Python `finally` for one.
    "while read -r line; do kill -INT 0; done; ",
    // Only the CLI holds the other end, so stdin ends however the CLI goes,
    // SIGKILL included. The commands are told to end a second before the
    // directory is emptied, so that they add nothing to it meanwhile.
    "kill -TERM 0; sleep 1; rm -rf -- \"$1\"; kill -KILL 0; ",
    "} <&3 3<&- >/dev/null 2>&1 & ",
    // No trap out here: an interrupt that arrives before the command is up
    // must end the script, not be lost with the microphone still on.
    //
    // Fd 9 holds the stderr pipe open until the last process has exited. A
    // shell in between can exit at the interrupt before the recorder has
    // finished the file, and the command may point its own stderr elsewhere.
    "exec 3<&-; exec sh -c \"$2\" \"$0\" 9>&2",
);

/// The `[runtime.voice]` section of the user's config.
#[derive(Clone, Debug, Deserialize)]
struct Commands {
    /// Records the microphone until interrupted.
    record: String,
    /// Prints the text of the recording.
    transcribe: String,
}

impl Commands {
    fn load(path: &Path) -> Result<Self, String> {
        let commands = load_runtime_section::<Self>(path, "voice").map_err(|e| {
            let e = e.to_string();
            let e: Vec<_> = e.lines().map(str::trim).collect();
            let e = e.join(" ");
            format!("· Voice input is off — {}: {}", path.display(), e.trim())
        })?;
        commands
            .filter(|c| !c.record.trim().is_empty() && !c.transcribe.trim().is_empty())
            .ok_or_else(|| {
                format!(
                    "· Voice input is off — to turn it on, set `record` and `transcribe` under \
                     [runtime.voice] in {}; the commands you choose decide whether audio leaves \
                     this machine",
                    path.display()
                )
            })
    }
}

#[derive(Clone, Debug)]
pub enum Phase {
    Recording,
    Stopping { kill_at: Instant },
    Transcribing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Transcribing,
    /// The dictation is over, with the transcript on one line or a notice
    /// that says what went wrong.
    Ended(Result<String, String>),
}

/// A dictation in progress. Dropping it kills whatever still runs and
/// deletes the recording.
pub struct Dictation {
    phase: Phase,
    command_started: Instant,
    discard_at: Instant,
    transcribe: String,
    // In drop order: nothing writes to the directory once it is removed.
    running: Running,
    recording: Recording,
}

impl Dictation {
    /// Start recording with the commands in the user-level config at
    /// `user_config`.
    ///
    /// # Errors
    ///
    /// A notice for the user when voice input is unavailable or not set up,
    /// or the recorder cannot be started.
    pub fn start(user_config: Option<&Path>) -> Result<Self, String> {
        if cfg!(windows) {
            return Err("· Voice input is not available on Windows yet".to_string());
        }
        let path = user_config
            .ok_or("· Voice input is off — it needs $SAKANA_HOME set to an absolute path")?;
        Self::record(Commands::load(path)?)
    }

    fn record(commands: Commands) -> Result<Self, String> {
        let start = || {
            let recording = Recording::new()?;
            // The recorder may still be finishing the file when the shell
            // around it has exited, so its output gets as long as it does.
            let running = Running::spawn("record", &commands.record, &recording, STOP_GRACE)?;
            Ok((recording, running))
        };
        let (recording, running) =
            start().map_err(|e: std::io::Error| failed(format!("could not record: {e}")))?;
        let now = Instant::now();
        Ok(Self {
            phase: Phase::Recording,
            command_started: now,
            discard_at: now + RECORDING_LIMIT,
            transcribe: commands.transcribe,
            running,
            recording,
        })
    }

    /// What the dictation is doing now.
    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    /// How long the current command has been running.
    pub fn elapsed(&self) -> Duration {
        self.command_started.elapsed()
    }

    /// Whether the recorder has begun to write the recording. What is said
    /// before that may be lost.
    pub fn has_begun(&self) -> bool {
        self.recording.has_begun()
    }

    /// Ask the recorder to stop, so that its recording is transcribed. Does
    /// nothing outside [`Phase::Recording`].
    pub fn finish(&mut self) {
        if matches!(self.phase, Phase::Recording) {
            self.running.interrupt();
            self.phase = Phase::Stopping {
                kill_at: Instant::now() + STOP_GRACE,
            };
        }
    }

    /// Wait for the dictation to move on. Cancel safe: a call dropped before
    /// it returns loses nothing. Not to be called again after
    /// [`Progress::Ended`].
    pub async fn next(&mut self) -> Progress {
        let deadline = match self.phase {
            Phase::Recording => Some(self.discard_at),
            Phase::Stopping { kill_at } => Some(kill_at),
            Phase::Transcribing => None,
        };
        let output = match deadline {
            Some(deadline) => self.running.output_by(deadline).await,
            None => Some((&mut self.running.output).await),
        };
        let Some(output) = output else {
            return Progress::Ended(Err(match self.phase {
                // Not transcribed: with a recognizer in the cloud, that would
                // send out minutes of a room nobody meant to record.
                Phase::Recording => format!(
                    "· Voice input stopped — a recording is discarded after {} minutes",
                    RECORDING_LIMIT.as_secs() / 60
                ),
                _ => failed(format!(
                    "`record` did not stop within {}s",
                    STOP_GRACE.as_secs()
                )),
            }));
        };
        let progress = match self.phase {
            Phase::Transcribing => transcript(output).map(|text| Progress::Ended(Ok(text))),
            Phase::Recording | Phase::Stopping { .. } => self
                .recorded(output)
                .and_then(|()| self.start_transcriber())
                .map(|()| Progress::Transcribing),
        };
        progress.unwrap_or_else(|notice| Progress::Ended(Err(notice)))
    }

    fn recorded(&self, output: std::io::Result<Output>) -> Result<(), String> {
        let output = output.map_err(|e| failed(format!("`record`: {e}")))?;
        // A recorder stopped on request may still report the interrupt as an
        // error, as ffmpeg and arecord do, or die of it before it was up.
        let asked = matches!(self.phase, Phase::Stopping { .. });
        if !asked && !output.status.success() {
            return Err(command_failed("record", output.status, &output.stderr));
        }
        if !self.recording.has_begun() {
            let what = format!("`record` wrote nothing to ${FILE_VAR}");
            return Err(failed(match error_line("record", &output.stderr) {
                Some(detail) => format!("{what}: {detail}"),
                None => what,
            }));
        }
        Ok(())
    }

    fn start_transcriber(&mut self) -> Result<(), String> {
        let grace = TRANSCRIPT_GRACE;
        self.running = Running::spawn("transcribe", &self.transcribe, &self.recording, grace)
            .map_err(|e| failed(format!("could not transcribe: {e}")))?;
        self.phase = Phase::Transcribing;
        self.command_started = Instant::now();
        Ok(())
    }
}

fn transcript(output: std::io::Result<Output>) -> Result<String, String> {
    let output = output.map_err(|e| failed(format!("`transcribe`: {e}")))?;
    if !output.status.success() {
        return Err(command_failed("transcribe", output.status, &output.stderr));
    }
    let text = one_line(&String::from_utf8_lossy(&output.stdout));
    // A recognizer given room noise can print a lone full stop.
    if !text.chars().any(char::is_alphanumeric) {
        return Err(
            "· No speech recognized — check the microphone, and that this terminal may use it"
                .to_string(),
        );
    }
    Ok(text)
}

fn failed(what: String) -> String {
    format!("· Voice input failed — {what}")
}

fn command_failed(name: &str, status: ExitStatus, stderr: &[u8]) -> String {
    failed(match error_line(name, stderr) {
        Some(detail) => format!("`{name}`: {detail} ({status})"),
        None => format!("`{name}` ended with {status}"),
    })
}

fn error_line(name: &str, stderr: &[u8]) -> Option<String> {
    let stderr = String::from_utf8_lossy(stderr);
    let lines: Vec<_> = stderr
        .lines()
        .map(|line| without_controls(&ui::printable(line)))
        .filter(|line| !line.trim().is_empty())
        .collect();
    // A command that prints its usage after the error, as whisper-cli does
    // for a missing model, said the error just before it.
    let usage = lines.iter().position(|line| {
        let line = line.trim_start().as_bytes();
        line.len() >= 6 && line[..6].eq_ignore_ascii_case(b"usage:")
    });
    let line = match usage {
        Some(at) if at > 0 => &lines[at - 1],
        _ => lines.last()?,
    };
    // The shell's own errors open with its `$0`, which is `name` again.
    let line = line.trim();
    let line = line.strip_prefix(&format!("{name}: ")).unwrap_or(line);
    Some(line.chars().take(DETAIL_MAX_CHARS).collect())
}

/// Whether two words that meet at these characters are written with a space
/// between them.
pub fn spaced(before: char, after: char) -> bool {
    // Japanese and Chinese are written without spaces; Korean, as wide on
    // screen, is not.
    let spaceless = |c: char| {
        let hangul = ('\u{ac00}'..='\u{d7a3}').contains(&c);
        ui::cols(c.encode_utf8(&mut [0; 4])) == 2 && !hangul
    };
    !spaceless(before) && !spaceless(after)
}

fn one_line(text: &str) -> String {
    // A line is the recognizer's segment, not the speaker's.
    let mut out = String::new();
    for line in text.lines() {
        let line = without_controls(&line.replace('\t', " "));
        let line = line.trim();
        if let (Some(before), Some(after)) = (out.chars().last(), line.chars().next()) {
            if spaced(before, after) {
                out.push(' ');
            }
        }
        out.push_str(line);
    }
    out
}

fn without_controls(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// The directory of one recording, private to the user and deleted on drop.
#[derive(Debug)]
struct Recording(PathBuf);

impl Recording {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("sakana-voice-{}", new_session_id()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&dir)?;
        Ok(Self(dir))
    }

    fn file(&self) -> PathBuf {
        self.0.join("recording.wav")
    }

    fn has_begun(&self) -> bool {
        self.file().metadata().is_ok_and(|m| m.len() > 0)
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // The kill that came first lands asynchronously: a command caught
        // inside a system call can still add a file while a pass empties the
        // directory, so a failed pass is tried again.
        for pass in 0..DELETE_PASSES {
            if pass > 0 {
                std::thread::sleep(DELETE_RETRY);
            }
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) => {}
            }
        }
        log::warn!("cannot delete the recording in {}", self.0.display());
    }
}

/// A configured command under its [`SUPERVISOR`]. Dropping it kills both and
/// everything the command started.
struct Running {
    // In drop order: once the group is dead, nothing is left to take the
    // closing pipe for the end of the CLI and delete the recording.
    _group: ProcessGroup,
    control: PipeWriter,
    /// Resolves when the command has exited AND every process holding its
    /// output has too, or has had the grace given to [`Running::spawn`] to.
    output: Pin<Box<dyn Future<Output = std::io::Result<Output>> + Send>>,
    exited: Arc<AtomicBool>,
}

impl Running {
    fn spawn(
        name: &str,
        command: &str,
        recording: &Recording,
        grace: Duration,
    ) -> std::io::Result<Self> {
        let (stdin, control) = std::io::pipe()?;
        let mut cmd = Command::new("sh");
        cmd.args(["-c", SUPERVISOR, name])
            .arg(&recording.0)
            .arg(command)
            // Not the workspace, where a cloned repository could plant a
            // program or module that the command picks up.
            .current_dir(&recording.0)
            .env(FILE_VAR, recording.file())
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A session of its own: a process group to signal, and no controlling
        // terminal for a password prompt to open.
        // SAFETY: `setsid` is async-signal-safe and the closure allocates nothing.
        #[cfg(unix)]
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        let exited = Arc::new(AtomicBool::new(false));
        Ok(Self {
            _group: ProcessGroup(child.id()),
            control,
            output: Box::pin(output_of(child, Arc::clone(&exited), grace)),
            exited,
        })
    }

    /// The command's output, or `None` when the command still runs at
    /// `deadline`.
    async fn output_by(&mut self, deadline: Instant) -> Option<std::io::Result<Output>> {
        match tokio::time::timeout_at(deadline.into(), &mut self.output).await {
            Ok(output) => Some(output),
            // Only its output is still held, and that wait has its own end.
            Err(_) if self.exited.load(Ordering::Relaxed) => Some((&mut self.output).await),
            Err(_) => None,
        }
    }

    fn interrupt(&mut self) {
        // Fails only when the supervisor is gone, and the command with it.
        let _ = self.control.write_all(b"\n");
    }
}

async fn output_of(
    mut child: Child,
    exited: Arc<AtomicBool>,
    grace: Duration,
) -> std::io::Result<Output> {
    let mut pipes = (child.stdout.take(), child.stderr.take());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut status = None;
    // A helper the command left running, a model server say, can hold the
    // pipes open for good. It must not hold the dictation with them.
    let held = tokio::time::sleep(grace);
    tokio::pin!(held);
    while status.is_none() || pipes.0.is_some() || pipes.1.is_some() {
        tokio::select! {
            ended = child.wait(), if status.is_none() => {
                status = Some(ended?);
                exited.store(true, Ordering::Relaxed);
                held.as_mut().reset(tokio::time::Instant::now() + grace);
            }
            read = async { pipes.0.as_mut().expect("guarded").read_buf(&mut stdout).await },
                if pipes.0.is_some() =>
            {
                if read? == 0 {
                    pipes.0 = None;
                }
            }
            read = async { pipes.1.as_mut().expect("guarded").read_buf(&mut stderr).await },
                if pipes.1.is_some() =>
            {
                if read? == 0 {
                    pipes.1 = None;
                }
            }
            () = &mut held, if status.is_some() => break,
        }
    }
    let status = status.expect("the loop ends after the exit");
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// The process group led by this pid, killed on drop.
#[derive(Debug)]
struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let Some(leader) = self.0 else { return };
        #[cfg(unix)]
        if let Ok(pgid) = libc::pid_t::try_from(leader) {
            // SAFETY: a plain syscall. The supervisor's watcher is in the group
            // until now, so the id cannot have passed to another one.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
        #[cfg(not(unix))]
        let _ = leader;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const VICTIM_VAR: &str = "SAKANA_VOICE_TEST_VICTIM";

    const PATIENCE: Duration = Duration::from_secs(30);

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting: {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn script(dir: &Path, on_interrupt: &str) -> PathBuf {
        let script = dir.join("program.sh");
        // Nothing runs in the foreground once the trap is set. bash 3.2, the
        // `sh` of macOS, now and then misses an interrupt that arrives while a
        // script loops over foreground commands.
        //
        // It ends with `dir` too, so a failed test leaves nothing running.
        let body = format!(
            "trap '{on_interrupt}' INT\n\
             echo $$ >'{dir}/pid'\n\
             : >'{dir}/up'\n\
             while [ -e '{dir}/pid' ]; do sleep 0.02 & wait $!; done\n",
            dir = dir.display()
        );
        std::fs::write(&script, body).unwrap();
        script
    }

    fn behind_a_shell(dir: &Path, on_interrupt: &str) -> String {
        let script = script(dir, on_interrupt);
        // Not the last command, so the shell cannot become the program.
        format!("true; sh '{}'; exit $?", script.display())
    }

    async fn pid_in(dir: &Path) -> libc::pid_t {
        until("the program is up", || dir.join("up").exists()).await;
        let pid = std::fs::read_to_string(dir.join("pid")).unwrap();
        pid.trim().parse().unwrap()
    }

    async fn assert_stops(pid: libc::pid_t) {
        // SAFETY: signal 0 only asks whether the process exists.
        until("the program is gone", || unsafe { libc::kill(pid, 0) } != 0).await;
    }

    fn dictation(record: &str, transcribe: &str) -> Dictation {
        Dictation::record(Commands {
            record: record.to_string(),
            transcribe: transcribe.to_string(),
        })
        .unwrap()
    }

    async fn next(dictation: &mut Dictation) -> Progress {
        tokio::time::timeout(PATIENCE, dictation.next())
            .await
            .expect("the dictation moves on")
    }

    async fn result_of(record: &str, transcribe: &str) -> Result<String, String> {
        let mut dictation = dictation(record, transcribe);
        let dir = dictation.recording.0.clone();
        let result = loop {
            if let Progress::Ended(result) = next(&mut dictation).await {
                break result;
            }
        };
        drop(dictation);
        assert!(!dir.exists(), "no recording left by {record:?}");
        result
    }

    const SPEAK: &str = "printf hello >\"$SAKANA_VOICE_FILE\"";
    const REPEAT: &str = "cat \"$SAKANA_VOICE_FILE\"";

    #[tokio::test]
    async fn finishing_transcribes_what_the_recorder_wrote_on_its_way_out() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = behind_a_shell(dir.path(), &format!("sleep 0.2; {SPEAK}; exit 255"));
        let mut dictation = dictation(&recorder, REPEAT);
        let recording = dictation.recording.0.clone();
        let pid = pid_in(dir.path()).await;

        dictation.finish();
        dictation.finish();
        assert_eq!(next(&mut dictation).await, Progress::Transcribing);
        assert_stops(pid).await;
        let end = Progress::Ended(Ok("hello".to_string()));
        assert_eq!(next(&mut dictation).await, end);

        assert!(recording.exists());
        drop(dictation);
        assert!(!recording.exists(), "the recording is deleted");
    }

    #[tokio::test]
    async fn a_stop_right_after_the_start_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        // The recorder is the command itself. A shell in between can lose an
        // interrupt that arrives while it starts the recorder.
        let recorder = script(dir.path(), &format!("{SPEAK}; exit 0"));
        let mut dictation = dictation(&format!("sh '{}'", recorder.display()), REPEAT);
        dictation.finish();
        let end = loop {
            if let Progress::Ended(end) = next(&mut dictation).await {
                break end;
            }
        };
        // The stop races the shell bringing the recorder up, so there may or
        // may not be a recording.
        match end {
            Ok(text) => assert_eq!(text, "hello"),
            Err(notice) => assert!(notice.contains("wrote nothing"), "{notice}"),
        }
    }

    /// The shell is gone at the interrupt, and the recorder needs longer for
    /// the file than a transcriber's output gets.
    #[tokio::test]
    async fn a_recorder_that_outlives_its_shell_gets_to_finish_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("recorder.sh");
        let up = dir.path().join("up");
        let body = format!(
            ": >'{}'\nwhile kill -0 $PPID 2>/dev/null; do sleep 0.02; done\nsleep 1.5\n{SPEAK}\n",
            up.display()
        );
        std::fs::write(&script, body).unwrap();
        let record = format!("trap 'exit 0' INT; sh '{}' & wait", script.display());
        let mut dictation = dictation(&record, REPEAT);
        until("the recorder is up", || up.exists()).await;
        dictation.finish();
        assert_eq!(next(&mut dictation).await, Progress::Transcribing);
        let end = Progress::Ended(Ok("hello".to_string()));
        assert_eq!(next(&mut dictation).await, end);
    }

    /// As a Python recorder does that saves the file in a `finally`.
    #[tokio::test]
    async fn a_recorder_whose_clean_up_a_second_interrupt_would_end_gets_only_one() {
        let dir = tempfile::tempdir().unwrap();
        // The write depends on a step that a second interrupt would kill.
        let slowly = format!("sleep 1.5 && {SPEAK}; exit 0");
        let mut dictation = dictation(&behind_a_shell(dir.path(), &slowly), REPEAT);
        pid_in(dir.path()).await;
        dictation.finish();
        assert_eq!(next(&mut dictation).await, Progress::Transcribing);
        let end = Progress::Ended(Ok("hello".to_string()));
        assert_eq!(next(&mut dictation).await, end);
    }

    #[tokio::test]
    async fn a_recording_left_alone_is_discarded_at_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = behind_a_shell(dir.path(), &format!("{SPEAK}; exit 0"));
        let mut dictation = dictation(&recorder, "touch transcribed");
        let recording = dictation.recording.0.clone();
        let pid = pid_in(dir.path()).await;
        dictation.discard_at = Instant::now();
        let Progress::Ended(Err(notice)) = next(&mut dictation).await else {
            panic!("no transcript of a recording nobody finished");
        };
        assert!(notice.contains("10 minutes"), "{notice}");
        assert!(!recording.join("transcribed").exists());
        drop(dictation);
        assert!(!recording.exists());
        assert_stops(pid).await;
    }

    #[tokio::test]
    async fn a_helper_left_running_does_not_hold_the_dictation() {
        let helper = "sleep 600 </dev/null >/dev/null 2>&1 &";
        let (record, transcribe) = (format!("{helper} {SPEAK}"), format!("{helper} {REPEAT}"));
        let by_itself = result_of(&record, &transcribe).await;
        assert_eq!(by_itself.as_deref(), Ok("hello"));

        let dir = tempfile::tempdir().unwrap();
        let stopped = behind_a_shell(dir.path(), &format!("{SPEAK}; exit 0"));
        let mut dictation = dictation(&format!("{helper} {stopped}"), REPEAT);
        pid_in(dir.path()).await;
        dictation.finish();
        assert_eq!(next(&mut dictation).await, Progress::Transcribing);
    }

    #[tokio::test]
    async fn a_recorder_that_ends_by_itself_is_transcribed() {
        assert_eq!(result_of(SPEAK, REPEAT).await.as_deref(), Ok("hello"));
    }

    #[tokio::test]
    async fn every_failure_is_one_line_that_says_what_failed() {
        let quiet = "echo '  '; echo";
        for (record, transcribe, says) in [
            ("no-such-recorder -q", REPEAT, vec!["record", "no-such-rec"]),
            (
                "echo starting >&2; printf 'no \\033[1mmicrophone\\n\\n' >&2; exit 2",
                REPEAT,
                vec!["`record`: no [1mmicrophone (exit status: 2)"],
            ),
            (&format!("{SPEAK}; exit 3"), REPEAT, vec!["record", "3"]),
            ("true", REPEAT, vec!["record", "nothing"]),
            (SPEAK, "no-such-model", vec!["transcribe", "no-such-model"]),
            (
                SPEAK,
                "echo partial; echo 'bad model' >&2; exit 1",
                vec!["`transcribe`: bad model"],
            ),
            (
                SPEAK,
                "printf 'error: no model\\n\\nUsage: x [options]\\n  -h  help\\n' >&2; exit 3",
                vec!["`transcribe`: error: no model (exit status: 3)"],
            ),
            (
                SPEAK,
                "printf 'usage: x [-h]\\nx: error: bad flag\\n' >&2; exit 2",
                vec!["`transcribe`: x: error: bad flag (exit status: 2)"],
            ),
            (SPEAK, quiet, vec!["No speech"]),
            (SPEAK, "echo ' . '; echo '。'", vec!["No speech"]),
        ] {
            let notice = result_of(record, transcribe).await.unwrap_err();
            assert!(!notice.contains(char::is_control), "{notice:?}");
            for part in says {
                assert!(notice.contains(part), "{part:?} in {notice:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_recorder_that_ignores_the_stop_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let mut dictation = dictation(&behind_a_shell(dir.path(), ""), REPEAT);
        let pid = pid_in(dir.path()).await;
        dictation.finish();
        let Progress::Ended(Err(notice)) = next(&mut dictation).await else {
            panic!("no transcript of an unfinished file");
        };
        assert!(notice.contains("did not stop"), "{notice}");
        drop(dictation);
        assert_stops(pid).await;
    }

    #[tokio::test]
    async fn dropping_stops_either_command_and_deletes_the_recording() {
        for transcribing in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let endless = behind_a_shell(dir.path(), "");
            let mut dictation = if transcribing {
                dictation(SPEAK, &endless)
            } else {
                dictation(&endless, REPEAT)
            };
            if transcribing {
                assert_eq!(next(&mut dictation).await, Progress::Transcribing);
            }
            let recording = dictation.recording.0.clone();
            let pid = pid_in(dir.path()).await;
            assert!(recording.exists());
            // What keeps a command off the CLI's terminal, also where the test
            // run has no terminal to try it with.
            // SAFETY: plain syscalls that only read.
            let (session, ours) = unsafe { (libc::getsid(pid), libc::getsid(0)) };
            assert!(session > 0, "the command runs");
            assert_ne!(session, ours, "the command is in a session of its own");

            drop(dictation);
            assert!(!recording.exists());
            assert_stops(pid).await;
        }
    }

    /// Not a test by itself: the CLI that
    /// [`a_killed_cli_takes_the_recorder_and_the_recording_with_it`] kills.
    #[tokio::test]
    async fn victim() {
        let Some(dir) = std::env::var_os(VICTIM_VAR) else {
            return;
        };
        let dir = PathBuf::from(dir);
        script(&dir, "");
        let keeps_adding_files = format!(
            "sh '{}/program.sh' & i=0; while :; do i=$((i+1)); : >\"$SAKANA_VOICE_FILE.$i\"; done",
            dir.display()
        );
        let dictation = dictation(&keeps_adding_files, REPEAT);
        std::fs::write(
            dir.join("recording"),
            dictation.recording.0.to_str().unwrap(),
        )
        .unwrap();
        pid_in(&dir).await;
        std::fs::write(dir.join("ready"), "").unwrap();
        tokio::time::sleep(PATIENCE * 2).await;
    }

    #[tokio::test]
    async fn a_killed_cli_takes_the_recorder_and_the_recording_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let mut cli = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::victim")])
            .env(VICTIM_VAR, dir.path())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        until("it records", || dir.path().join("ready").exists()).await;
        let recording = std::fs::read_to_string(dir.path().join("recording")).unwrap();
        assert!(Path::new(&recording).exists());

        cli.kill().await.unwrap();
        assert_stops(pid_in(dir.path()).await).await;
        until("the recording is deleted", || {
            !Path::new(&recording).exists()
        })
        .await;
    }

    #[tokio::test]
    async fn the_commands_have_no_terminal_and_run_beside_the_recording() {
        let probe = "cat; if (: </dev/tty) 2>/dev/null; then echo tty; fi; ls";
        let record = format!("{{ {probe}; }} >\"$SAKANA_VOICE_FILE\"");
        assert_eq!(
            result_of(&record, &format!("{REPEAT}; echo then; {probe}")).await,
            Ok("recording.wav then recording.wav".to_string())
        );
    }

    #[test]
    fn segments_join_as_the_language_writes_them() {
        for (printed, text) in [
            (
                "\n Fix the login bug,\n then run the tests.\n",
                "Fix the login bug, then run the tests.",
            ),
            ("認証の処理を\n直して。\n", "認証の処理を直して。"),
            (
                "この\nPolicy module を\nrefactor して",
                "このPolicy module をrefactor して",
            ),
            ("로그인 버그를\n고쳐 줘", "로그인 버그를 고쳐 줘"),
            ("one\r\n\r\ntwo\x07", "one two"),
            ("tab\tbetween", "tab between"),
            (" \n", ""),
        ] {
            assert_eq!(one_line(printed), text);
        }
    }

    #[test]
    fn the_user_guide_example_is_a_config_this_reads() {
        let example = |guide: &str| {
            let block = guide
                .split("```toml\n")
                .find(|block| block.starts_with("[runtime.voice]"))
                .expect("a [runtime.voice] example");
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("config.toml");
            std::fs::write(&path, block.split("```").next().unwrap()).unwrap();
            let commands = Commands::load(&path).unwrap();
            (commands.record, commands.transcribe)
        };
        let english = example(include_str!("../../../docs/USER_GUIDE.md"));
        assert_eq!(
            english,
            example(include_str!("../../../docs/USER_GUIDE_JA.md"))
        );
        for command in [&english.0, &english.1] {
            let parsed = std::process::Command::new("sh")
                .args(["-n", "-c", command])
                .status()
                .unwrap();
            assert!(parsed.success(), "{command}");
            assert!(command.contains(&format!("\"${FILE_VAR}\"")), "{command}");
        }
    }
}
