//! Host primitives behind the `sakanacode:tool/sidecar` imports.
//!
//! A wasm tool module cannot spawn a process or hold stdio pipes. This module
//! supplies that one privileged primitive: it owns each declared helper as a
//! stdio child and carries newline-delimited JSON-RPC between the two,
//! resolving only the bare binary name the manifest declares against the app's
//! own directory.
//!
//! Everything here is deliberately synchronous: sidecar imports run on the
//! tool's `spawn_blocking` worker thread, and blocking host calls are not
//! interrupted by the wasm epoch deadline, so each call carries its own
//! timeout. A child needs no reaping: it reads from a stdin pipe that closes
//! when this process exits, and stops at EOF.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::constants::envkey::SIDECAR_DIR as ENV_SIDECAR_DIR;
use crate::constants::sidecar::{DEFAULT_CALL_TIMEOUT, MAX_RESPONSE_BYTES};
use crate::pathutils::is_bare_file_name;
use crate::process_tree::ProcessTree;

/// One running helper: the write half plus the reader thread's routing table.
struct RunningSidecar {
    /// The helper and everything it started, killed when this drops.
    tree: ProcessTree,
    child: Child,
    stdin: ChildStdin,
    /// Waiting `call`s by JSON-RPC id. The reader thread takes the sender; a
    /// dropped receiver (timed-out call) is harmless.
    waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<String>>>>,
}

/// Running children keyed by manifest id, so no module can reach another's.
static CHILDREN: Mutex<Option<HashMap<String, RunningSidecar>>> = Mutex::new(None);

fn with_children<R>(f: impl FnOnce(&mut HashMap<String, RunningSidecar>) -> R) -> R {
    let mut guard = CHILDREN.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(HashMap::new))
}

/// The declared helper for one module, carried into every sidecar import.
#[derive(Debug, Clone)]
pub struct SidecarSpec {
    pub binary: String,
    pub args: Vec<String>,
    pub default_timeout_ms: Option<u32>,
}

/// Resolve the helper inside the sidecar directory. A bare file name only:
/// separators or traversal are refused, so a `[[sidecar]]` can never exec an
/// arbitrary path.
pub(super) fn resolve_binary(name: &str) -> Result<PathBuf, String> {
    if !is_bare_file_name(name) {
        return Err(format!("sidecar binary must be a bare name, got {name:?}"));
    }
    let dir = match std::env::var_os(ENV_SIDECAR_DIR) {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(PathBuf::from))
            .ok_or_else(|| "cannot locate the sidecar directory".to_owned())?,
    };
    let path = dir.join(name);
    if !path.is_file() {
        return Err(format!(
            "sidecar helper {name:?} not found in {} (set {ENV_SIDECAR_DIR} to override)",
            dir.display()
        ));
    }
    Ok(path)
}

/// Ensure `module_id`'s helper is running; spawn it on first use. Drops an
/// exited child so the next call respawns instead of writing to a dead pipe.
pub fn start(module_id: &str, spec: &SidecarSpec) -> Result<(), String> {
    with_children(|children| {
        if let Some(running) = children.get_mut(module_id) {
            match running.child.try_wait() {
                Ok(None) => return Ok(()), // alive
                _ => {
                    children.remove(module_id);
                }
            }
        }
        let path = resolve_binary(&spec.binary)?;
        let mut cmd = Command::new(&path);
        cmd.args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // stderr flows into the app's own log stream.
            .stderr(Stdio::inherit());
        // Its own process group, so the tree reaches what the helper starts.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start sidecar {}: {e}", path.display()))?;
        let tree = ProcessTree::of_std(&child);
        let stdin = child.stdin.take().ok_or("sidecar stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("sidecar stdout unavailable")?;

        let waiters: std::sync::Arc<Mutex<HashMap<String, mpsc::Sender<String>>>> =
            std::sync::Arc::default();
        let reader_waiters = std::sync::Arc::clone(&waiters);
        let owner = module_id.to_owned();
        // One reader per child, demultiplexing stdout lines to waiting calls
        // by id. Ends at EOF; un-routable lines are logged, not fatal.
        std::thread::spawn(move || {
            let mut lines = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match read_bounded_line(&mut lines, &mut line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("sidecar[{owner}] stdout: {e}");
                        break;
                    }
                }
                let trimmed = line.trim_end();
                if trimmed.is_empty() {
                    continue;
                }
                let id = serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|v| v.get("id").map(ToString::to_string));
                let Some(id) = id else {
                    log::debug!("sidecar[{owner}] notification/unparseable line dropped");
                    continue;
                };
                let waiter = {
                    let mut map = reader_waiters
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    map.remove(&id)
                };
                match waiter {
                    // A send error means the caller timed out; drop the line.
                    Some(tx) => drop(tx.send(trimmed.to_owned())),
                    None => log::debug!("sidecar[{owner}] reply for unknown id {id} dropped"),
                }
            }
        });

        children.insert(
            module_id.to_owned(),
            RunningSidecar {
                tree,
                child,
                stdin,
                waiters,
            },
        );
        Ok(())
    })
}

