use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{json, Value};

#[test]
fn only_a_completed_run_replaces_the_output_file() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let notes = cwd.join("notes.md");
    fs::write(&notes, "earlier result").unwrap();
    let interim = || {
        stream(&[
            json!({"type": "response.output_text.delta", "delta": "Let me look."}),
            json!({
                "type": "response.output_item.done", "output_index": 0,
                "item": {
                    "type": "function_call", "name": "read_file", "call_id": "c1",
                    "arguments": r#"{"path":"notes.md"}"#
                }
            }),
        ])
    };

    // The model announces its work and calls a tool, then the API fails.
    let rejected = "400 Bad Request\r\nConnection: close\r\n\r\noffline failure".to_owned();
    let failed = exec(cwd, &[], [interim(), rejected]);
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stdout).contains("Let me look."),
        "{failed:?}"
    );
    assert_eq!(fs::read_to_string(&notes).unwrap(), "earlier result");
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("notes.md not written"),
        "{failed:?}"
    );

    let answer = stream(&[json!({"type": "response.output_text.delta", "delta": "Final notes."})]);
    let completed = exec(cwd, &[], [interim(), answer]);
    assert!(completed.status.success(), "{completed:?}");
    assert_eq!(fs::read_to_string(&notes).unwrap(), "Final notes.");
}

#[test]
fn every_output_drops_the_session_title_pragma() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let pragma = r#"<!--pragma[@std/session-title] {"title":"Exact OK reply"}-->"#;
    let reply =
        |text: &str| stream(&[json!({"type": "response.output_text.delta", "delta": text})]);
    let answer = format!("OK\n\n{pragma}");

    let text = exec(cwd, &[], [reply(&answer)]);
    assert!(text.status.success(), "{text:?}");
    assert_eq!(String::from_utf8_lossy(&text.stdout), "OK\n");
    assert_eq!(fs::read_to_string(cwd.join("notes.md")).unwrap(), "OK");

    let json = exec(cwd, &["--json"], [reply(&answer)]);
    assert!(json.status.success(), "{json:?}");
    assert_eq!(agent_messages(&json), ["OK"]);
    assert_eq!(fs::read_to_string(cwd.join("notes.md")).unwrap(), "OK");

    let pragma_only = exec(cwd, &["--json"], [reply(pragma)]);
    assert!(pragma_only.status.success(), "{pragma_only:?}");
    assert!(agent_messages(&pragma_only).is_empty(), "{pragma_only:?}");
}

fn agent_messages(run: &Output) -> Vec<String> {
    String::from_utf8_lossy(&run.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["item"]["type"] == "agent_message")
        .map(|line| line["item"]["text"].as_str().unwrap().to_owned())
        .collect()
}

/// Run `sakana exec -o notes.md` with extra `flags`, answering its model
/// requests in order.
fn exec<const N: usize>(cwd: &Path, flags: &[&str], replies: [String; N]) -> Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut replies = replies.into_iter();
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
            reader.read_exact(&mut vec![0; len]).unwrap();
            let reply = if discovery {
                "200 OK\r\nConnection: close\r\n\r\n{\"data\":[]}".to_owned()
            } else {
                replies.next().unwrap()
            };
            write!(stream, "HTTP/1.1 {reply}").unwrap();
        }
    });
    Command::new(env!("CARGO_BIN_EXE_sakana"))
        .current_dir(cwd)
        .env("HOME", cwd)
        .env("SAKANA_HOME", cwd)
        .env("SAKANA_API_KEY", "dummy")
        .env("SAKANA_BASE_URL", format!("http://{address}"))
        .env("SAKANA_MAX_RETRIES", "0")
        .env("NO_PROXY", "127.0.0.1")
        .env_remove("SAKANA_MODEL")
        .env_remove("SAKANA_REASONING_EFFORT")
        .args(["exec", "draft", "-o", "notes.md"])
        .args(flags)
        .output()
        .unwrap()
}

/// A successful reply that streams `events` and completes.
fn stream(events: &[Value]) -> String {
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    format!(
        "200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
         {body}data: {{\"type\":\"response.completed\"}}\n\n"
    )
}
