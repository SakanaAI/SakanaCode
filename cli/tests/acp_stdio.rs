//! `sakana acp`, driven as a client drives it: the real binary, JSON-RPC
//! lines on its stdin, and every line it prints read back from its stdout.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

/// A running `sakana acp` with a home folder of its own.
struct Agent {
    child: Child,
    input: Option<ChildStdin>,
    output: Option<BufReader<ChildStdout>>,
    next_id: u64,
    home_dir: tempfile::TempDir,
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
            output: Some(BufReader::new(child.stdout.take().unwrap())),
            child,
            next_id: 0,
            home_dir: home,
        }
    }

    /// The agent's home folder, where its log file is written.
    fn home(&self) -> PathBuf {
        self.home_dir.path().to_path_buf()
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
            self.output.as_mut().unwrap().read_line(&mut line).unwrap(),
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
        if let Some(output) = self.output.as_mut() {
            output.read_to_string(&mut rest).unwrap();
        }
        (self.child.wait().unwrap().code(), rest)
    }
}

/// A workspace folder, by the path the agent resolves it to.
fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

/// Save a one-message session under `cwd`, as an earlier run left it.
fn save_session(cwd: &Path, id: &str) {
    let sessions = cwd.join(".sakana").join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join(format!("{id}.jsonl")),
        "{\"type\":\"message\",\"ts\":1,\"role\":\"user\",\"content\":\"hello\"}\n",
    )
    .unwrap();
}

