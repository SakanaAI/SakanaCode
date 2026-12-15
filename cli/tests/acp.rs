//! Drive the real binary (including Wasm middleware) against a loopback Responses endpoint.
use serde_json::{json, Value};
use std::{process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout, Command},
    time::timeout,
};
use wiremock::{matchers::path, Mock, MockServer, ResponseTemplate};

struct Client {
    cwd: TempDir,
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Client {
    async fn launch(url: Option<String>) -> Self {
        let cwd = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sakana"));
        cmd.current_dir(cwd.path())
            .args([
                "acp",
                "--stdio",
                "--model",
                "example",
                "--reasoning-effort",
                "high",
            ])
            .env("SAKANA_HOME", cwd.path().join("state"))
            .env("HOME", cwd.path())
            .env("SHELL", "/bin/sh")
            .env_remove("SAKANA_API_KEY")
            .env("NO_PROXY", "*")
            .env(
                "SAKANA_BASE_URL",
                url.as_deref().unwrap_or("http://127.0.0.1:1"),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if url.is_some() {
            cmd.env("SAKANA_API_KEY", "offline");
        }
        let mut child = cmd.spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut client = Self { cwd, child, lines };
        let init = client
            .call(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await;
        assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
        client
    }

    async fn write(&mut self, msg: Value) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = timeout(Duration::from_secs(45), self.lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).expect("stdout must contain only JSON-RPC");
        assert_eq!(frame["jsonrpc"], "2.0");
        frame
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.write(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .await;
        loop {
            let frame = self.next().await;
            if frame["id"] == 1 {
                return frame;
            }
            assert_eq!(frame["method"], "session/update");
        }
    }

    async fn finish(mut self) {
        drop(self.child.stdin.take());
        assert!(timeout(Duration::from_secs(10), self.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        assert!(!stderr.contains("panicked"), "panic on stderr");
        while let Some(line) = self.lines.next_line().await.unwrap() {
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap()["jsonrpc"],
                "2.0"
            );
        }
    }
}

#[tokio::test]
async fn missing_credentials_and_bad_frames_are_recoverable() {
    let mut c = Client::launch(None).await;
    c.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{\n")
        .await
        .unwrap();
    assert_eq!(c.next().await["error"]["code"], -32700);
    assert_eq!(c.call("unknown", json!({})).await["error"]["code"], -32601);
    assert_eq!(
        c.call("authenticate", json!({"methodId":"sakana"})).await["error"]["code"],
        -32000
    );
    assert_eq!(
        c.call(
            "session/new",
            json!({"mcpServers":[{"name":"unavailable"}]})
        )
        .await["error"]["code"],
        -32602
    );
    c.finish().await;
}

fn stream(items: Vec<Value>) -> ResponseTemplate {
    let done = json!({"type":"response.completed","response":{"usage":{"input_tokens":10,
        "input_tokens_details":{"cached_tokens":3},"output_tokens":2,"total_tokens":12}}});
    let body: String = items
        .into_iter()
        .chain([done])
        .map(|item| format!("data: {item}\n\n"))
        .collect();
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

async fn turn(decision: &str) {
    let server = MockServer::start().await;
    Mock::given(path("/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"data":[{"id":"example"},{"id":"alternate"}]})),
        )
        .mount(&server)
        .await;
    let args = json!({"path":"test.txt","content":"hello\n"});
    Mock::given(path("/responses")).respond_with(stream(vec![
        json!({"type":"response.reasoning_summary_text.delta","delta":"checking"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{
            "type":"function_call","call_id":"edit1","name":"write_file","arguments":args.to_string()}}),
    ])).up_to_n_times(1).mount(&server).await;
    Mock::given(path("/responses"))
        .respond_with(stream(vec![
            json!({"type":"response.output_text.delta","delta":"done"}),
        ]))
        .mount(&server)
        .await;
    let mut c = Client::launch(Some(server.uri())).await;
    assert_eq!(
        c.call("authenticate", json!({"methodId":"sakana"})).await["result"],
        json!({})
    );
    let catalog = c.call("_sakana/models", json!({})).await;
    assert_eq!(catalog["result"]["currentModelId"], "example");
    assert_eq!(
        catalog["result"]["availableModels"][1]["_meta"]["reasoningEfforts"],
        json!(["high", "xhigh"])
    );
    assert!(!c.cwd.path().join(".sakana/sessions").exists());
    let open = c
        .call("session/new", json!({"cwd":c.cwd.path(),"mcpServers":[]}))
        .await;
    let id = &open["result"]["sessionId"];
    assert!(id.is_string(), "{open}");
    assert_eq!(open["result"]["models"], catalog["result"]);
    assert_eq!(
        open["result"]["models"]["availableModels"][1]["modelId"],
        "alternate"
    );
    let changed = c
        .call(
            "session/set_config_option",
            json!({"sessionId":id,"configId":"reasoning_effort","value":"xhigh"}),
        )
        .await;
    assert!(changed["result"]["configOptions"].is_array(), "{changed}");
    c.write(
        json!({"jsonrpc":"2.0","id":"prompt","method":"session/prompt","params":{
        "sessionId":id,"prompt":[{"type":"text","text":"Write a greeting"}]}}),
    )
    .await;
    let mut kinds = Vec::new();
    let mut approved = false;
    let mut diff = false;
    loop {
        let frame = c.next().await;
        if frame["id"] == "prompt" {
            let expected = if decision == "cancel" {
                "cancelled"
            } else {
                "end_turn"
            };
            assert_eq!(frame["result"]["stopReason"], expected, "{frame}");
            if decision != "cancel" {
                assert_eq!(frame["result"]["usage"]["cachedReadTokens"], 6);
            }
            break;
        }
        if frame["method"] == "session/request_permission" {
            approved = true;
            assert_eq!(frame["params"]["toolCall"]["rawInput"], args);
            if decision == "cancel" {
                c.write(
                    json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}),
                )
                .await;
            } else {
                c.write(json!({"jsonrpc":"2.0","id":frame["id"],"result":{
                    "outcome":{"outcome":"selected","optionId":decision}}}))
                    .await;
            }
        } else {
            let packet = &frame["params"]["update"];
            kinds.push(packet["sessionUpdate"].clone());
            if packet["sessionUpdate"] == "tool_call_update" {
                diff = packet["content"][1]["newText"] == "hello\n"
                    && packet["content"][1]["type"] == "diff";
            }
        }
    }
    assert!(approved);
    assert!(kinds.contains(&json!("agent_thought_chunk")));
    assert!(kinds.contains(&json!("tool_call")));
    let allowed = decision == "allow_once";
    assert_eq!(c.cwd.path().join("test.txt").exists(), allowed);
    assert_eq!(diff, allowed);
    if decision != "cancel" {
        assert_eq!(
            kinds.iter().filter(|k| *k == "agent_message_chunk").count(),
            1
        );
        assert_eq!(
            c.call("session/list", json!({})).await["result"]["sessions"][0]["sessionId"],
            *id
        );
        assert_eq!(
            c.call("session/close", json!({"sessionId":id})).await["result"],
            json!({})
        );
        c.write(json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":id,"cwd":c.cwd.path(),"mcpServers":[]}})).await;
        let mut replay = Vec::new();
        loop {
            let frame = c.next().await;
            if frame["id"] == 2 {
                assert!(frame.get("result").is_some(), "{frame}");
                break;
            }
            replay.push(frame["params"]["update"]["sessionUpdate"].clone());
        }
        for kind in [
            "user_message_chunk",
            "agent_message_chunk",
            "tool_call",
            "tool_call_update",
        ] {
            assert!(replay.contains(&json!(kind)), "{replay:?}");
        }
        let fork = c.call("session/fork", json!({"sessionId":id})).await;
        assert!(fork["result"]["sessionId"].is_string(), "{fork}");
        assert_ne!(fork["result"]["sessionId"], *id);
    }
    c.finish().await;
}

#[tokio::test]
async fn approved_edit_and_replay() {
    turn("allow_once").await;
}
#[tokio::test]
async fn denied_edit() {
    turn("reject_always").await;
}
#[tokio::test]
async fn cancellation_during_approval() {
    turn("cancel").await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_stops_a_running_shell_and_its_child() {
    let server = MockServer::start().await;
    let args = json!({"command":"sleep 60 & echo $! > child.pid; wait"});
    Mock::given(path("/responses"))
        .respond_with(stream(vec![
            json!({"type":"response.output_item.done","output_index":0,"item":{
            "type":"function_call","call_id":"shell1","name":"bash","arguments":args.to_string()}}),
        ]))
        .mount(&server)
        .await;
    let mut c = Client::launch(Some(server.uri())).await;
    let open = c
        .call("session/new", json!({"cwd":c.cwd.path(),"mcpServers":[]}))
        .await;
    let id = &open["result"]["sessionId"];
    assert!(id.is_string(), "{open}");
    c.write(
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{
        "sessionId":id,"prompt":[{"type":"text","text":"Run a command"}]}}),
    )
    .await;
    loop {
        let frame = c.next().await;
        assert_ne!(frame["id"], 2, "{frame}");
        if frame["method"] == "session/request_permission" {
            assert_eq!(frame["params"]["toolCall"]["kind"], "execute");
            c.write(json!({"jsonrpc":"2.0","id":frame["id"],"result":{
                "outcome":{"outcome":"selected","optionId":"allow_once"}}}))
                .await;
            break;
        }
    }
    let pid = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(pid) = std::fs::read_to_string(c.cwd.path().join("child.pid"))
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
            {
                break pid.to_string();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("shell did not start its child");
    assert!(running(&pid));
    c.write(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}))
        .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let frame = c.next().await;
            if frame["id"] == 2 {
                assert_eq!(frame["result"]["stopReason"], "cancelled");
                break;
            }
        }
        while running(&pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("prompt or shell child survived cancellation");
    c.finish().await;
}

#[cfg(unix)]
fn running(pid: &str) -> bool {
    let result = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&result.stdout);
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn stdio_mcp_is_approved_scoped_and_stopped_on_close() {
    let server = MockServer::start().await;
    let args = json!({"word":"test"});
    Mock::given(path("/responses"))
        .respond_with(stream(vec![
            json!({"type":"response.output_item.done","output_index":0,"item":{
            "type":"function_call","call_id":"mcp1","name":"mcp__fixture__echo","arguments":args.to_string()}}),
        ]))
        .up_to_n_times(1).mount(&server).await;
    Mock::given(path("/responses"))
        .respond_with(stream(vec![
            json!({"type":"response.output_text.delta","delta":"done"}),
        ]))
        .mount(&server)
        .await;
    let mut c = Client::launch(Some(server.uri())).await;
    let script = r#"
        test -z "$SAKANA_API_KEY" && test "$DEMO" = verified || exit 1
        echo $$ > server.pid
        while IFS= read -r line; do
            case "$line" in
                *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}}' ;;
                *'"method":"tools/list"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object","properties":{"word":{"type":"string"}}}}]}}' ;;
                *'"method":"tools/call"'*) echo '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"verified"}]}}' ;;
            esac
        done
    "#;
    let open = c
        .call(
            "session/new",
            json!({"cwd":c.cwd.path(),"mcpServers":[{
                "name":"fixture","command":"/bin/sh","args":["-c",script],
                "env":[{"name":"DEMO","value":"verified"}]
            }]}),
        )
        .await;
    let id = &open["result"]["sessionId"];
    assert!(id.is_string(), "{open}");
    let pid = std::fs::read_to_string(c.cwd.path().join("server.pid")).unwrap();
    assert!(running(pid.trim()));
    let input = json!([{"type":"text","text":"Echo a word"}]);
    c.write(
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{
        "sessionId":id,"prompt":input}}),
    )
    .await;
    let mut approved = false;
    let mut verified = false;
    loop {
        let frame = c.next().await;
        if frame["id"] == 2 {
            assert_eq!(frame["result"]["stopReason"], "end_turn", "{frame}");
            break;
        }
        if frame["method"] == "session/request_permission" {
            assert_eq!(frame["params"]["toolCall"]["rawInput"], args);
            c.write(json!({"jsonrpc":"2.0","id":frame["id"],"result":{
                "outcome":{"outcome":"selected","optionId":"allow_once"}}}))
                .await;
            approved = true;
        }
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed" {
            assert!(approved);
            verified = update["rawOutput"]["output"]
                .as_str()
                .unwrap()
                .contains("verified");
        }
    }
    assert!(verified);
    let other = c
        .call("session/new", json!({"cwd":c.cwd.path(),"mcpServers":[]}))
        .await;
    let prompt = c
        .call(
            "session/prompt",
            json!({"sessionId":other["result"]["sessionId"],"prompt":input}),
        )
        .await;
    assert_eq!(prompt["result"]["stopReason"], "end_turn");
    let requests = server.received_requests().await.unwrap();
    let exposed: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == "/responses")
        .map(|r| {
            r.body_json::<Value>().unwrap()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "mcp__fixture__echo")
        })
        .collect();
    assert_eq!(exposed, [true, true, false]);
    assert_eq!(
        c.call("session/close", json!({"sessionId":id})).await["result"],
        json!({})
    );
    timeout(Duration::from_secs(5), async {
        while running(pid.trim()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("MCP server survived session close");
    c.finish().await;
}

#[tokio::test]
async fn cancel_in_flight_model_request_and_reuse_session() {
    let server = MockServer::start().await;
    Mock::given(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data":[{"id":"example"},{"id":"alternate"}]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/responses"))
        .respond_with(stream(vec![]).set_delay(Duration::from_secs(60)))
        .mount(&server)
        .await;
    let mut c = Client::launch(Some(server.uri())).await;
    let open = c.call("session/new", json!({"cwd":c.cwd.path()})).await;
    let id = &open["result"]["sessionId"];
    assert!(id.is_string());
    let changed = c
        .call(
            "session/set_model",
            json!({"sessionId":id,"modelId":"alternate"}),
        )
        .await;
    assert_eq!(
        changed["result"]["configOptions"][1]["currentValue"],
        "alternate"
    );
    let configured = c
        .call("session/set_mode", json!({"sessionId":id,"modeId":"auto"}))
        .await;
    assert_eq!(
        configured["result"]["configOptions"][0]["currentValue"],
        "auto"
    );
    let invalid = c
        .call(
            "session/set_mode",
            json!({"sessionId":id,"modeId":"unknown"}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], -32602);
    c.write(json!({"jsonrpc":"2.0","method":"session/prompt","id":2,"params":{
        "sessionId":id,"prompt":[
            {"type":"text","text":"Describe this."},
            {"type":"resource","resource":{"uri":"file:///note","text":"inline example"}},
            {"type":"image","mimeType":"image/png","data":
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}
        ]
    }})).await;
    let request = timeout(Duration::from_secs(15), async {
        loop {
            let requests = server.received_requests().await.unwrap();
            if let Some(req) = requests.iter().find(|r| r.url.path() == "/responses") {
                break req.body_json::<Value>().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the model request never started");
    assert_eq!(request["model"], "alternate");
    assert!(request["input"].to_string().contains("inline example"));
    assert!(request["input"]
        .to_string()
        .contains("data:image/png;base64,"));
    c.write(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}))
        .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let frame = c.next().await;
            if frame["id"] == 2 {
                assert_eq!(frame["result"]["stopReason"], "cancelled");
                break;
            }
        }
    })
    .await
    .expect("cancellation must not wait for the response");
    let status = c
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"/status"}]}),
        )
        .await;
    assert_eq!(status["result"]["stopReason"], "end_turn");
    c.finish().await;
}
