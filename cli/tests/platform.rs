// No OS credential store: each child gets an empty, private home.
#![cfg(not(feature = "keychain"))]

use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

fn sakana(home: &tempfile::TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sakana"));
    cmd.current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("SAKANA_HOME", home.path())
        .env("SAKANA_DISABLE_AUTOUPDATE", "1");
    cmd
}

fn doctor(cmd: &mut Command, success: bool) -> String {
    let output = cmd.arg("doctor").output().unwrap();
    assert_eq!(output.status.success(), success, "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn confirmed_choice_beats_global_config_but_not_an_explicit_override() {
    let home = tempfile::tempdir().unwrap();
    let config = "[runtime.client]\nprovider = 'sakana-platform'\nweb_search = false\n";
    fs::write(home.path().join("config.toml"), config).unwrap();
    let state =
        r#"{"provider":"sakana","picks":{"sakana":{"model":"chosen","reasoningEffort":"xhigh"}}}"#;
    let path = home.path().join("state-providers.json");
    fs::write(&path, state).unwrap();
    let report = doctor(sakana(&home).env("SAKANA_API_KEY", "individual"), true);
    assert!(report.contains("https://api.sakana.ai/v1"));
    assert!(report.contains("chosen") && report.contains("xhigh"));
    assert!(report.contains("web search off"));

    let report = doctor(
        sakana(&home)
            .args(["--provider", "sakana-platform"])
            .env("SAKANA_PLATFORM_API_KEY", "workspace"),
        true,
    );
    assert!(report.contains("https://api.platform.sakana.ai/v1"));
    assert!(!report.contains("xhigh"));
    assert_eq!(fs::read_to_string(path).unwrap(), state);
}

#[test]
fn invalid_confirmed_route_does_not_fall_back_to_a_configured_key() {
    let home = tempfile::tempdir().unwrap();
    for invalid in ["{", r#"{"provider":"unknown"}"#] {
        fs::write(home.path().join("state-providers.json"), invalid).unwrap();
        let mut cmd = sakana(&home);
        cmd.env("SAKANA_API_KEY", "individual");
        assert!(doctor(&mut cmd, false).is_empty());
        let output = cmd.args(["--provider", "sakana"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
}

#[test]
fn endpoint_overrides_cannot_reuse_bundled_keys() {
    for id in ["sakana", "sakana-platform"] {
        let home = tempfile::tempdir().unwrap();
        let providers = serde_json::json!({"providers": [{
            "id": id, "base_url": "https://custom.invalid", "reasoning_efforts": ["local"]
        }]});
        fs::write(home.path().join("providers.json"), providers.to_string()).unwrap();
        fs::write(
            home.path().join("credentials.json"),
            r#"{"version":1,"credentials":{"system/api_key":"legacy","system/api_key_sakana_platform":"workspace"}}"#,
        )
        .unwrap();
        let report = doctor(
            sakana(&home)
                .args(["--provider", id])
                .env("SAKANA_API_KEY", "individual")
                .env("SAKANA_PLATFORM_API_KEY", "workspace"),
            false,
        );
        assert!(report.contains("https://custom.invalid"));
        assert!(report.contains("MISSING"));
    }
}

#[test]
fn invalid_user_file_never_falls_back_to_the_bundled_default() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("providers.json"), "{}").unwrap();
    let output = sakana(&home)
        .arg("doctor")
        .env("SAKANA_API_KEY", "individual")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("providers.json"));
}

#[test]
fn platform_uses_its_own_endpoint_and_key() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.toml"),
        "[runtime.client]\nprovider = 'sakana-platform'\n",
    )
    .unwrap();
    let mut doctor = sakana(&home);
    doctor
        .arg("doctor")
        .env("SAKANA_BASE_URL", "https://individual.invalid")
        .env("SAKANA_API_KEY", "individual-key");
    let missing = doctor.output().unwrap();
    assert!(!missing.status.success());
    let report = String::from_utf8(missing.stdout).unwrap();
    assert!(report.contains("https://api.platform.sakana.ai/v1"));
    assert!(report.contains("MISSING"));

    let found = doctor
        .env("SAKANA_PLATFORM_API_KEY", "workspace-key")
        .output()
        .unwrap();
    assert!(found.status.success());
    let individual = doctor.args(["--provider", "sakana"]).output().unwrap();
    assert!(individual.status.success());
    let report = String::from_utf8(individual.stdout).unwrap();
    assert!(report.contains("https://individual.invalid"));
    let bad = sakana(&home)
        .args(["--provider", "typo", "doctor"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown provider"));
}

#[test]
fn explicit_login_sets_the_default_and_logout_is_scoped_to_one_provider() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("credentials.json"),
        r#"{"version":1,"credentials":{"system/api_key_sakana_platform":"workspace"}}"#,
    )
    .unwrap();
    fs::write(
        home.path().join("config.toml"),
        "[runtime.client]\nprovider = 'sakana-platform'\n",
    )
    .unwrap();
    let mut child = sakana(&home)
        .args(["--provider", "sakana", "login", "--manual"])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "individual").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(doctor(&mut sakana(&home), true).contains("https://api.sakana.ai/v1"));
    let credentials = || {
        let text = fs::read_to_string(home.path().join("credentials.json")).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()["credentials"].clone()
    };
    assert_eq!(credentials()["provider/sakana"], "individual");
    assert_eq!(credentials()["system/api_key_sakana_platform"], "workspace");
    fs::write(
        home.path().join("state-providers.json"),
        r#"{"provider":"sakana-platform"}"#,
    )
    .unwrap();
    let logout = sakana(&home).arg("logout").output().unwrap();
    assert!(logout.status.success());
    assert_eq!(
        credentials(),
        serde_json::json!({"provider/sakana": "individual"})
    );
    let report = doctor(&mut sakana(&home), false);
    assert!(report.contains("https://api.platform.sakana.ai/v1"));
    assert!(report.contains("MISSING"));
}

