use std::path::Path;
use std::process::Command;

fn sakana(home: &Path) -> Command {
    let mut sakana = Command::new(env!("CARGO_BIN_EXE_sakana"));
    sakana
        .current_dir(home)
        .env("SAKANA_HOME", home.join("state"))
        .env("SAKANA_API_KEY", "test")
        .env("SAKANA_BASE_URL", "http://127.0.0.1:1")
        .env("SAKANA_MAX_RETRIES", "0")
        .env("NO_PROXY", "127.0.0.1")
        .env_remove("SAKANA_REASONING_EFFORT");
    sakana
}

#[test]
fn a_missing_folder_fails_a_json_run_and_is_not_created() {
    let home = tempfile::tempdir().unwrap();
    let run = sakana(home.path())
        .args(["exec", "hi", "--json", "-C", "no-such-folder"])
        .output()
        .unwrap();

    let stdout = String::from_utf8(run.stdout).unwrap();
    let lines = stdout.lines().collect::<Vec<_>>();
    let [line] = lines[..] else {
        panic!("expected one line, got:\n{stdout}");
    };
    let event: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(event["type"], "turn.failed");
    let message = event["error"]["message"].as_str().unwrap();
    assert!(message.contains("no-such-folder"), "{message}");
    assert_eq!(String::from_utf8_lossy(&run.stderr), "");
    assert_eq!(run.status.code(), Some(1));
    assert!(!home.path().join("no-such-folder").exists());
}

#[cfg(unix)]
#[test]
fn a_symlinked_folder_belongs_to_the_repository_it_points_into() {
    let home = tempfile::tempdir().unwrap();
    let subfolder = home.path().join("repo/sub");
    std::fs::create_dir_all(&subfolder).unwrap();
    std::fs::create_dir(home.path().join("repo/.git")).unwrap();
    std::os::unix::fs::symlink(&subfolder, home.path().join("link")).unwrap();

    let doctor = sakana(home.path())
        .args(["doctor", "-C", "link"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&doctor.stdout);
    assert!(stdout.contains("git repo   yes"), "{stdout}");
}