/// `read_line` with a byte ceiling.
fn read_bounded_line(reader: &mut impl BufRead, line: &mut String) -> Result<usize, String> {
    let mut total = 0usize;
    loop {
        let read = reader
            .read_line(line)
            .map_err(|e| format!("read failed: {e}"))?;
        if read == 0 {
            return Ok(total);
        }
        total += read;
        if total > MAX_RESPONSE_BYTES {
            return Err(format!("response line exceeds {MAX_RESPONSE_BYTES} bytes"));
        }
        if line.ends_with('\n') {
            return Ok(total);
        }
    }
}

/// Send one JSON-RPC request and wait for the id-matched response.
pub fn call(
    module_id: &str,
    spec: &SidecarSpec,
    request: &str,
    timeout_ms: u32,
) -> Result<String, String> {
    let id = serde_json::from_str::<Value>(request)
        .map_err(|e| format!("request is not valid JSON: {e}"))?
        .get("id")
        .map(ToString::to_string)
        .ok_or("request has no `id`; use `notify` for notifications")?;

    start(module_id, spec)?;
    let (tx, rx) = mpsc::channel();
    with_children(|children| -> Result<(), String> {
        let running = children.get_mut(module_id).ok_or("sidecar not running")?;
        {
            let mut waiters = running
                .waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if waiters.contains_key(&id) {
                return Err(format!("a call with id {id} is already in flight"));
            }
            waiters.insert(id.clone(), tx);
        }
        write_line(running, request).inspect_err(|_| {
            let mut waiters = running
                .waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            waiters.remove(&id);
        })
    })?;

    let timeout = if timeout_ms == 0 {
        spec.default_timeout_ms
            .map_or(DEFAULT_CALL_TIMEOUT, |ms| Duration::from_millis(ms.into()))
    } else {
        Duration::from_millis(timeout_ms.into())
    };
    rx.recv_timeout(timeout).map_err(|_| {
        // Give up our slot so a late reply is dropped instead of delivered to
        // a future call reusing the id.
        with_children(|children| {
            if let Some(running) = children.get(module_id) {
                let mut waiters = running
                    .waiters
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                waiters.remove(&id);
            }
        });
        format!("sidecar call timed out after {}ms", timeout.as_millis())
    })
}

/// Send one JSON-RPC notification (no reply expected, so no id routing).
pub fn notify(module_id: &str, spec: &SidecarSpec, message: &str) -> Result<(), String> {
    serde_json::from_str::<Value>(message)
        .map_err(|e| format!("notification is not valid JSON: {e}"))?;
    start(module_id, spec)?;
    with_children(|children| {
        let running = children.get_mut(module_id).ok_or("sidecar not running")?;
        write_line(running, message)
    })
}

fn write_line(running: &mut RunningSidecar, body: &str) -> Result<(), String> {
    if body.contains('\n') {
        return Err("message must be a single line".to_owned());
    }
    running
        .stdin
        .write_all(body.as_bytes())
        .and_then(|()| running.stdin.write_all(b"\n"))
        .and_then(|()| running.stdin.flush())
        .map_err(|e| format!("write to sidecar failed: {e}"))
}

