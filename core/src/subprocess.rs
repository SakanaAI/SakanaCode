//! Per-session process manager.
//!
//! Process manager is per-session but each process can be shared between sessions.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use crate::process_tree::ProcessTree;

/// Errors returned while registering a process.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// A process with the same id is already registered in this group.
    DuplicatedProcId {
        /// The duplicate process id.
        proc_id: String,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicatedProcId { proc_id } => {
                write!(f, "process id {proc_id:?} is already registered")
            }
        }
    }
}

/// Registry of live shared processes, keyed by process id.
///
/// The registry holds only weak references: the process ends once all
/// `ProcGroup`s owning it have dropped.
static SHARED_PROC_REGISTRY: Mutex<BTreeMap<String, Weak<Proc>>> = Mutex::new(BTreeMap::new());

/// Processes owned by one agent tree.
#[derive(Clone, Debug, Default)]
pub struct ProcGroup {
    /// Map from string process id to process.
    ///
    /// Process ID is a string formatted as "<module-id>/<process-name>"
    processes: BTreeMap<String, ProcInfo>,
}

/// Process group for host-tool calls that do not belong to an agent session.
static GLOBAL_PROC_GROUP: OnceLock<Arc<Mutex<ProcGroup>>> = OnceLock::new();

impl ProcGroup {
    /// Get the process-wide group for host calls without an agent session.
    pub fn global() -> Arc<Mutex<Self>> {
        Arc::clone(GLOBAL_PROC_GROUP.get_or_init(|| Arc::new(Mutex::new(Self::default()))))
    }

    /// Register a process owned only by this group.
    ///
    /// Registration does not start the process. The first
    /// [`NativeProc::channel`] call starts it lazily; if it has already
    /// exited, the next call to [`NativeProc::channel`] starts a new process.
    #[allow(dead_code, reason = "entry point for future private native processes")]
    pub fn register_native(
        &mut self,
        opts: NativeProcOpts,
        kind: ProcKind,
    ) -> Result<ProcInfo, Error> {
        let proc_id = opts.proc_id().to_owned();
        let proc = Proc::Native(Arc::new(opts.build()));
        self.insert_proc(proc_id, kind, proc, ChannelKind::Pipe)
    }

    /// Register a process shared by every session with the same process id.
    ///
    /// Registration does not start the process. The first
    /// [`NativeProc::channel`] call starts it lazily; if it has already
    /// exited, the next call to [`NativeProc::channel`] starts a new process.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let group = ProcGroup::default();
    /// let opts = NativeProcOpts::new(PathBuf::from("/bin/cat"))
    ///     .with_proc_id("@example/tool/sidecar");
    ///
    /// let proc = group
    ///     .lock()
    ///     .unwrap()
    ///     .register_shared_native(opts, ProcKind::ToolSidecar)
    ///     .unwrap();
    ///
    /// let channel = proc.channel().unwrap();
    /// let _reader = channel.reader();
    /// let _writer = channel.writer();
    /// ```
    pub fn register_shared_native(
        &mut self,
        opts: NativeProcOpts,
        kind: ProcKind,
    ) -> Result<ProcInfo, Error> {
        let proc_id = opts.proc_id().to_owned();
        let proc = Proc::shared_native(&proc_id, opts);
        self.insert_proc(proc_id, kind, Proc::Shared(proc), ChannelKind::Pipe)
    }

    /// Get the registered process with `proc_id`.
    pub fn process(&self, proc_id: &str) -> Option<&ProcInfo> {
        self.processes.get(proc_id)
    }

    /// Remove the registered process with `proc_id`.
    pub fn remove(&mut self, proc_id: &str) -> Option<ProcInfo> {
        self.processes.remove(proc_id)
    }

    fn insert_proc(
        &mut self,
        proc_id: String,
        kind: ProcKind,
        proc: Proc,
        channel: ChannelKind,
    ) -> Result<ProcInfo, Error> {
        if self.processes.contains_key(&proc_id) {
            return Err(Error::DuplicatedProcId { proc_id });
        }
        let procinfo = ProcInfo {
            proc,
            kind,
            channel,
        };
        self.processes.insert(proc_id, procinfo.clone());
        Ok(procinfo)
    }
}

/// One process registered in a [`ProcGroup`].
#[derive(Clone, Debug)]
pub struct ProcInfo {
    proc: Proc,
    kind: ProcKind,
    channel: ChannelKind,
}

impl ProcInfo {
    /// Get the native process behind this entry.
    pub fn native(&self) -> Option<Arc<NativeProc>> {
        self.proc.native()
    }

    /// Open the process channel, starting the process lazily if needed.
    pub fn channel(&self) -> Result<Channel, String> {
        self.proc.channel()
    }

    /// Get the process kind.
    pub fn kind(&self) -> &ProcKind {
        &self.kind
    }

    /// Get the channel kind.
    pub fn channel_kind(&self) -> &ChannelKind {
        &self.channel
    }
}

