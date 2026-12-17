use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};

#[test]
fn bare_keeps_the_base_prompt_and_editors_but_skips_project_context() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    fs::create_dir(cwd.join(".sakana")).unwrap();
    fs::write(cwd.join("AGENTS.md"), "project marker").unwrap();
    fs::write(cwd.join("state.json"), r#"{"model":"saved"}"#).unwrap();

    let shell = if cfg!(windows) { "powershell" } else { "bash" };
    let tools = bare_tools(cwd, ["exec", "--bare", "hi"]);
    let mut expected = [
        "apply_patch",
        shell,
        #[cfg(not(windows))]
        "bash_poll",
        "edit_file",
        "read_file",
        "read_image",
        "write_file",
    ];
    expected.sort_unstable();
    assert_eq!(tools, expected);

    // Ignore project config, but keep user restrictions on native and embedded tools.
    fs::write(cwd.join(".sakana/config.toml"), "broken = [").unwrap();
    fs::write(
        cwd.join("config.toml"),
        "[runtime.tool_activation.modules]\n\"@std/fs\" = false\n\"@std/apply-patch\" = false\n\"@std/edit-file\" = false\n",
    )
    .unwrap();
    let tools = bare_tools(cwd, ["--bare", "-p", "hi"]);
    #[cfg(windows)]
    assert_eq!(tools, [shell]);
    #[cfg(not(windows))]
    assert_eq!(tools, [shell, "bash_poll"]);
}

#[test]
fn bare_guards_overwrites_and_limits_output_independently_of_the_model_cache() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let file = cwd.join("example.txt");
    let patch = json!({"input": "*** Begin Patch\n*** Add File: example.txt\n+new\n*** End Patch"});
    let steps = [
        ("apply_patch", patch.clone()),
        ("read_file", json!({"path": "example.txt"})),
        ("apply_patch", patch),
    ];
    let lines = format!("{}\n", "x".repeat(400)).repeat(1000);
    let run = || {
        fs::write(&file, format!("start\n{lines}end\n")).unwrap();
        let requests = run_bare(cwd, ["exec", "--bare", "hi"], &steps);
        let result = |i: usize| {
            requests[i]["input"].as_array().unwrap().last().unwrap()["output"]
                .as_str()
                .unwrap()
        };
        assert!(result(1).contains("@std/read-before-write"));
        let read = result(2);
        assert!(read.contains("tool output truncated"));
        assert!(read.contains("start\n") && read.contains("end\n"));
        assert!(read.len() <= 40_000);
        assert_eq!(fs::read_to_string(&file).unwrap(), "new\n");
        read.to_owned()
    };
    let uncached = run();
    // A smaller cached context window would truncate the result a second time.
    let model = json!({"id": sakanacode_core::client::DEFAULT_MODEL, "context_window": 32768});
    let cache = json!({"providers": [{"id": "sakana", "models": [model]}]});
    fs::write(cwd.join("models.json"), cache.to_string()).unwrap();
    assert!(run() == uncached);
}

fn run_bare(cwd: &Path, args: [&str; 3], steps: &[(&'static str, Value)]) -> Vec<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let steps = steps.to_vec();
    let request = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for i in 0..=steps.len() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = reader.by_ref().lines().map(Result::unwrap);
            assert!(headers.next().unwrap().starts_with("POST /responses "));
            let len = headers
                .take_while(|s| !s.is_empty())
                .filter_map(|s| {
                    s.to_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .last()
                .unwrap();
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            requests.push(serde_json::from_slice::<Value>(&body).unwrap());
            let event = match steps.get(i) {
                Some((name, args)) => json!({
                    "type": "response.output_item.done", "output_index": 0,
                    "item": {
                        "type": "function_call", "name": name,
                        "call_id": format!("id_{i}"), "arguments": args.to_string()
                    }
                }),
                None => json!({"type": "response.output_text.delta", "delta": "ok"}),
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n\
                  data: {event}\n\ndata: {{\"type\":\"response.completed\"}}\n\n"
            )
            .unwrap();
        }
        requests
    });
    let output = Command::new(env!("CARGO_BIN_EXE_sakana"))
        .current_dir(cwd)
        .env("HOME", cwd)
        .env("XDG_CONFIG_HOME", cwd)
        .env("SAKANA_HOME", cwd)
        .env("SAKANA_API_KEY", "dummy")
        .env("SAKANA_BASE_URL", format!("http://{address}"))
        .env("NO_PROXY", "127.0.0.1")
        .env("SAKANA_MAX_RETRIES", "0")
        .env_remove("SAKANA_MODEL")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    request.join().unwrap()
}

fn bare_tools(cwd: &Path, args: [&str; 3]) -> Vec<String> {
    let body = &run_bare(cwd, args, &[])[0];
    assert_eq!(body["model"], sakanacode_core::client::DEFAULT_MODEL);
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 2);
    let prompt = input[0]["content"].as_str().unwrap();
    assert!(prompt.contains("focused changes"));
    assert!(prompt.contains("tested result"));
    assert!(prompt.contains("executed in parallel"));
    assert!(!prompt.contains("project marker"));
    assert!(!prompt.contains("session-title"));
    assert_eq!(input[1]["content"], "hi");
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}
