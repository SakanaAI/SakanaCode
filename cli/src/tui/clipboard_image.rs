//! The image on the system clipboard, read as a PNG.

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

/// How long reading the clipboard may take. A reader waits for the program that
/// owns the clipboard, which may hang, and the UI waits with it.
const READ_LIMIT: Duration = Duration::from_secs(5);

/// JavaScript for `osascript`: write the clipboard's image to stdout as a PNG,
/// or nothing when it holds none. A copied file counts as none, so that a
/// picture beside it, such as its icon, is not taken for the image in it.
const SCRIPT: &str = include_str!("clipboard_image.js");

/// Programs that read a Linux clipboard, in the order they are asked. The types
/// are listed first: asked for a PNG, `xclip` can hand over text or a copied
/// file's path as if it were one.
const LINUX_READERS: [Reader; 2] = [
    Reader {
        program: "wl-paste",
        list: &["--list-types"],
        fetch: &["--type", "image/png"],
        // Up to 2.1, and from 2.2 on.
        nothing_copied: &["No selection", "Nothing is copied"],
    },
    Reader {
        program: "xclip",
        list: &["-selection", "clipboard", "-t", "TARGETS", "-o"],
        fetch: &["-selection", "clipboard", "-t", "image/png", "-o"],
        nothing_copied: &["Error: target TARGETS not available"],
    },
];

/// A program that reads the clipboard: its arguments to list the types on it,
/// one a line, and to write the PNG to stdout, and the errors by which it says
/// that nothing was copied yet.
#[derive(Clone, Debug)]
struct Reader {
    program: &'static str,
    list: &'static [&'static str],
    fetch: &'static [&'static str],
    nothing_copied: &'static [&'static str],
}

/// Why a program gave no answer.
#[derive(Clone, Debug)]
enum Failure {
    NotInstalled,
    TimedOut,
    /// It exited with an error and did not say why.
    Exited(ExitStatus),
    /// The reason it gave, or the system did.
    Said(String),
}

impl Failure {
    fn notice(&self, program: &str) -> String {
        match self {
            Self::NotInstalled => format!("{program} is not installed"),
            Self::TimedOut => format!(
                "{program} was stopped, because the read took longer than {} seconds",
                READ_LIMIT.as_secs()
            ),
            Self::Exited(status) => format!("{program} exited with {status}"),
            Self::Said(reason) => format!("{program}: {reason}"),
        }
    }
}

/// The image on the system clipboard, or `None` when it holds none. The bytes
/// are what the reading program gave out, unchecked. The error is a notice for
/// the user.
pub(super) fn read() -> Result<Option<Vec<u8>>, String> {
    let deadline = Instant::now() + READ_LIMIT;
    read_on(std::env::consts::OS, |program, args| {
        let left = deadline.saturating_duration_since(Instant::now());
        output_within(Command::new(program).args(args), left)
    })
}

/// Run `command` for at most `limit` and return its output.
///
/// When the time is up it stops the program, on Unix with its process group,
/// and fails with [`io::ErrorKind::TimedOut`].
fn output_within(command: &mut Command, limit: Duration) -> io::Result<Output> {
    let deadline = Instant::now() + limit;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    bound(command, limit);
    let mut child = command.spawn()?;
    let output = output_by(&mut child, deadline);
    if output.is_err() {
        // `wl-paste` leaves the copying to a `cat`, which would go on waiting.
        // The group goes first: its number is only sure to be ours until the
        // program is reaped.
        #[cfg(unix)]
        if let Ok(group) = libc::pid_t::try_from(child.id()) {
            // SAFETY: a plain syscall. ESRCH means the group is already empty.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    output
}

/// Bound the time that the program of `command` can run.
///
/// It gets a process group of its own, which [`output_within`] stops, and an
/// alarm that ends it soon after `limit` when the CLI is gone by then.
#[cfg(unix)]
fn bound(command: &mut Command, limit: Duration) {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
    // At least a second more than the limit, so that the CLI stops the program
    // first and can say so.
    let seconds = limit.as_secs_f64().ceil() as libc::c_uint + 1;
    // The alarm stays through the `exec`, but a process that the program starts
    // gets none. So the `cat` that `wl-paste` leaves the copying to can outlive
    // the CLI.
    // SAFETY: the closure runs between the `fork` and the `exec`, and calls
    // nothing but `alarm`, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            libc::alarm(seconds);
            Ok(())
        });
    }
}

