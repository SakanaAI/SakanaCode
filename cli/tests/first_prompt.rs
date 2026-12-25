//! `sakana -i` in a pseudo-terminal, against a local model server. The
//! `keychain` feature is left out: the sign-in here must stay in a file.
#![cfg(all(unix, not(feature = "keychain")))]

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::Command;
use std::ptr::{from_mut, null_mut};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);

#[test]
fn a_first_prompt_waits_for_sign_in_and_is_sent_once() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests) = model_server();
    let (mut terminal, tty) = open_pty();
    let mut sakana = Command::new(env!("CARGO_BIN_EXE_sakana"))
        .args(["-i", "fix the tests"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("SAKANA_HOME", home.path().join("state"))
        .env("SAKANA_BASE_URL", url)
        .env("SAKANA_DISABLE_AUTOUPDATE", "1")
        .env("SAKANA_THEME", "dark")
        .env("NO_PROXY", "127.0.0.1")
        .env_remove("SAKANA_API_KEY")
        .stdin(tty.try_clone().unwrap())
        .stdout(tty.try_clone().unwrap())
        .stderr(tty)
        .spawn()
        .unwrap();

    // Read to the end, whatever the test waits for: a full buffer stops the UI.
    let (screen_tx, screen) = channel();
    let mut output = terminal.try_clone().unwrap();
    std::thread::spawn(move || {
        let mut chunk = [0; 4096];
        while let Ok(n @ 1..) = output.read(&mut chunk) {
            let _ = screen_tx.send(String::from_utf8_lossy(&chunk[..n]).into_owned());
        }
    });
    let mut seen = String::new();
    let mut wait_for = |text: &str| {
        while !seen.contains(text) {
            seen += &screen.recv_timeout(WAIT).expect(text);
        }
    };

    // A step at a time: keys that arrive all at once are taken for a paste.
    wait_for("Paste an API key");
    terminal.write_all(b"2\r").unwrap();
    wait_for("Paste your API key");
    assert!(requests.try_recv().is_err(), "sent before the sign-in");
    terminal.write_all(b"test-key\r").unwrap();
    let request = requests.recv_timeout(WAIT).expect("the first prompt");
    assert!(request.contains("fix the tests"), "{request}");
    let second = requests.recv_timeout(Duration::from_secs(1));
    assert!(second.is_err(), "sent again: {second:?}");
    sakana.kill().unwrap();
    sakana.wait().unwrap();
}

/// A new pseudo-terminal: our end, and the one the CLI runs on.
fn open_pty() -> (File, OwnedFd) {
    let (mut ours, mut theirs) = (0, 0);
    // A new one has no rows or columns, and the UI would draw nothing.
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let null = null_mut();
    // SAFETY: both descriptors are out-parameters, `size` outlives the call,
    // and null asks for no name and the default settings.
    let status =
        unsafe { libc::openpty(&mut ours, &mut theirs, null, null as _, from_mut(&mut size)) };
    assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: `openpty` succeeded, so both are open and owned by nobody else.
    unsafe { (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) }
}

/// The URL of a server that completes every turn, and the body of each model
/// request it gets.
fn model_server() -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (body_tx, bodies) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = reader.by_ref().lines().map(Result::unwrap);
            let discovery = headers.next().unwrap().starts_with("GET ");
            let len = headers
                .take_while(|s| !s.is_empty())
                .filter_map(|s| {
                    s.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .last()
                .unwrap_or(0);
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            let reply = if discovery {
                "\r\n{\"data\":[]}"
            } else {
                body_tx.send(String::from_utf8(body).unwrap()).unwrap();
                "Content-Type: text/event-stream\r\n\r\n\
                 data: {\"type\":\"response.output_text.delta\",\"delta\":\"Done.\"}\n\n\
                 data: {\"type\":\"response.completed\"}\n\n"
            };
            write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\n{reply}").unwrap();
        }
    });
    (url, bodies)
}