/// The role of a process registered in a [`ProcGroup`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcKind {
    /// A helper process driven by a tool module.
    ToolSidecar,
    /// A helper process driven by a middleware module.
    #[allow(dead_code, reason = "reserved for middleware sidecar processes")]
    MiddlewareSidecar,
}

#[derive(Clone, Debug)]
enum Proc {
    Shared(Arc<Self>),
    Native(Arc<NativeProc>),
    #[allow(dead_code, reason = "reserved for stopped process placeholders")]
    Tombstone,
}

impl Proc {
    /// Open this process's channel.
    fn channel(&self) -> Result<Channel, String> {
        match self {
            Self::Shared(proc) => proc.channel(),
            Self::Native(proc) => proc.channel(),
            Self::Tombstone => Err("process has no channel".to_owned()),
        }
    }

    /// Create a shared native process and register it to the registry.
    fn shared_native(proc_id: &str, opts: NativeProcOpts) -> Arc<Self> {
        let mut registry = SHARED_PROC_REGISTRY
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(proc) = registry.get(proc_id).and_then(Weak::upgrade) {
            return proc;
        }
        let proc = Arc::new(Self::Native(Arc::new(opts.build())));
        registry.insert(proc_id.to_owned(), Arc::downgrade(&proc));
        proc
    }

    /// Unwrap native proc inside if there is.
    fn native(&self) -> Option<Arc<NativeProc>> {
        match self {
            Self::Shared(proc) => proc.native(),
            Self::Native(proc) => Some(Arc::clone(proc)),
            Self::Tombstone => None,
        }
    }
}

/// The transport used to communicate with a registered process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChannelKind {
    /// Pipe endpoints connected to the child process's stdio.
    Pipe,
    /// A TCP socket; not implemented yet.
    #[allow(dead_code, reason = "reserved for TCP-backed processes")]
    Tcp,
    // Xpc
}

/// Read handle for one running native process channel.
#[derive(Clone)]
pub struct ChannelReader(ChannelReaderInner);

#[derive(Clone)]
enum ChannelReaderInner {
    Pipe(Arc<Mutex<ChildStdout>>),
    #[allow(dead_code, reason = "TCP channel is not implemented yet")]
    Tcp(Arc<Mutex<TcpStream>>),
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &self.0 {
            ChannelReaderInner::Pipe(stdout) => stdout
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .read(buf),
            ChannelReaderInner::Tcp(_) => unimplemented!("TCP channel is not implemented"),
        }
    }
}

/// Write handle for one running native process channel.
#[derive(Clone)]
pub struct ChannelWriter(ChannelWriterInner);

#[derive(Clone)]
enum ChannelWriterInner {
    Pipe(Arc<Mutex<ChildStdin>>),
    #[allow(dead_code, reason = "TCP channel is not implemented yet")]
    Tcp(Arc<Mutex<TcpStream>>),
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match &self.0 {
            ChannelWriterInner::Pipe(stdin) => stdin
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write(buf),
            ChannelWriterInner::Tcp(_) => unimplemented!("TCP channel is not implemented"),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &self.0 {
            ChannelWriterInner::Pipe(stdin) => {
                stdin.lock().unwrap_or_else(PoisonError::into_inner).flush()
            }
            ChannelWriterInner::Tcp(_) => unimplemented!("TCP channel is not implemented"),
        }
    }
}

/// Channel endpoints held by a running native process.
enum ChannelOpener {
    Pipe {
        stdin: Arc<Mutex<ChildStdin>>,
        stdout: Arc<Mutex<ChildStdout>>,
    },
    #[allow(dead_code, reason = "TCP channel is not implemented yet")]
    Tcp { stream: Arc<Mutex<TcpStream>> },
}

impl ChannelOpener {
    fn reader(&self) -> ChannelReader {
        match self {
            Self::Pipe { stdout, .. } => {
                ChannelReader(ChannelReaderInner::Pipe(Arc::clone(stdout)))
            }
            Self::Tcp { stream } => ChannelReader(ChannelReaderInner::Tcp(Arc::clone(stream))),
        }
    }

    fn writer(&self) -> ChannelWriter {
        match self {
            Self::Pipe { stdin, .. } => ChannelWriter(ChannelWriterInner::Pipe(Arc::clone(stdin))),
            Self::Tcp { stream } => ChannelWriter(ChannelWriterInner::Tcp(Arc::clone(stream))),
        }
    }
}

/// Channel endpoints and generation of one running native process.
#[derive(Clone)]
pub struct Channel {
    /// Identifies this process start; changes after a restart.
    generation: u64,
    /// Read handle for the process channel.
    reader: ChannelReader,
    /// Write handle for the process channel.
    writer: ChannelWriter,
}

impl Channel {
    /// Get generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Get reader.
    pub fn reader(&self) -> ChannelReader {
        self.reader.clone()
    }

    /// Get writer.
    pub fn writer(&self) -> ChannelWriter {
        self.writer.clone()
    }
}

/// Running native process and its channel.
struct NativeProcState {
    generation: u64,
    child: Child,
    tree: Option<ProcessTree>,
    channel: ChannelOpener,
}