#[test]
fn a_client_initializes_and_opens_a_session() {
    let (_dir, cwd) = workspace();
    let mut agent = Agent::start();

    let initialized = agent.initialize();
    let result = &initialized["result"];
    assert_eq!(result["protocolVersion"], 1, "{initialized}");
    assert_eq!(result["agentInfo"]["name"], "sakana", "{initialized}");
    let capabilities = &result["agentCapabilities"];
    assert_eq!(capabilities["loadSession"], false, "{initialized}");
    assert!(
        capabilities["sessionCapabilities"]["resume"].is_object(),
        "{initialized}"
    );
    assert_eq!(result["authMethods"], json!([]), "{initialized}");

    let first = agent.call("session/new", json!({"cwd": cwd, "mcpServers": []}));
    let second = agent.call("session/new", json!({"cwd": cwd, "mcpServers": []}));
    let id = |response: &Value| response["result"]["sessionId"].as_str().map(str::to_owned);
    assert!(id(&first).is_some_and(|id| !id.is_empty()), "{first}");
    assert_ne!(id(&first), id(&second), "{second}");
    // Opening a session writes nothing: no prompt has been approved yet.
    assert!(!cwd.join(".sakana").exists());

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
    let (_dir, cwd) = workspace();
    let mut agent = Agent::start();

    // Nothing is served before `initialize`, whatever is asked or how.
    for (method, params) in [
        ("session/new", json!({"cwd": cwd, "mcpServers": []})),
        ("session/new", json!({})),
        ("session/unknown", json!({})),
    ] {
        let early = agent.call(method, params);
        assert_eq!(early["error"]["code"], -32600, "{method}: {early}");
    }
    // A request whose id cannot be answered to changes nothing either.
    agent.send_line(
        r#"{"jsonrpc":"2.0","id":true,"method":"initialize","params":{"protocolVersion":1}}"#,
    );
    let bad_id = agent.receive();
    assert_eq!(bad_id["error"]["code"], -32600, "{bad_id}");
    assert_eq!(bad_id["id"], Value::Null, "{bad_id}");
    assert!(agent.initialize()["result"].is_object());

    agent.send_line("{not json");
    let unparsed = agent.receive();
    assert_eq!(unparsed["error"]["code"], -32700, "{unparsed}");
    assert_eq!(unparsed["id"], Value::Null, "{unparsed}");

    agent.send_line(r#"{"id": 1, "method": "initialize"}"#);
    assert_eq!(agent.receive()["error"]["code"], -32600);

    let unknown = agent.call("session/unknown", json!({}));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");

    // A notification gets no answer, known or not; a blank line is skipped.
    agent.send_line(r#"{"jsonrpc": "2.0", "method": "session/cancel", "params": {}}"#);
    agent.send_line("");

    for params in [
        json!({"mcpServers": []}),
        json!({"cwd": "relative/path", "mcpServers": []}),
        json!({"cwd": cwd.join("missing"), "mcpServers": []}),
        json!({"cwd": cwd, "mcpServers": [{"command": "no-name"}]}),
        json!({"cwd": cwd, "mcpServers": [], "additionalDirectories": [cwd]}),
        json!({"cwd": cwd, "mcpServers": [], "systemPrompt": {
            "mode": "override",
            "content": [{"type": "text", "text": "Be brief."}],
        }}),
    ] {
        let refused = agent.call("session/new", params.clone());
        assert_eq!(refused["error"]["code"], -32602, "{params}: {refused}");
    }

    // The connection still serves a well-formed request.
    let opened = agent.call(
        "session/new",
        json!({"cwd": cwd, "systemPrompt": null, "mcpServers": [
            {"name": "fixture", "command": "/bin/fixture", "args": [], "env": []}
        ]}),
    );
    assert!(opened["result"]["sessionId"].is_string(), "{opened}");
    assert_eq!(agent.finish().0, Some(0));
}

#[test]
fn a_session_needs_a_login() {
    let (_dir, cwd) = workspace();
    let mut agent = Agent::start_with(|_| {});
    agent.initialize();
    let refused = agent.call("session/new", json!({"cwd": cwd, "mcpServers": []}));
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("sakana login"), "{message}");
}

#[test]
fn a_saved_session_resumes_once_in_its_own_workspace() {
    let (_dir, cwd) = workspace();
    let (_other_dir, other) = workspace();
    let id = "0000000009000-ffffffff";
    save_session(&cwd, id);
    let mut agent = Agent::start();
    agent.initialize();

    let resume = |cwd: &Path, id: &str| json!({"sessionId": id, "cwd": cwd, "mcpServers": []});
    for (cwd, id) in [
        (&cwd, "0000000009000-00000000"),
        // Another workspace does not hold the session.
        (&other, id),
        // An id is the file's own name, whatever the folder would match.
        (&cwd, "0000000009000-FFFFFFFF"),
        // An id is a name, never a path.
        (&cwd, "../sessions/0000000009000-ffffffff"),
    ] {
        let missing = agent.call("session/resume", resume(cwd, id));
        assert_eq!(missing["error"]["code"], -32002, "{id}: {missing}");
    }

    let resumed = agent.call("session/resume", resume(&cwd, id));
    assert_eq!(resumed["result"], json!({}), "{resumed}");
    let again = agent.call("session/resume", resume(&cwd, id));
    assert_eq!(again["error"]["code"], -32600, "{again}");

    let mut prompted = resume(&cwd, id);
    prompted["systemPrompt"] =
        json!({"mode": "append", "content": [{"type": "text", "text": "x"}]});
    let refused = agent.call("session/resume", prompted);
    assert_eq!(refused["error"]["code"], -32602, "{refused}");
    assert_eq!(agent.finish().0, Some(0));
}

#[test]
fn a_session_the_conversation_could_not_read_back_does_not_resume() {
    let (_dir, cwd) = workspace();
    let sessions = cwd.join(".sakana").join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let message = b"{\"type\":\"message\",\"ts\":1,\"role\":\"user\",\"content\":\"hello\"}\n";
    // A line that is not a record, and a multibyte character cut short.
    let torn_line = [message.as_slice(), b"{\"type\":\"mess secret-words\n"].concat();
    let torn_character = [message.as_slice(), b"\xe3\x81"].concat();
    // A launch that never ran a turn.
    let no_turn = b"{\"type\":\"message\",\"ts\":1,\"role\":\"system\",\"content\":\"rules\"}\n";
    fs::write(sessions.join("0000000009000-00000001.jsonl"), torn_line).unwrap();
    fs::write(
        sessions.join("0000000009000-00000002.jsonl"),
        torn_character,
    )
    .unwrap();
    fs::write(sessions.join("0000000009000-00000003.jsonl"), no_turn).unwrap();
    let mut agent = Agent::start();
    agent.initialize();

    for (id, code) in [
        ("0000000009000-00000001", -32603),
        ("0000000009000-00000002", -32603),
        ("0000000009000-00000003", -32002),
    ] {
        let params = json!({"sessionId": id, "cwd": cwd, "mcpServers": []});
        let refused = agent.call("session/resume", params);
        assert_eq!(refused["error"]["code"], code, "{id}: {refused}");
        assert!(!refused.to_string().contains("secret-words"), "{refused}");
    }
    let log = agent.home().join("cli-log.txt");
    assert_eq!(agent.finish().0, Some(0));
    // What the transcript held stays out of the log a user may share.
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains("0000000009000-00000001"), "{log}");
    assert!(!log.contains("secret-words"), "{log}");
}

#[test]
fn the_agent_stops_when_nobody_reads_its_output() {
    let mut agent = Agent::start();
    agent.initialize();
    drop(agent.output.take());
    // One response that cannot be written ends the run, with stdin open
    // and silent from then on.
    agent.send_line(r#"{"jsonrpc":"2.0","id":9,"method":"session/unknown"}"#);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let code = loop {
        if let Some(status) = agent.child.try_wait().unwrap() {
            break status.code();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the agent kept running"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(code, Some(1));
}