/// Stop the module's helper; the next start/call spawns a fresh process.
pub fn stop(module_id: &str) {
    with_children(|children| {
        if let Some(mut running) = children.remove(module_id) {
            // Closing stdin is the polite shutdown; kill covers a child
            // that ignores EOF, and the tree whatever it started.
            drop(running.stdin);
            drop(running.tree);
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
    });
}

/// `ENV_SIDECAR_DIR` is process-global: every test that sets it holds this lock.
#[cfg(test)]
pub static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    use super::TEST_ENV_LOCK as ENV_LOCK;

    fn spec(binary: &str) -> SidecarSpec {
        SidecarSpec {
            binary: binary.to_owned(),
            args: Vec::new(),
            default_timeout_ms: Some(2_000),
        }
    }

    #[test]
    fn binary_resolution_refuses_paths() {
        for bad in ["", "a/b", "..", ".", "a\\b", "/bin/sh"] {
            assert!(resolve_binary(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn missing_binary_names_the_directory_and_override() {
        let _env = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = std::env::temp_dir();
        std::env::set_var(ENV_SIDECAR_DIR, &dir);
        let err = resolve_binary("no-such-helper-xyz").unwrap_err();
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(err.contains("no-such-helper-xyz"), "{err}");
        assert!(err.contains(ENV_SIDECAR_DIR), "{err}");
    }

    /// End to end against a real child: `cat` echoes each request line back,
    /// which is an id-matched JSON-RPC reply.
    #[test]
    #[cfg(unix)]
    fn call_round_trips_and_stop_respawns() {
        let _env = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/bin");
        let spec = spec("cat");
        let module = "test-module/cat";

        let reply = call(module, &spec, r#"{"id":1,"method":"ping"}"#, 0).unwrap();
        assert_eq!(reply, r#"{"id":1,"method":"ping"}"#);

        // A second concurrent-style call with a different id also routes.
        let reply = call(module, &spec, r#"{"id":"two","method":"ping"}"#, 0).unwrap();
        assert!(reply.contains("\"two\""));

        // Notifications write without waiting.
        notify(module, &spec, r#"{"method":"notifications/x"}"#).unwrap();

        stop(module);
        // After stop, a call spawns a fresh child and still works.
        let reply = call(module, &spec, r#"{"id":3}"#, 0).unwrap();
        assert_eq!(reply, r#"{"id":3}"#);
        stop(module);
        std::env::remove_var(ENV_SIDECAR_DIR);
    }

    /// Stopping a helper also kills what it started.
    #[test]
    #[cfg(unix)]
    fn stop_kills_what_the_helper_started() {
        use crate::process_tree::testing::{is_running, stops_running};

        let _env = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/bin");
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // A helper that starts a child, then serves like `cat`.
        let spec = SidecarSpec {
            binary: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                r#"sleep 300 >/dev/null 2>&1 & echo $! > "$0"; exec cat"#.to_owned(),
                pidfile.display().to_string(),
            ],
            default_timeout_ms: Some(2_000),
        };
        let module = "test-module/spawning";

        // The reply comes from `cat`, so the pid is written by now.
        call(module, &spec, r#"{"id":1}"#, 0).unwrap();
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(is_running(pid));

        stop(module);
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(stops_running(pid), "the helper's child {pid} survived stop");
    }

    #[test]
    fn call_requires_an_id_and_valid_json() {
        let s = spec("cat");
        assert!(call("m", &s, "not json", 0).unwrap_err().contains("JSON"));
        assert!(call("m", &s, r#"{"method":"x"}"#, 0)
            .unwrap_err()
            .contains("no `id`"));
    }

    #[test]
    fn messages_must_be_single_line() {
        let _env = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/bin");
        let s = spec("cat");
        let err = call("test-module/nl", &s, "{\"id\":9,\n\"x\":1}", 0).unwrap_err();
        stop("test-module/nl");
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(err.contains("single line"), "{err}");
    }
}