impl NativeProcState {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for NativeProcState {
    fn drop(&mut self) {
        drop(self.tree.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A native process managed by a [`ProcGroup`].
pub struct NativeProc {
    opts: NativeProcOpts,
    state: Mutex<Option<NativeProcState>>,
}

impl std::fmt::Debug for NativeProc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeProc")
            .field("opts", &self.opts)
            .finish_non_exhaustive()
    }
}

impl NativeProc {
    /// Start the process on first use, or restart it after it exits.
    fn ensure_started_locked(&self, state: &mut Option<NativeProcState>) -> Result<(), String> {
        if state.as_mut().is_some_and(NativeProcState::is_alive) {
            return Ok(());
        }
        *state = None;
        *state = Some(self.opts.spawn()?);
        Ok(())
    }

    /// Start the process if needed and return its channel handles.
    pub fn channel(&self) -> Result<Channel, String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.ensure_started_locked(&mut state)?;
        let channel = {
            let state = state
                .as_ref()
                .ok_or_else(|| "subprocess is not running".to_owned())?;
            Channel {
                generation: state.generation,
                reader: state.channel.reader(),
                writer: state.channel.writer(),
            }
        };
        drop(state);
        Ok(channel)
    }

    /// Stop the running process without discarding the shared process identity.
    pub fn stop(&self) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(state);
    }
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Build options for a native process.
#[derive(Clone, Debug, Default)]
pub struct NativeProcOpts {
    proc_id: String,
    executable: PathBuf,
    args: Vec<String>,
}

impl NativeProcOpts {
    /// Create options that launch `executable`.
    pub fn new(executable: PathBuf) -> Self {
        Self {
            executable,
            ..Self::default()
        }
    }

    /// Set the unique process id used by the owning [`ProcGroup`].
    pub fn with_proc_id(mut self, proc_id: &str) -> Self {
        self.proc_id = proc_id.to_owned();
        self
    }

    /// Append one fixed argument passed on launch.
    pub fn arg(mut self, arg: &str) -> Self {
        self.args.push(arg.to_owned());
        self
    }

    /// Get the process id these options register under.
    pub fn proc_id(&self) -> &str {
        &self.proc_id
    }

    fn build(self) -> NativeProc {
        NativeProc {
            opts: self,
            state: Mutex::new(None),
        }
    }

    fn spawn(&self) -> Result<NativeProcState, String> {
        let mut cmd = Command::new(&self.executable);
        cmd.args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // Its own process group, so the tree reaches what the process starts.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start subprocess {}: {e}", self.executable.display()))?;
        let tree = ProcessTree::of_std(&child);
        let stdin = child.stdin.take().ok_or("subprocess stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("subprocess stdout unavailable")?;

        Ok(NativeProcState {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            child,
            tree: Some(tree),
            channel: ChannelOpener::Pipe {
                stdin: Arc::new(Mutex::new(stdin)),
                stdout: Arc::new(Mutex::new(stdout)),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::io::{BufRead, BufReader};

    #[test]
    fn shared_native_is_reused_between_proc_groups() {
        let first = ProcGroup::default();
        let second = ProcGroup::default();
        let mut first = first;
        let mut second = second;
        let opts = || {
            NativeProcOpts::new(PathBuf::from("/bin/cat"))
                .with_proc_id("test/subprocess/shared-cat")
        };
        let a = first
            .register_shared_native(opts(), ProcKind::ToolSidecar)
            .unwrap()
            .native()
            .unwrap();
        let b = second
            .register_shared_native(opts(), ProcKind::ToolSidecar)
            .unwrap()
            .native()
            .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        a.stop();
    }

    #[test]
    fn shared_native_ends_when_no_proc_group_owns_it() {
        let proc_id = "test/subprocess/weak-cat";
        let weak = {
            let mut group = ProcGroup::default();
            let native = group
                .register_shared_native(
                    NativeProcOpts::new(PathBuf::from("/bin/cat")).with_proc_id(proc_id),
                    ProcKind::ToolSidecar,
                )
                .unwrap()
                .native()
                .unwrap();
            let weak = Arc::downgrade(&native);
            assert!(weak.upgrade().is_some());
            weak
        };
        assert!(weak.upgrade().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn pipe_channel_round_trips_and_restarts_with_new_generation() {
        let mut group = ProcGroup::default();
        let info = group
            .register_shared_native(
                NativeProcOpts::new(PathBuf::from("/bin/cat"))
                    .with_proc_id("test/subprocess/pipe-cat"),
                ProcKind::ToolSidecar,
            )
            .unwrap();
        let native = info.native().unwrap();

        let first = native.channel().unwrap();
        let mut writer = first.writer.clone();
        writer.write_all(b"hello\n").unwrap();
        writer.flush().unwrap();
        let mut reader = BufReader::new(first.reader);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "hello\n");

        native.stop();
        let second = native.channel().unwrap();
        assert_ne!(first.generation, second.generation);
        native.stop();
    }
}