/// The output of `child` once it exited, or an error at the `deadline`.
fn output_by(child: &mut Child, deadline: Instant) -> io::Result<Output> {
    let stdout = read_aside(child.stdout.take())?;
    let stderr = read_aside(child.stderr.take())?;
    // The threads are not joined: a program that left the group could hold a
    // pipe open for good.
    let read = |pipe: Receiver<io::Result<Vec<u8>>>| {
        pipe.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| io::ErrorKind::TimedOut)?
    };
    let (stdout, stderr) = (read(stdout)?, read(stderr)?);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // A program whose pipes are closed is as a rule about to exit.
        thread::sleep(Duration::from_millis(1));
    }
}

/// Read `pipe` to its end on a thread, which sends what it read.
fn read_aside(
    pipe: Option<impl Read + Send + 'static>,
) -> io::Result<Receiver<io::Result<Vec<u8>>>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        let read = pipe.map_or(Ok(0), |mut pipe| pipe.read_to_end(&mut bytes));
        // Nobody listens any more after the deadline.
        let _ = tx.send(read.map(|_| bytes));
    })?;
    Ok(rx)
}

/// [`read`] on the system `os`, with `run` to run a program with its arguments.
fn read_on(
    os: &str,
    mut run: impl FnMut(&str, &[&str]) -> io::Result<Output>,
) -> Result<Option<Vec<u8>>, String> {
    let mut ask = |program: &str, args: &[&str]| stdout_of(run(program, args));
    match os {
        "macos" => match ask("osascript", &["-l", "JavaScript", "-e", SCRIPT]) {
            Ok(bytes) if bytes.is_empty() => Ok(None),
            Ok(bytes) => Ok(Some(bytes)),
            Err(failure) => Err(could_not_read(&failure.notice("osascript"))),
        },
        "linux" => {
            let mut failures = Vec::new();
            for reader in &LINUX_READERS {
                let read = ask(reader.program, reader.list).and_then(|types| {
                    let types = String::from_utf8_lossy(&types);
                    if !types.lines().any(|kind| kind.trim() == "image/png") {
                        return Ok(None);
                    }
                    ask(reader.program, reader.fetch).map(Some)
                });
                match read {
                    Ok(image) => return Ok(image),
                    Err(Failure::Said(words))
                        if reader.nothing_copied.contains(&words.as_str()) =>
                    {
                        return Ok(None);
                    }
                    Err(failure) => {
                        failures.push(failure.notice(reader.program));
                        // The read has no time left for another program.
                        if matches!(failure, Failure::TimedOut) {
                            break;
                        }
                    }
                }
            }
            Err(could_not_read(&failures.join("; ")))
        }
        _ => Err("Pasting an image works on macOS and Linux only for now".to_owned()),
    }
}

/// The notice for a read that failed for `reason`.
fn could_not_read(reason: &str) -> String {
    format!("Could not read the clipboard: {reason}")
}