#[test]
fn custom_provider_controls_key_prompt_and_live_discovery_without_a_known_id() {
    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for (key, status, body) in [
            ("saved-local", "200 OK", r#"{"data":[{"id":"demo"}]}"#),
            ("bad-local", "401 Unauthorized", "bad-local"),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let headers = BufReader::new(&stream)
                .lines()
                .map(Result::unwrap)
                .take_while(|line| !line.is_empty())
                .collect::<Vec<_>>();
            assert!(headers[0].starts_with("GET /v1/models "));
            assert!(headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case(&format!("authorization: Bearer {key}"))));
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let providers = serde_json::json!({"providers": [{
        "id": "local-test",
        "display_name": "Local Test",
        "base_url": endpoint,
        "reasoning_efforts": [],
        "env_keys": {"api_key": "LOCAL_TEST_KEY"},
        "login": {"method": "api_key", "api_key_url": "https://example.invalid/keys"},
        "model_list": {"method": "models_api", "required": true}
    }]});
    fs::write(home.path().join("providers.json"), providers.to_string()).unwrap();
    let report = doctor(
        sakana(&home)
            .args(["--provider", "local-test"])
            .env("SAKANA_API_KEY", "ignored"),
        false,
    );
    assert!(report.contains("local-test"));
    assert!(report.contains("selected from /models"));
    let report = doctor(
        sakana(&home)
            .args(["--provider", "local-test"])
            .env("LOCAL_TEST_KEY", "local"),
        true,
    );
    assert!(report.contains("found (env)"));

    let mut child = sakana(&home)
        .args(["--provider", "local-test", "login"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "saved-local").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let prompt = String::from_utf8(output.stderr).unwrap();
    assert!(prompt.contains("Local Test") && prompt.contains("https://example.invalid/keys"));
    assert!(doctor(&mut sakana(&home), true).contains("found (login)"));
    let path = home.path().join("credentials.json");
    let before = fs::read(&path).unwrap();
    let mut child = sakana(&home)
        .arg("login")
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "bad-local").unwrap();
    let rejected = child.wait_with_output().unwrap();
    assert!(!rejected.status.success());
    let error = String::from_utf8(rejected.stderr).unwrap();
    assert!(
        error.contains("rejected") && !error.contains("bad-local"),
        "{error}"
    );
    assert_eq!(fs::read(path).unwrap(), before);
    server.join().unwrap();
}

fn local(home: &tempfile::TempDir, url: &str) {
    let providers = serde_json::json!({"providers": [{
        "id": "local",
        "base_url": url,
        "reasoning_efforts": [],
        "web_search": false,
        "env_keys": {"api_key": "LOCAL_TEST_KEY"},
        "model_list": {"method": "static", "models": ["org/coder", "shared"]}
    }]});
    fs::write(home.path().join("providers.json"), providers.to_string()).unwrap();
}

#[test]
fn console_stays_default_and_a_qualified_model_only_affects_one_run() {
    let home = tempfile::tempdir().unwrap();
    local(&home, "http://localhost:8000/v1");
    let mut cmd = sakana(&home);
    cmd.env("SAKANA_API_KEY", "individual")
        .env("LOCAL_TEST_KEY", "local-key");
    assert!(doctor(&mut cmd, true).contains("https://api.sakana.ai/v1"));
    let report = doctor(
        sakana(&home)
            .env("SAKANA_API_KEY", "individual")
            .env("LOCAL_TEST_KEY", "local-key")
            .args(["--model", "local/org/coder"]),
        true,
    );
    assert!(report.contains("provider   local"));
    assert!(report.contains("model      org/coder"));
    assert!(report.contains("web search off"));
    assert!(report.contains("effort     none"));
    assert!(!report.contains("local-key"));
    assert!(!home.path().join("state-providers.json").exists());

    let report = doctor(
        sakana(&home)
            .args(["--provider", "local"])
            .env("LOCAL_TEST_KEY", "local-key")
            .env("SAKANA_MODEL", "org/coder"),
        true,
    );
    assert!(report.contains("model      org/coder"));
    let report = doctor(
        sakana(&home)
            .env("LOCAL_TEST_KEY", "local-key")
            .env("SAKANA_MODEL", "local/shared"),
        true,
    );
    assert!(report.contains("model      shared"));
    assert!(report.contains("provider   local"));
}

#[test]
fn invalid_model_routes_fail_before_inference() {
    let home = tempfile::tempdir().unwrap();
    local(&home, "http://localhost:8000/v1");
    for args in [
        vec!["--model", "ghost/model"],
        vec!["--provider", "sakana", "--model", "local/shared"],
        vec!["--model", "local/missing"],
        vec!["--model", "local/"],
    ] {
        let output = sakana(&home)
            .args(args)
            .args(["exec", "--json", "do nothing"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        let event: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(event["type"], "turn.failed");
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn headless_uses_the_selected_key_and_only_removes_the_provider_prefix() {
    use std::io::{BufRead, BufReader, Read};
    let home = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    local(
        &home,
        &format!("http://{}/v1", listener.local_addr().unwrap()),
    );
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let mut lines = reader.by_ref().lines().map(Result::unwrap);
        assert_eq!(lines.next().unwrap(), "POST /v1/responses HTTP/1.1");
        let headers: Vec<_> = lines
            .take_while(|s| !s.is_empty())
            .map(|s| s.to_lowercase())
            .collect();
        assert!(headers
            .iter()
            .any(|h| h == "authorization: bearer local-key"));
        let len = headers
            .iter()
            .find_map(|h| h.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["model"], "org/coder");
        assert!(!request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["type"] == "web_search"));
        let reply = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\"}\n\n";
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{reply}").unwrap();
    });
    let output = sakana(&home)
        .env("SAKANA_API_KEY", "individual")
        .env("LOCAL_TEST_KEY", "local-key")
        .env("SAKANA_MAX_RETRIES", "0")
        .env("NO_PROXY", "127.0.0.1")
        .args(["--model", "local/org/coder", "-p", "say ok"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("provider: local"));
    assert!(stderr.contains("model: org/coder"));
    assert!(stderr.contains("api key: env"));
    assert!(!stderr.contains("local-key"));
}
