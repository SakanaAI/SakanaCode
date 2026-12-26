//! Per-session process manager.
//!
//! Process manager is per-session but each process can be shared between sessions.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::process_tree::ProcessTree;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    DuplicatedProcId { proc_id: String },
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

/// Processes owned by one agent tree.
#[derive(Clone, Debug, Default)]
pub struct ProcGroup {
    /// Map from string process id to process.
    ///
    /// Process ID is a string formatted as "<module-id>/<process-name>"
    processes: BTreeMap<String, ProcInfo>,
}

impl ProcGroup {
    /// Register a process owned only by this group.
    #[allow(dead_code, reason = "entry point for future private native processes")]
    pub fn start_native(
        &mut self,
        opts: NativeProcOpts,
        kind: ProcKind,
    ) -> Result<ProcInfo, Error> {
        let proc_id = opts.proc_id().to_owned();
        let proc = Proc::Native(Arc::new(opts.build()));
        self.insert_proc(proc_id, kind, proc, Channel::Pipe)
    }

    /// Register a process shared by every session with the same process id.
    pub fn start_shared_native(
        &mut self,
        opts: NativeProcOpts,
        kind: ProcKind,
    ) -> Result<ProcInfo, Error> {
        let proc_id = opts.proc_id().to_owned();
        if self.processes.contains_key(&proc_id) {
            return Err(Error::DuplicatedProcId { proc_id });
        }
        let native = shared_native(&proc_id, opts);
        self.insert_proc(
            proc_id,
            kind,
            Proc::Shared(Arc::new(Proc::Native(native))),
            Channel::Pipe,
        )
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
        channel: Channel,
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
    channel: Channel,
}

impl ProcInfo {
    /// Get the native process behind this entry.
    pub fn native(&self) -> Option<Arc<NativeProc>> {
        self.proc.native()
    }

    /// Get the process kind.
    pub fn kind(&self) -> &ProcKind {
        &self.kind
    }

    /// Get the channel kind.
    pub fn channel(&self) -> &Channel {
        &self.channel
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcKind {
    ToolSidecar,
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
    /// Unwrap native proc inside if there is.
    fn native(&self) -> Option<Arc<NativeProc>> {
        match self {
            Self::Shared(proc) => proc.native(),
            Self::Native(proc) => Some(Arc::clone(proc)),
            Self::Tombstone => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Channel {
    Pipe,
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
enum ChannelIo {
    Pipe {
        stdin: Arc<Mutex<ChildStdin>>,
        stdout: Arc<Mutex<ChildStdout>>,
    },
    #[allow(dead_code, reason = "TCP channel is not implemented yet")]
    Tcp { stream: Arc<Mutex<TcpStream>> },
}

impl ChannelIo {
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
pub struct NativeProcChannel {
    pub generation: u64,
    pub reader: ChannelReader,
    pub writer: ChannelWriter,
}

/// Running native process and its channel.
struct NativeProcState {
    generation: u64,
    child: Child,
    tree: ProcessTree,
    channel: ChannelIo,
}

impl NativeProcState {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn close(self) {
        let Self {
            mut child,
            tree,
            channel,
            ..
        } = self;
        drop(channel);
        drop(tree);
        let _ = child.kill();
        let _ = child.wait();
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
        *state = Some(spawn_native(&self.opts)?);
        Ok(())
    }

    /// Start the process if needed and return its channel handles.
    pub fn channel(&self) -> Result<NativeProcChannel, String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.ensure_started_locked(&mut state)?;
        let channel = {
            let state = state
                .as_ref()
                .ok_or_else(|| "subprocess is not running".to_owned())?;
            NativeProcChannel {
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
        if let Some(state) = state {
            state.close();
        }
    }
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn spawn_native(opts: &NativeProcOpts) -> Result<NativeProcState, String> {
    let mut cmd = Command::new(&opts.executable);
    cmd.args(&opts.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    // Its own process group, so the tree reaches what the process starts.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start subprocess {}: {e}", opts.executable.display()))?;
    let tree = ProcessTree::of_std(&child);
    let stdin = child.stdin.take().ok_or("subprocess stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("subprocess stdout unavailable")?;

    Ok(NativeProcState {
        generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        child,
        tree,
        channel: ChannelIo::Pipe {
            stdin: Arc::new(Mutex::new(stdin)),
            stdout: Arc::new(Mutex::new(stdout)),
        },
    })
}

#[derive(Clone, Debug, Default)]
pub struct NativeProcOpts {
    proc_id: String,
    executable: PathBuf,
    args: Vec<String>,
}

impl NativeProcOpts {
    pub fn new(executable: PathBuf) -> Self {
        Self {
            executable,
            ..Self::default()
        }
    }

    pub fn with_proc_id(mut self, proc_id: &str) -> Self {
        self.proc_id = proc_id.to_owned();
        self
    }

    pub fn arg(mut self, arg: &str) -> Self {
        self.args.push(arg.to_owned());
        self
    }

    pub fn proc_id(&self) -> &str {
        &self.proc_id
    }

    fn build(self) -> NativeProc {
        NativeProc {
            opts: self,
            state: Mutex::new(None),
        }
    }
}

/// Native processes whose identity outlives one agent tree.
static SHARED_PROCS: Mutex<BTreeMap<String, Arc<NativeProc>>> = Mutex::new(BTreeMap::new());

fn shared_native(proc_id: &str, opts: NativeProcOpts) -> Arc<NativeProc> {
    let mut shared = SHARED_PROCS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(native) = shared.get(proc_id) {
        return Arc::clone(native);
    }
    let native = Arc::new(opts.build());
    shared.insert(proc_id.to_owned(), Arc::clone(&native));
    native
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .start_shared_native(opts(), ProcKind::ToolSidecar)
            .unwrap()
            .native()
            .unwrap();
        let b = second
            .start_shared_native(opts(), ProcKind::ToolSidecar)
            .unwrap()
            .native()
            .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        a.stop();
    }

    #[test]
    #[cfg(unix)]
    fn pipe_channel_round_trips_and_restarts_with_new_generation() {
        let mut group = ProcGroup::default();
        let info = group
            .start_shared_native(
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
