#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

const COMMAND: &str =
    "for _ in $(seq 600); do [ -e finish ] && exit; echo >> beat; sleep 0.1; done";

fn serve_model() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            std::thread::spawn(move || answer(stream.unwrap()));
        }
    });
    url
}

fn answer(stream: TcpStream) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let Some((name, value)) = header.trim().split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();

    let (status, events) = if !request_line.starts_with("POST /v1/responses ") {
        ("404 Not Found", vec![])
    } else if String::from_utf8_lossy(&body).contains("function_call_output") {
        let text = json!({"type": "response.output_text.delta", "delta": "done"});
        ("200 OK", vec![text, json!({"type": "response.completed"})])
    } else {
        // More than a pipe holds, for the test that never reads stdout.
        let text = json!({"type": "response.output_text.delta", "delta": "x".repeat(100_000)});
        let call = json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "bash",
                "arguments": json!({"command": COMMAND}).to_string(),
            },
        });
        (
            "200 OK",
            vec![text, call, json!({"type": "response.completed"})],
        )
    };
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let _ = write!(
        reader.get_mut(),
        "HTTP/1.1 {status}\r\ncontent-type: text/event-stream\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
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
        .env("SAKANA_BASE_URL", serve_model())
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

fn send(signal: libc::c_int, sakana: &Child) {
    let pid = libc::pid_t::try_from(sakana.id()).unwrap();
    // SAFETY: a plain syscall on a child that has not been waited for.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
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

    send(libc::SIGTERM, &sakana);
    let status = exit_status(&mut sakana);

    assert!(command_stops(dir.path()), "the command is still running");
    assert_eq!(status.code(), Some(143), "{status}");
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
