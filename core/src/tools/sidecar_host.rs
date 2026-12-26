//! Host primitives behind the `sakanacode:tool/sidecar` imports.
//!
//! A wasm tool module cannot spawn a process or hold stdio pipes. This module
//! supplies that one privileged primitive: it owns each declared helper as a
//! long-running child process and carries JSON-RPC lines between the two,
//! resolving only the bare binary name the manifest declares against the app's
//! own directory.
//!
//! Everything here is deliberately synchronous: sidecar imports run on the
//! tool's `spawn_blocking` worker thread, and blocking host calls are not
//! interrupted by the wasm epoch deadline, so each call carries its own
//! timeout.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::constants::envkey::SIDECAR_DIR as ENV_SIDECAR_DIR;
use crate::constants::sidecar::{DEFAULT_CALL_TIMEOUT, MAX_RESPONSE_BYTES};
use crate::pathutils::is_bare_file_name;
use crate::subprocess::{
    Channel, ChannelReader, ChannelWriter, NativeProc, NativeProcOpts, ProcGroup, ProcKind,
};

/// The declared helper for one module, carried into every sidecar import.
#[derive(Debug, Clone)]
pub struct SidecarSpec {
    pub binary: String,
    pub args: Vec<String>,
    pub default_timeout_ms: Option<u32>,
}

/// A waiting call's end of its reply; `Err` is why none will come.
type Waiter = mpsc::Sender<Result<String, String>>;

/// The calls waiting for a reply, by JSON-RPC call id.
#[derive(Clone, Default)]
struct WaitList(Arc<Mutex<HashMap<String, Waiter>>>);

impl WaitList {
    fn waiting(&self) -> MutexGuard<'_, HashMap<String, Waiter>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register `call_id` as waiting; duplicated ids are refused.
    fn register(&self, call_id: &str, waiter: Waiter) -> Result<(), String> {
        let mut waiting = self.waiting();
        if waiting.contains_key(call_id) {
            return Err(format!("a call with id {call_id} is already in flight"));
        }
        waiting.insert(call_id.to_owned(), waiter);
        drop(waiting);
        Ok(())
    }

    /// Remove one waiting call.
    fn remove(&self, call_id: &str) {
        self.waiting().remove(call_id);
    }

    /// Hand one line from the helper to the call waiting for its id.
    /// Un-routable lines are logged, not fatal.
    fn route(&self, line: &str) {
        let call_id = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("id").map(ToString::to_string));
        let Some(call_id) = call_id else {
            log::debug!("sidecar notification/unparseable line dropped");
            return;
        };
        let waiter = self.waiting().remove(&call_id);
        match waiter {
            // A send error means the caller timed out; drop the line.
            Some(waiter) => drop(waiter.send(Ok(line.to_owned()))),
            None => log::debug!("sidecar reply for unknown id {call_id} dropped"),
        }
    }

    /// The link is over: fail every waiting call now instead of at its timeout.
    fn close(&self, reason: &str) {
        let mut waiting = self.waiting();
        let waiters: Vec<Waiter> = waiting.drain().map(|(_, waiter)| waiter).collect();
        drop(waiting);
        for waiter in waiters {
            drop(waiter.send(Err(reason.to_owned())));
        }
    }
}

/// Routing state and writer for one running sidecar process.
#[derive(Clone)]
struct RunningSidecar {
    generation: u64,
    writer: ChannelWriter,
    replies: WaitList,
    reader_alive: Arc<AtomicBool>,
}

/// Running sidecars keyed by process id.
static SIDECARS: Mutex<BTreeMap<String, RunningSidecar>> = Mutex::new(BTreeMap::new());

/// Resolve the helper inside the sidecar directory.
///
/// A bare file name only: separators or traversal are refused, so a
/// `[[sidecar]]` can never exec an arbitrary path.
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

fn sidecar_process_id(module_id: &str, spec: &SidecarSpec) -> String {
    format!("{module_id}/{}", spec.binary)
}

fn native_proc(
    proc_group: &Arc<Mutex<ProcGroup>>,
    process_id: &str,
    spec: &SidecarSpec,
) -> Result<Arc<NativeProc>, String> {
    let mut group = proc_group.lock().unwrap_or_else(PoisonError::into_inner);
    let native = if let Some(info) = group.process(process_id) {
        if *info.kind() != ProcKind::ToolSidecar || *info.channel() != Channel::Pipe {
            return Err(format!(
                "process {process_id:?} is not a pipe-backed tool sidecar"
            ));
        }
        info.native()
    } else {
        let path = resolve_binary(&spec.binary)?;
        let mut opts = NativeProcOpts::new(path).with_proc_id(process_id);
        for arg in &spec.args {
            opts = opts.arg(arg);
        }
        let info = group
            .start_shared_native(opts, ProcKind::ToolSidecar)
            .map_err(|error| error.to_string())?;
        info.native()
    };
    let native = native.ok_or_else(|| format!("process {process_id:?} cannot run"))?;
    drop(group);
    Ok(native)
}

