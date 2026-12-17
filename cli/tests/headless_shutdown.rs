#![cfg(unix)]

use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

// Fail only once the model has received the handle of a live command. A large
// history keeps abort middleware busy while the CLI receives the error.
async fn fail_after_yield(listener: TcpListener) {
    let mut started = false;
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let discovery = line.starts_with("GET ");
        let mut len = 0;
        loop {
            line.clear();
            if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body).await.unwrap();
        let mut stream = reader.into_inner();
        if discovery {
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"data\":[]}")
                .await
                .unwrap();
            continue;
        }
        if started {
            let request: Value = serde_json::from_slice(&body).unwrap();
            let handles = request["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["output"].as_str())
                .filter(|s| s.contains("Process running with job ID") && s.contains("begin"))
                .count();
            assert_eq!(handles, 4);
            stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\noffline failure")
                .await
                .unwrap();
            return;
        }
        started = true;
        // The parent opens the gate only after CLI exit. The finite fallback
        // also marks failure if the CLI simply waits for the job to finish.
        let args = json!({
            "command": "echo begin; for i in {1..200}; do test -f exited && break; sleep 0.05; done; echo leaked > marker",
            "yield_time_ms": 1000
        });
        let text = json!({"type": "response.output_text.delta", "delta": "x".repeat(800_000)});
        let mut reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
             data: {text}\n\n"
        );
        for index in 0..4 {
            let call = json!({
                "type": "response.output_item.done", "output_index": index,
                "item": {"type": "function_call", "name": "bash", "call_id": format!("c{index}"),
                         "arguments": args.to_string()}
            });
            reply.push_str(&format!("data: {call}\n\n"));
        }
        let done = json!({
            "type": "response.completed",
            "response": {"usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}
        });
        reply.push_str(&format!("data: {done}\n\n"));
        stream.write_all(reply.as_bytes()).await.unwrap();
    }
}

#[tokio::test]
async fn headless_error_stops_yielded_bash_before_exit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(fail_after_yield(listener));
    let mut cli = Command::new(env!("CARGO_BIN_EXE_sakana"));
    cli.args(["exec", "run", "--yolo"])
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .env("SAKANA_HOME", root)
        .env("SAKANA_BASE_URL", url)
        .env("SAKANA_API_KEY", "offline")
        .env("TOKIO_WORKER_THREADS", "1")
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(60), cli.output())
        .await
        .expect("headless invocation hung")
        .unwrap();
    let marker = root.join("marker");
    assert!(!marker.exists(), "CLI waited for bash to finish");
    std::fs::write(root.join("exited"), "").unwrap();
    assert!(server.is_finished(), "CLI exited before the second request");
    server.await.unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("offline failure") && stderr.contains("tokens used"),
        "{stderr}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!marker.exists(), "bash wrote after CLI exit");
}