/// What a program that `ran` wrote to stdout, or why it failed.
fn stdout_of(ran: io::Result<Output>) -> Result<Vec<u8>, Failure> {
    let output = ran.map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Failure::NotInstalled,
        io::ErrorKind::TimedOut => Failure::TimedOut,
        _ => Failure::Said(e.to_string()),
    })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(match stderr.trim() {
        "" => Failure::Exited(output.status),
        reason => Failure::Said(reason.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the reading programs give out for an image here. It is not UTF-8,
    /// so a read that takes it for text would change it.
    #[cfg(unix)]
    const IMAGE: &[u8] = b"\x89\xff\0\x1a";
    /// The script that writes [`IMAGE`] to stdout.
    #[cfg(unix)]
    const PUTS_IMAGE: &str = r"printf '\211\377\000\032'";
    #[cfg(unix)]
    const HANGS: &str = "sleep 60";
    /// The limit of a program that hangs.
    #[cfg(unix)]
    const SHORT: Duration = Duration::from_millis(200);
    /// The limit of a program that answers, which a busy machine may slow down.
    #[cfg(unix)]
    const LONG: Duration = Duration::from_secs(120);

    /// Read the clipboard on `os`, where a shell script stands in for each
    /// command line in `scripts` and no other program is installed. Only
    /// [`HANGS`] runs out of time. Returns what was read, and the command
    /// lines that were asked.
    #[cfg(unix)]
    fn read_with(
        os: &str,
        scripts: &[(&str, &str)],
    ) -> (Result<Option<Vec<u8>>, String>, Vec<String>) {
        let mut asked = Vec::new();
        let read = read_on(os, |program, args| {
            let line = [&[program], args].concat().join(" ");
            let script = scripts.iter().find(|(start, _)| line.starts_with(start));
            asked.push(line);
            let (_, script) = script.ok_or(io::ErrorKind::NotFound)?;
            let limit = if *script == HANGS { SHORT } else { LONG };
            output_within(Command::new("sh").args(["-c", script]), limit)
        });
        (read, asked)
    }

    #[cfg(unix)]
    #[test]
    fn what_osascript_puts_out_is_an_image_none_or_an_error() {
        let read = |script: &str| read_with("macos", &[("osascript -l JavaScript -e", script)]).0;
        assert_eq!(read(PUTS_IMAGE), Ok(Some(IMAGE.to_vec())));
        assert_eq!(read("true"), Ok(None));
        assert_eq!(
            read("echo ' no display ' >&2; exit 1"),
            Err("Could not read the clipboard: osascript: no display".to_owned())
        );
        let silent = read("exit 3").unwrap_err();
        assert!(
            silent.contains("osascript exited") && silent.contains('3'),
            "{silent}"
        );
    }

    #[cfg(unix)]
    const WL_LIST: &str = "wl-paste --list-types";
    #[cfg(unix)]
    const WL_FETCH: &str = "wl-paste --type image/png";
    #[cfg(unix)]
    const X_LIST: &str = "xclip -selection clipboard -t TARGETS -o";
    #[cfg(unix)]
    const X_FETCH: &str = "xclip -selection clipboard -t image/png -o";

    #[cfg(unix)]
    #[test]
    fn linux_takes_the_png_of_the_first_tool_that_answers() {
        let listed = "printf 'TARGETS\nimage/png\n'";
        let no_display = "echo 'Failed to connect to a Wayland server' >&2; exit 1";

        let both = [
            (WL_LIST, "echo image/png"),
            (WL_FETCH, PUTS_IMAGE),
            (X_LIST, "echo image/png"),
            (X_FETCH, "echo other"),
        ];
        let (read, asked) = read_with("linux", &both);
        assert_eq!(read, Ok(Some(IMAGE.to_vec())));
        assert_eq!(asked, [WL_LIST, WL_FETCH]);

        // Not installed, or no Wayland, or no answer to the second question.
        for wayland in [
            &[][..],
            &[(WL_LIST, no_display)],
            &[(WL_LIST, "echo image/png"), (WL_FETCH, "exit 1")],
        ] {
            let scripts = [wayland, &[(X_LIST, listed), (X_FETCH, PUTS_IMAGE)]].concat();
            let (read, asked) = read_with("linux", &scripts);
            assert_eq!(read, Ok(Some(IMAGE.to_vec())), "{wayland:?}");
            assert_eq!(asked[asked.len() - 2..], [X_LIST, X_FETCH]);
        }
    }

    /// `xclip` can answer a request for a PNG with text, so only the list tells
    /// that there is none. A list is an answer: nobody else is asked.
    #[cfg(unix)]
    #[test]
    fn linux_takes_no_image_from_a_clipboard_that_lists_no_png() {
        let x = [(X_LIST, "echo image/png"), (X_FETCH, PUTS_IMAGE)];
        let text = "printf 'text/plain\nimage/pngx\nUTF8_STRING\n'";
        let wayland = [&[(WL_LIST, text), (WL_FETCH, PUTS_IMAGE)], &x[..]].concat();
        assert_eq!(
            read_with("linux", &wayland),
            (Ok(None), vec![WL_LIST.to_owned()])
        );

        let copied_file = "printf 'TARGETS\nx-special/gnome-copied-files\n'";
        let (read, asked) = read_with("linux", &[(X_LIST, copied_file), x[1]]);
        assert_eq!(read, Ok(None));
        assert_eq!(asked, [WL_LIST, X_LIST]);
    }

    #[cfg(unix)]
    #[test]
    fn linux_names_every_tool_that_failed_and_why() {
        assert_eq!(
            read_with("linux", &[]).0,
            Err(
                "Could not read the clipboard: wl-paste is not installed; xclip is not installed"
                    .to_owned()
            )
        );
        let x = "echo \"Error: Can't open display: :77\" >&2; exit 1";
        assert_eq!(
            read_with("linux", &[(WL_LIST, "echo No such seat >&2; exit 1"), (X_LIST, x)]).0,
            Err("Could not read the clipboard: wl-paste: No such seat; xclip: Error: Can't open display: :77".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_takes_no_image_from_a_clipboard_that_was_never_filled() {
        let x = (
            X_LIST,
            "echo 'Error: target TARGETS not available' >&2; exit 1",
        );
        for words in ["No selection", "Nothing is copied"] {
            let wayland = format!("echo {words} >&2; exit 1");
            assert_eq!(
                read_with("linux", &[(WL_LIST, &wayland), x]),
                (Ok(None), vec![WL_LIST.to_owned()])
            );
        }
        let (read, asked) = read_with("linux", &[x]);
        assert_eq!(read, Ok(None));
        assert_eq!(asked, [WL_LIST, X_LIST]);
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_hangs_ends_the_read() {
        let note = |program: &str| {
            Err(format!(
                "Could not read the clipboard: {program} was stopped, because the read took longer than 5 seconds"
            ))
        };
        let x = [(X_LIST, "echo image/png"), (X_FETCH, PUTS_IMAGE)];
        let listed = (WL_LIST, "echo image/png");
        assert_eq!(
            read_with("linux", &[&[(WL_LIST, HANGS)], &x[..]].concat()),
            (note("wl-paste"), vec![WL_LIST.to_owned()])
        );
        assert_eq!(
            read_with("linux", &[&[listed, (WL_FETCH, HANGS)], &x[..]].concat()),
            (
                note("wl-paste"),
                vec![WL_LIST.to_owned(), WL_FETCH.to_owned()]
            )
        );
        assert_eq!(
            read_with("macos", &[("osascript", HANGS)]).0,
            note("osascript")
        );
    }

    /// The programs hold the write end of a pipe, so it ends when the last of
    /// them is gone.
    #[cfg(unix)]
    #[test]
    fn a_program_that_is_out_of_time_is_stopped_with_what_it_started() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;

        for script in [HANGS, "sleep 60 & wait", "exec >&- 2>&-; sleep 60"] {
            let (mut alive, mut held) = std::io::pipe().unwrap();
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            // SAFETY: only `getpid`, `write` and `fcntl` run in the child.
            unsafe {
                command.pre_exec(move || {
                    held.write_all(&std::process::id().to_ne_bytes())?;
                    match libc::fcntl(held.as_raw_fd(), libc::F_SETFD, 0) {
                        -1 => Err(io::Error::last_os_error()),
                        _ => Ok(()),
                    }
                });
            }

            let start = Instant::now();
            let ran = output_within(&mut command, SHORT);
            assert_eq!(ran.unwrap_err().kind(), io::ErrorKind::TimedOut);
            drop(command);
            let mut pid = Vec::new();
            alive.read_to_end(&mut pid).unwrap();
            assert!(start.elapsed() < Duration::from_secs(30), "{script}");

            let pid = u32::from_ne_bytes(pid.try_into().unwrap());
            let found = unsafe { libc::kill(pid as libc::pid_t, 0) };
            assert_eq!(found, -1, "{script}: {pid} was not reaped");
        }
    }

    /// Nobody stops it at the limit here, as when the CLI ended during the read.
    #[cfg(unix)]
    #[test]
    fn a_program_that_the_cli_left_behind_ends_after_the_limit() {
        use std::os::unix::process::ExitStatusExt;

        let mut command = Command::new("sleep");
        bound(command.arg("20"), SHORT);
        let start = Instant::now();
        let status = command.spawn().unwrap().wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGALRM), "{status}");
        // The CLI has this long to stop the program itself and say so.
        assert!(start.elapsed() >= SHORT + Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_may_put_out_more_than_a_pipe_holds() {
        let script = "head -c 3000000 /dev/zero >&2; head -c 5000000 /dev/zero; exit 3";
        let output = output_within(Command::new("sh").args(["-c", script]), LONG).unwrap();
        assert_eq!(output.stdout.len(), 5_000_000);
        assert_eq!(output.stderr.len(), 3_000_000);
        assert_eq!(output.status.code(), Some(3));
    }

    #[test]
    fn a_program_that_is_not_installed_reads_as_such() {
        let read = read_on("macos", |_, args| {
            output_within(
                Command::new("sakana-no-such-program").args(args),
                READ_LIMIT,
            )
        });
        assert_eq!(
            read,
            Err("Could not read the clipboard: osascript is not installed".to_owned())
        );
    }

    #[test]
    fn windows_says_where_pasting_an_image_works() {
        assert_eq!(
            read_on("windows", |program, _| panic!("{program} was run")),
            Err("Pasting an image works on macOS and Linux only for now".to_owned())
        );
    }
}