fn ensure_running(
    proc_group: &Arc<Mutex<ProcGroup>>,
    module_id: &str,
    spec: &SidecarSpec,
) -> Result<RunningSidecar, String> {
    let process_id = sidecar_process_id(module_id, spec);
    let native = native_proc(proc_group, &process_id, spec)?;
    let channel = native.channel()?;
    let mut sidecars = SIDECARS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(running) = sidecars.get(&process_id) {
        if running.generation == channel.generation && running.reader_alive.load(Ordering::Acquire)
        {
            let running = running.clone();
            drop(sidecars);
            return Ok(running);
        }
    }
    if let Some(stale) = sidecars.remove(&process_id) {
        stale.replies.close("the sidecar exited");
    }

    let replies = WaitList::default();
    let reader_alive = Arc::new(AtomicBool::new(true));
    spawn_reader(
        process_id.clone(),
        channel.reader,
        replies.clone(),
        Arc::clone(&reader_alive),
    );
    let running = RunningSidecar {
        generation: channel.generation,
        writer: channel.writer,
        replies,
        reader_alive,
    };
    sidecars.insert(process_id, running.clone());
    drop(sidecars);
    Ok(running)
}

fn spawn_reader(
    process_id: String,
    reader: ChannelReader,
    replies: WaitList,
    reader_alive: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut lines = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match read_bounded_line(&mut lines, &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) => {
                    log::warn!("sidecar stdout: {e}");
                    break;
                }
            }
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                replies.route(trimmed);
            }
        }
        replies.close("the sidecar exited");
        reader_alive.store(false, Ordering::Release);
        forget_reader(&process_id, &reader_alive);
    });
}

fn forget_reader(process_id: &str, reader_alive: &Arc<AtomicBool>) {
    let mut sidecars = SIDECARS.lock().unwrap_or_else(PoisonError::into_inner);
    let stale = sidecars
        .get(process_id)
        .is_some_and(|running| Arc::ptr_eq(&running.reader_alive, reader_alive));
    if stale {
        sidecars.remove(process_id);
    }
}

fn send_line(writer: &mut ChannelWriter, line: &str) -> Result<(), String> {
    if line.contains('\n') {
        return Err("message must be a single line".to_owned());
    }
    writer
        .write_all(line.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .map_err(|e| format!("write to sidecar failed: {e}"))
}

fn call_id(request: &str) -> Result<String, String> {
    serde_json::from_str::<Value>(request)
        .map_err(|e| format!("request is not valid JSON: {e}"))?
        .get("id")
        .map(ToString::to_string)
        .ok_or_else(|| "request has no `id`; use `notify` for notifications".to_owned())
}

/// Ensure `module_id`'s helper is running; start it on first use.
pub fn start(
    proc_group: &Arc<Mutex<ProcGroup>>,
    module_id: &str,
    spec: &SidecarSpec,
) -> Result<(), String> {
    ensure_running(proc_group, module_id, spec).map(|_| ())
}

/// Send one JSON-RPC request and wait for the id-matched response.
pub fn call(
    proc_group: &Arc<Mutex<ProcGroup>>,
    module_id: &str,
    spec: &SidecarSpec,
    request: &str,
    timeout_ms: u32,
) -> Result<String, String> {
    let call_id = call_id(request)?;
    let running = ensure_running(proc_group, module_id, spec)?;
    let timeout = if timeout_ms == 0 {
        spec.default_timeout_ms
            .map_or(DEFAULT_CALL_TIMEOUT, |ms| Duration::from_millis(ms.into()))
    } else {
        Duration::from_millis(timeout_ms.into())
    };

    let (tx, rx) = mpsc::channel();
    running.replies.register(&call_id, tx)?;
    let mut writer = running.writer.clone();
    if let Err(error) = send_line(&mut writer, request) {
        running.replies.remove(&call_id);
        return Err(error);
    }
    rx.recv_timeout(timeout).unwrap_or_else(|_| {
        // Give up our slot so a late reply is dropped instead of delivered to
        // a future call reusing the id.
        running.replies.remove(&call_id);
        Err(format!(
            "sidecar call timed out after {}ms",
            timeout.as_millis()
        ))
    })
}

/// Send one JSON-RPC notification (no reply expected, so no id routing).
pub fn notify(
    proc_group: &Arc<Mutex<ProcGroup>>,
    module_id: &str,
    spec: &SidecarSpec,
    message: &str,
) -> Result<(), String> {
    serde_json::from_str::<Value>(message)
        .map_err(|e| format!("notification is not valid JSON: {e}"))?;
    let running = ensure_running(proc_group, module_id, spec)?;
    let mut writer = running.writer;
    send_line(&mut writer, message)
}

/// Stop the module's helper; the next start/call gets a fresh process.
pub fn stop(proc_group: &Arc<Mutex<ProcGroup>>, module_id: &str, spec: &SidecarSpec) {
    let process_id = sidecar_process_id(module_id, spec);
    let running = SIDECARS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&process_id);
    if let Some(running) = running {
        running.replies.close("the sidecar exited");
    }

    let info = proc_group
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&process_id);
    // Outside the group lock: closing waits for the helper to exit.
    if let Some(native) = info.and_then(|info| info.native()) {
        native.stop();
    }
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

