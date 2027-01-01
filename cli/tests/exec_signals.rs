#![cfg(unix)]

mod common;

use std::io::PipeReader;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::mock_server::{hang, serve, stream};

const COMMAND: &str =
    "for _ in $(seq 600); do [ -e finish ] && exit; echo >> beat; sleep 0.1; done";

const ASK_MANIFEST: &str = r#"
name = "@test/ask"
kind = "middleware.wasm_module"
api_version = "1.0.0"
source = "./ask.wat"

[contributes]
hooks = ["turn.cancel"]
"#;

/// A middleware module, as WebAssembly text, that asks the model a question and
/// waits for the answer, both in its hook and when the starting session asks for
/// its slash commands. An interrupt does not cut that wait short.
const ASK_MODULE: &str = r#"
(component
  (import "sakanacode:middleware/host@0.1.0" (instance $host
    (export "simple-call-llm" (func (param "system-prompt" string) (param "user-message" string) (result string)))))
  (core module $libc
    (memory (export "memory") 64)
    (global $next (mut i32) (i32.const 1024))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (global.get $next)
      (global.set $next (i32.add (global.get $next) (local.get 3)))))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $memory))
  (alias core export $libc "realloc" (core func $realloc))
  (core func $ask (canon lower (func $host "simple-call-llm") (memory $memory) (realloc $realloc)))
  (core module $main
    (import "env" "memory" (memory 1))
    (import "env" "ask" (func $ask (param i32 i32 i32 i32 i32)))
    (data (i32.const 16) "{\"actions\":[],\"commands\":[]}")
    (func (export "handle") (export "slash-commands") (param i32 i32) (result i32)
      (call $ask (i32.const 16) (i32.const 1) (i32.const 16) (i32.const 1) (i32.const 64))
      (i32.store (i32.const 0) (i32.const 16))
      (i32.store (i32.const 4) (i32.const 28))
      (i32.const 0)))
  (core instance $main (instantiate $main
    (with "env" (instance (export "memory" (memory $memory)) (export "ask" (func $ask))))))
  (func (export "handle") (param "event-json" string) (result string)
    (canon lift (core func $main "handle") (memory $memory) (realloc $realloc)))
  (func (export "slash-commands") (param "context-json" string) (result string)
    (canon lift (core func $main "slash-commands") (memory $memory) (realloc $realloc))))
"#;

/// The replies of a model that runs [`COMMAND`] and then says "done".
fn run_the_command() -> Vec<String> {
    let call = stream(&[
        // More than a pipe holds, for the test that never reads stdout.
        json!({"type": "response.output_text.delta", "delta": "x".repeat(100_000)}),
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "bash",
                "arguments": json!({"command": COMMAND}).to_string(),
            },
        }),
    ]);
    let answer = stream(&[json!({"type": "response.output_text.delta", "delta": "done"})]);
    vec![call, answer]
}

fn sakana_exec(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sakana"));
    command
        // Full access: `bwrap --die-with-parent` would hide a leaked command.
        .args(["exec", "run it", "--yolo"])
        .current_dir(dir)
        .env("HOME", dir)
        .env("SAKANA_HOME", dir.join("home"))
        .env("SAKANA_API_KEY", "test")
        .env("SAKANA_BASE_URL", serve(run_the_command()))
        .env("NO_PROXY", "127.0.0.1")
        .env_remove("SAKANA_MODEL")
        .env_remove("SAKANA_REASONING_EFFORT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn wait_for<T>(limit: Duration, mut ready: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(value) = ready() {
            return Some(value);
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_command(dir: &Path) {
    wait_for(Duration::from_secs(30), || {
        dir.join("beat").exists().then_some(())
    })
    .expect("the command never started");
}

/// Whether the command stops writing. A check for its process would also find
/// a zombie, which stays where nothing reaps orphans, as in some containers.
fn command_stops(dir: &Path) -> bool {
    let written = || std::fs::metadata(dir.join("beat")).unwrap().len();
    let stopped = wait_for(Duration::from_secs(5), || {
        let before = written();
        std::thread::sleep(Duration::from_millis(500));
        (written() == before).then_some(())
    });
    std::fs::write(dir.join("finish"), "").unwrap();
    stopped.is_some()
}

/// Whether the pipe holds bytes that nobody has read yet.
fn holds_bytes(reader: &PipeReader) -> bool {
    let mut held: libc::c_int = 0;
    // SAFETY: `FIONREAD` stores one `c_int` through the pointer.
    let asked = unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &mut held) };
    asked == 0 && held > 0
}

fn send(signal: libc::c_int, sakana: &Child) {
    let pid = libc::pid_t::try_from(sakana.id()).unwrap();
    // SAFETY: a plain syscall on a child that has not been waited for.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

/// Assert that the last of the JSON lines in `stdout` reports the turn as
/// interrupted.
fn assert_reports_an_interrupt(stdout: &Path) {
    let stdout = std::fs::read_to_string(stdout).unwrap();
    let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "turn.failed");
    assert_eq!(last["error"]["message"], "interrupted");
}

fn exit_status(sakana: &mut Child) -> ExitStatus {
    wait_for(Duration::from_secs(30), || sakana.try_wait().unwrap()).unwrap_or_else(|| {
        sakana.kill().unwrap();
        panic!("sakana did not exit");
    })
}

#[test]
fn a_stop_signal_stops_the_running_command() {
    for (signal, code) in [
        (libc::SIGINT, 130),
        (libc::SIGTERM, 143),
        (libc::SIGHUP, 129),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut sakana = sakana_exec(dir.path()).spawn().unwrap();
        wait_for_command(dir.path());

        send(signal, &sakana);
        let status = exit_status(&mut sakana);

        assert!(
            command_stops(dir.path()),
            "signal {signal} left the command running"
        );
        assert_eq!(status.code(), Some(code), "signal {signal}: {status}");
    }
}

