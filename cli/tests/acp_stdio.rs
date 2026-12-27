//! `sakana acp`, driven as a client drives it: the real binary, JSON-RPC
//! lines on its stdin, and every line it prints read back from its stdout.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

/// A running `sakana acp` with a home folder of its own.
struct Agent {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next_id: u64,
    _home: tempfile::TempDir,
}

impl Agent {
    /// Start the agent signed in with a placeholder key.
    fn start() -> Self {
        Self::start_with(|command| {
            command.env("SAKANA_API_KEY", "dummy");
        })
    }

    fn start_with(configure: impl FnOnce(&mut Command)) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_sakana"));
        command
            .arg("acp")
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("SAKANA_HOME", home.path())
            .env_remove("SAKANA_API_KEY")
            .env_remove("SAKANA_MODEL")
            .env_remove("SAKANA_REASONING_EFFORT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure(&mut command);
        let mut child = command.spawn().unwrap();
        Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            next_id: 0,
            _home: home,
        }
    }

    /// Write one line to the agent's stdin.
    fn send_line(&mut self, line: &str) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{line}").unwrap();
        input.flush().unwrap();
    }

    /// Read the next line the agent printed, as JSON.
    fn receive(&mut self) -> Value {
        let mut line = String::new();
        assert_ne!(
            self.output.read_line(&mut line).unwrap(),
            0,
            "stdout closed"
        );
        serde_json::from_str(&line).unwrap_or_else(|error| panic!("{error}: {line:?}"))
    }

    /// Send a request and return its response, checked to carry the same id.
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_line(&request.to_string());
        let response = self.receive();
        assert_eq!(response["jsonrpc"], "2.0", "{response}");
        assert_eq!(response["id"], id, "{response}");
        response
    }

    fn initialize(&mut self) -> Value {
        self.call("initialize", json!({"protocolVersion": 1}))
    }

    /// Close stdin and return the exit code with whatever stdout still held.
    fn finish(&mut self) -> (Option<i32>, String) {
        drop(self.input.take());
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut self.output, &mut rest).unwrap();
        (self.child.wait().unwrap().code(), rest)
    }
}

#[test]
fn a_client_initializes() {
    let mut agent = Agent::start();

    let initialized = agent.initialize();
    let result = &initialized["result"];
    assert_eq!(result["protocolVersion"], 1, "{initialized}");
    assert_eq!(result["agentInfo"]["name"], "sakana", "{initialized}");
    let capabilities = &result["agentCapabilities"];
    assert_eq!(capabilities["loadSession"], false, "{initialized}");
    assert_eq!(result["authMethods"], json!([]), "{initialized}");

    let (code, rest) = agent.finish();
    assert_eq!(code, Some(0));
    assert_eq!(rest, "", "stdout carries only the responses");
}

/// A newer client is answered with the version served, for it to accept or
/// to close the connection.
#[test]
fn the_served_version_answers_any_requested_one() {
    let mut agent = Agent::start();
    let initialized = agent.call("initialize", json!({"protocolVersion": 99}));
    assert_eq!(initialized["result"]["protocolVersion"], 1, "{initialized}");
    let again = agent.initialize();
    assert_eq!(again["error"]["code"], -32600, "{again}");
}

#[test]
fn messages_the_agent_cannot_serve_get_an_error_and_the_connection_stays() {
    let mut agent = Agent::start();

    // Nothing is served before `initialize`, whatever is asked or how.
    let early = agent.call("session/unknown", json!({}));
    assert_eq!(early["error"]["code"], -32600, "{early}");
    // A request whose id cannot be answered to changes nothing either.
    agent.send_line(
        r#"{"jsonrpc":"2.0","id":true,"method":"initialize","params":{"protocolVersion":1}}"#,
    );
    let bad_id = agent.receive();
    assert_eq!(bad_id["error"]["code"], -32600, "{bad_id}");
    assert_eq!(bad_id["id"], Value::Null, "{bad_id}");
    let unversioned = agent.call("initialize", json!({}));
    assert_eq!(unversioned["error"]["code"], -32602, "{unversioned}");
    assert!(agent.initialize()["result"].is_object());

    agent.send_line("{not json");
    let unparsed = agent.receive();
    assert_eq!(unparsed["error"]["code"], -32700, "{unparsed}");
    assert_eq!(unparsed["id"], Value::Null, "{unparsed}");

    agent.send_line(r#"{"id": 1, "method": "initialize"}"#);
    assert_eq!(agent.receive()["error"]["code"], -32600);

    // A notification gets no answer, known or not; a blank line is skipped.
    agent.send_line(r#"{"jsonrpc": "2.0", "method": "session/cancel", "params": {}}"#);
    agent.send_line("");

    // The connection still answers the next request.
    let unknown = agent.call("session/unknown", json!({}));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");
    assert_eq!(agent.finish().0, Some(0));
}
