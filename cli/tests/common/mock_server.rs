//! A model API that answers from a script.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;

use serde_json::Value;

/// Serve `replies` on a local port, the n-th one to the n-th `POST`.
///
/// A `GET` is model discovery, and its answer is an empty list. A reply is an
/// HTTP response without the leading `HTTP/1.1`; [`stream`] builds a
/// successful one.
///
/// # Returns
///
/// The URL for `SAKANA_BASE_URL`.
pub fn serve(replies: Vec<String>) -> String {
    let mut replies = replies.into_iter();
    listen(move |connection| {
        let reply = replies.next().expect("a model request without a reply");
        answer(connection, &reply);
    })
}

/// Answer model discovery like [`serve`], and leave every `POST` unanswered.
///
/// # Returns
///
/// The URL for `SAKANA_BASE_URL`, and a receiver that gets a message whenever
/// a `POST` has arrived.
#[allow(dead_code, reason = "exec_output.rs does not need it")]
pub fn hang() -> (String, mpsc::Receiver<()>) {
    let (arrived, arrivals) = mpsc::channel();
    let mut unanswered = Vec::new();
    let url = listen(move |connection| {
        // Dropping the connection would close it, which is an answer too.
        unanswered.push(connection);
        let _ = arrived.send(());
    });
    (url, arrivals)
}

/// Answer model discovery on a local port, and pass each `POST` to `on_post`
/// once it has been read.
fn listen(mut on_post: impl FnMut(TcpStream) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let connection = connection.unwrap();
            if read_request(&connection).starts_with("GET ") {
                answer(
                    connection,
                    "200 OK\r\nConnection: close\r\n\r\n{\"data\":[]}",
                );
            } else {
                on_post(connection);
            }
        }
    });
    url
}

fn answer(mut connection: TcpStream, reply: &str) {
    // A run that a signal stopped may be gone before its answer.
    let _ = write!(connection, "HTTP/1.1 {reply}");
}

/// Read one request to its end and return its request line.
fn read_request(connection: &TcpStream) -> String {
    let mut reader = BufReader::new(connection);
    let mut headers = reader.by_ref().lines().map(Result::unwrap);
    let request_line = headers.next().unwrap();
    let length = headers
        .take_while(|header| !header.is_empty())
        .filter_map(|header| {
            header
                .to_lowercase()
                .strip_prefix("content-length: ")?
                .parse()
                .ok()
        })
        .last()
        .unwrap_or(0);
    reader.read_exact(&mut vec![0; length]).unwrap();
    request_line
}

/// A successful reply that streams `events` and completes.
pub fn stream(events: &[Value]) -> String {
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    format!(
        "200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
         {body}data: {{\"type\":\"response.completed\"}}\n\n"
    )
}