/// A terminal that closes sends SIGHUP and takes stderr away.
#[test]
fn a_closed_stderr_keeps_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    let mut sakana = sakana_exec(dir.path()).stderr(writer).spawn().unwrap();
    wait_for_command(dir.path());

    drop(reader);
    send(libc::SIGHUP, &sakana);
    let status = exit_status(&mut sakana);

    assert!(command_stops(dir.path()), "the command is still running");
    assert_eq!(status.code(), Some(129), "{status}");
}

#[test]
fn a_run_whose_output_nobody_reads_still_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = sakana_exec(dir.path());
    let mut sakana = exec.stdout(Stdio::piped()).spawn().unwrap();
    wait_for_command(dir.path());

    let beats = || std::fs::metadata(dir.path().join("beat")).unwrap().len();
    let before = beats();
    send(libc::SIGTERM, &sakana);
    let status = exit_status(&mut sakana);
    let since_the_signal = beats() - before;

    assert!(command_stops(dir.path()), "the command is still running");
    assert_eq!(status.code(), Some(143), "{status}");
    // The run gives its blocked write a grace period. A command that ran on
    // through it would add about 40 beats.
    assert!(
        since_the_signal < 10,
        "the command went on for {since_the_signal} beats after the signal"
    );
}

#[test]
fn a_stopped_run_does_not_wait_for_an_unread_output_file() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    let fd = writer.as_raw_fd();
    // More than a pipe holds, so that the write to `-o` blocks.
    let message = json!({"type": "response.output_text.delta", "delta": "x".repeat(200_000)});
    let mut exec = sakana_exec(dir.path());
    exec.env("SAKANA_BASE_URL", serve(vec![stream(&[message])]))
        .args(["-o", &format!("/dev/fd/{fd}")]);
    // SAFETY: `fcntl` is async-signal-safe and the closure allocates nothing.
    unsafe {
        exec.pre_exec(move || {
            // Without this, `exec` would close the descriptor.
            match libc::fcntl(fd, libc::F_SETFD, 0) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            }
        });
    }
    let mut sakana = exec.spawn().unwrap();
    drop(writer);
    wait_for(Duration::from_secs(30), || {
        holds_bytes(&reader).then_some(())
    })
    .expect("the run never wrote its last message");

    send(libc::SIGTERM, &sakana);
    let status = exit_status(&mut sakana);

    assert_eq!(status.code(), Some(143), "{status}");
}

#[test]
fn a_stopped_run_reports_a_turn_whose_cancel_hook_does_not_end() {
    let dir = tempfile::tempdir().unwrap();
    // macOS finds this config folder through `HOME`, the others through
    // `XDG_CONFIG_HOME`.
    let config = dir.path().join("Library/Application Support");
    let module = config.join("ai.sakana.sakanacode/wasm_middleware/ask");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(module.join("manifest.toml"), ASK_MANIFEST).unwrap();
    std::fs::write(module.join("ask.wat"), ASK_MODULE).unwrap();
    // The turn waits for the model until the signal, and then its hook does.
    // The module's question at the start keeps the session's events open, so a
    // run that waits for them to end fails this test.
    let (url, questions) = hang();
    let stdout = dir.path().join("stdout");
    let mut sakana = sakana_exec(dir.path())
        .arg("--json")
        .env("SAKANA_BASE_URL", url)
        .env("XDG_CONFIG_HOME", &config)
        .stdout(std::fs::File::create(&stdout).unwrap())
        .spawn()
        .unwrap();
    let wait_for_question = |from: &str| {
        questions
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("{from} never asked the model"));
    };
    wait_for_question("the turn or the starting session");
    wait_for_question("the turn or the starting session");

    send(libc::SIGTERM, &sakana);
    wait_for_question("the hook");
    let status = exit_status(&mut sakana);

    assert_eq!(status.code(), Some(143), "{status}");
    assert_reports_an_interrupt(&stdout);
}

#[test]
fn a_stopped_run_reports_what_its_turn_did_after_the_signal() {
    let dir = tempfile::tempdir().unwrap();
    let stdout = dir.path().join("stdout");
    let mut sakana = sakana_exec(dir.path())
        .arg("--json")
        .stdout(std::fs::File::create(&stdout).unwrap())
        .spawn()
        .unwrap();
    wait_for_command(dir.path());

    send(libc::SIGTERM, &sakana);
    let status = exit_status(&mut sakana);

    assert_eq!(status.code(), Some(143), "{status}");
    // Only the signal ends the command, so its `item.completed` was written
    // after the signal.
    let output = std::fs::read_to_string(&stdout).unwrap();
    let command_ends = output.lines().filter(|line| {
        let line: Value = serde_json::from_str(line).unwrap();
        line["type"] == "item.completed" && line["item"]["type"] == "command_execution"
    });
    assert_eq!(command_ends.count(), 1, "{output}");
    assert_reports_an_interrupt(&stdout);
}

#[test]
fn an_ignored_hangup_does_not_stop_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = sakana_exec(dir.path());
    // SAFETY: `signal` is async-signal-safe and the closure allocates nothing.
    unsafe {
        exec.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut sakana = exec.spawn().unwrap();
    wait_for_command(dir.path());

    send(libc::SIGHUP, &sakana);
    std::thread::sleep(Duration::from_millis(500));
    std::fs::write(dir.path().join("finish"), "").unwrap();

    let status = exit_status(&mut sakana);
    assert!(status.success(), "{status}");
}