/// `ENV_SIDECAR_DIR` is process-global: every test that sets it holds this lock.
#[cfg(test)]
static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn group() -> Arc<Mutex<ProcGroup>> {
        Arc::new(Mutex::new(ProcGroup::default()))
    }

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
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = std::env::temp_dir();
        std::env::set_var(ENV_SIDECAR_DIR, &dir);
        let err = resolve_binary("no-such-helper-xyz").unwrap_err();
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(err.contains("no-such-helper-xyz"), "{err}");
        assert!(err.contains(ENV_SIDECAR_DIR), "{err}");
    }

    #[test]
    fn shared_sidecar_is_registered_as_a_pipe_tool_sidecar() {
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/bin");
        let proc_group = group();
        let spec = spec("cat");
        start(&proc_group, "test-module/layout", &spec).unwrap();
        let group = proc_group.lock().unwrap();
        let info = group
            .process("test-module/layout/cat")
            .expect("sidecar registered");
        let kind = info.kind().clone();
        let channel = info.channel().clone();
        drop(group);
        assert_eq!(kind, ProcKind::ToolSidecar);
        assert_eq!(channel, Channel::Pipe);
        stop(&proc_group, "test-module/layout", &spec);
        std::env::remove_var(ENV_SIDECAR_DIR);
    }

    /// End to end against a real child: `cat` echoes each request line back,
    /// which is an id-matched JSON-RPC reply.
    #[test]
    #[cfg(unix)]
    fn call_round_trips_and_stop_respawns() {
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/bin");
        let spec = spec("cat");
        let module = "test-module/cat";
        let group = group();

        let reply = call(&group, module, &spec, r#"{"id":1,"method":"ping"}"#, 0).unwrap();
        assert_eq!(reply, r#"{"id":1,"method":"ping"}"#);

        // A second concurrent-style call with a different id also routes.
        let reply = call(&group, module, &spec, r#"{"id":"two","method":"ping"}"#, 0).unwrap();
        assert!(reply.contains("\"two\""));

        // Notifications write without waiting.
        notify(&group, module, &spec, r#"{"method":"notifications/x"}"#).unwrap();

        stop(&group, module, &spec);
        // After stop, a call spawns a fresh child and still works.
        let reply = call(&group, module, &spec, r#"{"id":3}"#, 0).unwrap();
        assert_eq!(reply, r#"{"id":3}"#);
        stop(&group, module, &spec);
        std::env::remove_var(ENV_SIDECAR_DIR);
    }

    /// A helper that exits fails the waiting call at once, not at its timeout.
    #[test]
    #[cfg(unix)]
    fn a_call_fails_when_the_helper_exits() {
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/usr/bin");
        let spec = spec("true");
        let group = group();
        let err = call(&group, "test-module/true", &spec, r#"{"id":1}"#, 0).unwrap_err();
        stop(&group, "test-module/true", &spec);
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(!err.contains("timed out"), "{err}");
    }

    /// Stopping a helper also kills what it started.
    #[test]
    #[cfg(unix)]
    fn stop_kills_what_the_helper_started() {
        use crate::process_tree::testing::{is_running, stops_running};

        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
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
        let group = group();

        // The reply comes from `cat`, so the pid is written by now.
        call(&group, module, &spec, r#"{"id":1}"#, 0).unwrap();
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(is_running(pid));

        stop(&group, module, &spec);
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(stops_running(pid), "the helper's child {pid} survived stop");
    }

    #[test]
    fn call_requires_an_id_and_valid_json() {
        let s = spec("cat");
        let group = group();
        assert!(call(&group, "m", &s, "not json", 0)
            .unwrap_err()
            .contains("JSON"));
        assert!(call(&group, "m", &s, r#"{"method":"x"}"#, 0)
            .unwrap_err()
            .contains("no `id`"));
    }

    #[test]
    fn messages_must_be_single_line() {
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        std::env::set_var(ENV_SIDECAR_DIR, "/bin");
        let s = spec("cat");
        let group = group();
        let err = call(&group, "test-module/nl", &s, "{\"id\":9,\n\"x\":1}", 0).unwrap_err();
        stop(&group, "test-module/nl", &s);
        std::env::remove_var(ENV_SIDECAR_DIR);
        assert!(err.contains("single line"), "{err}");
    }
}
