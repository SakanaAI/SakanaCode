//! Host primitives behind the `sakanacode:tool/sidecar` imports.
//!
//! A wasm tool module cannot spawn a process or hold stdio pipes. This module
//! supplies that one privileged primitive: it owns each declared helper as a
//! stdio child ([`pipe`]) and carries JSON-RPC lines between the two,
//! resolving only the bare binary name the manifest declares against the app's
//! own directory.
//!
//! Everything here is deliberately synchronous: sidecar imports run on the
//! tool's `spawn_blocking` worker thread, and blocking host calls are not
//! interrupted by the wasm epoch deadline, so each call carries its own
//! timeout.

mod pipe;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;

use crate::constants::envkey::SIDECAR_DIR as ENV_SIDECAR_DIR;
use crate::constants::sidecar::DEFAULT_CALL_TIMEOUT;
use crate::pathutils::is_bare_file_name;

/// One running helper: the link plus the calls waiting on it.
struct RunningSidecar {
    link: pipe::Pipe,
    replies: Replies,
}

/// Running helpers keyed by manifest id, so no module can reach another's.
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

/// A waiting call's end of its reply; `Err` is why none will come.
type Waiter = mpsc::Sender<Result<String, String>>;

/// The calls waiting for a reply, by JSON-RPC id. A dropped receiver
/// (timed-out call) is harmless.
#[derive(Clone, Default)]
struct Replies(Arc<Mutex<HashMap<String, Waiter>>>);

impl Replies {
    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<String, Waiter>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hand one line from the helper to the call waiting for its id.
    /// Un-routable lines are logged, not fatal.
    fn route(&self, line: &str) {
        let id = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("id").map(ToString::to_string));
        let Some(id) = id else {
            log::debug!("sidecar notification/unparseable line dropped");
            return;
        };
        let waiter = self.waiting().remove(&id);
        match waiter {
            // A send error means the caller timed out; drop the line.
            Some(waiter) => drop(waiter.send(Ok(line.to_owned()))),
            None => log::debug!("sidecar reply for unknown id {id} dropped"),
        }
    }

    /// The link is over: fail every waiting call now instead of at its timeout.
    fn close(&self, reason: &str) {
        let waiters: Vec<Waiter> = self.waiting().drain().map(|(_, waiter)| waiter).collect();
        for waiter in waiters {
            drop(waiter.send(Err(reason.to_owned())));
        }
    }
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

/// Ensure `module_id`'s helper is running; start it on first use. Drops a dead
/// link so the next call starts a new one instead of writing into it.
pub fn start(module_id: &str, spec: &SidecarSpec) -> Result<(), String> {
    with_children(|children| {
        if let Some(running) = children.get_mut(module_id) {
            if running.link.is_alive() {
                return Ok(());
            }
            children.remove(module_id);
        }
        let replies = Replies::default();
        let link = pipe::spawn(spec, replies.clone())?;
        children.insert(module_id.to_owned(), RunningSidecar { link, replies });
        Ok(())
    })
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
            let mut waiting = running.replies.waiting();
            if waiting.contains_key(&id) {
                return Err(format!("a call with id {id} is already in flight"));
            }
            waiting.insert(id.clone(), tx);
        }
        running.link.send(request).inspect_err(|_| {
            running.replies.waiting().remove(&id);
        })
    })?;

    let timeout = if timeout_ms == 0 {
        spec.default_timeout_ms
            .map_or(DEFAULT_CALL_TIMEOUT, |ms| Duration::from_millis(ms.into()))
    } else {
        Duration::from_millis(timeout_ms.into())
    };
    rx.recv_timeout(timeout).unwrap_or_else(|_| {
        // Give up our slot so a late reply is dropped instead of delivered to
        // a future call reusing the id.
        with_children(|children| {
            if let Some(running) = children.get(module_id) {
                running.replies.waiting().remove(&id);
            }
        });
        Err(format!(
            "sidecar call timed out after {}ms",
            timeout.as_millis()
        ))
    })
}

/// Send one JSON-RPC notification (no reply expected, so no id routing).
pub fn notify(module_id: &str, spec: &SidecarSpec, message: &str) -> Result<(), String> {
    serde_json::from_str::<Value>(message)
        .map_err(|e| format!("notification is not valid JSON: {e}"))?;
    start(module_id, spec)?;
    with_children(|children| {
        let running = children.get_mut(module_id).ok_or("sidecar not running")?;
        running.link.send(message)
    })
}

/// Stop the module's helper; the next start/call gets a fresh process.
pub fn stop(module_id: &str) {
    let running = with_children(|children| children.remove(module_id));
    // Outside the lock: closing waits for the helper to exit.
    if let Some(running) = running {
        running.link.close();
    }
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

    /// A helper that exits fails the waiting call at once, not at its timeout.
    #[test]
    #[cfg(unix)]
    fn a_call_fails_when_the_helper_exits() {
        let _env = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/usr/bin");
        let spec = spec("true");
        let err = call("test-module/true", &spec, r#"{"id":1}"#, 0).unwrap_err();
        stop("test-module/true");
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(!err.contains("timed out"), "{err}");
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
