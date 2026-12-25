use std::io;
use std::process::{Command, Stdio};

#[test]
fn a_closed_pipe_preserves_the_doctor_exit_status() {
    let home = tempfile::tempdir().unwrap();
    // Close the reader before spawning so the test doesn't race with `head`.
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    let mut doctor = Command::new(env!("CARGO_BIN_EXE_sakana"));
    doctor
        .arg("doctor")
        .current_dir(home.path())
        .env("SAKANA_HOME", home.path())
        .env("SAKANA_API_KEY", "test")
        .env_remove("SAKANA_REASONING_EFFORT")
        .stdout(writer.try_clone().unwrap())
        .stderr(writer);

    // With stderr redirected into the same pipe, this used to abort.
    let status = doctor.status().unwrap();
    assert!(status.success(), "{status}");

    // A fallback warning can reach the closed pipe before the report starts.
    let status = doctor
        .env("SAKANA_REASONING_EFFORT", "unsupported")
        .status()
        .unwrap();
    assert!(status.success(), "{status}");

    // Losing stdout must not turn a failed preflight into a success.
    let failed = doctor
        .env_remove("SAKANA_REASONING_EFFORT")
        .args(["--engine", "missing.toml"])
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("failed to load"));
}
