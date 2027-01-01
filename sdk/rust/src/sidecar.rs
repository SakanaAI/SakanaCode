//! The checked channel between Sakana Code and a native helper that holds OS
//! permissions of its own.
//!
//! macOS files Screen Recording, Accessibility and similar grants under the
//! helper, so whoever can talk to the helper borrows them. A pipe cannot say
//! who holds its other end; an XPC connection can: the kernel stamps every
//! message with its sender, and each side requires the other to be signed by
//! its own team with the Hardened Runtime; the helper also names the programs
//! that may call it. A program without a team signature cannot check its
//! peer, so it gets no channel. launchd starts the helper, so the helper is
//! its own responsible process and no caller is ever its parent.
//!
//! A host starts a helper of its own under a launchd job name used once, so
//! no two programs share a job. The job goes with the link: the host removes
//! it when done, and a helper nobody is connected to removes its own.
//!
//! A message is one line of text (the host's JSON-RPC framing) under the key
//! `line`. Only macOS has a channel so far. Elsewhere a helper keeps its
//! stdio pipe, which cannot check its caller, so it must hold no rights its
//! host lacks.

mod signature;

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use block2::{Block, RcBlock};

/// `xpc_object_t` and `xpc_connection_t`.
type Xpc = *mut c_void;

/// `XPC_CONNECTION_MACH_SERVICE_LISTENER`.
const LISTENER: u64 = 1;
const LINE: &CStr = c"line";
/// The host's first message, which the listener answers. Only received
/// messages are checked against the requirement, so the answer is what proves
/// the helper's signature before a request leaves.
const HELLO: &CStr = c"hello";
/// How long launchd may take to start the helper and the helper to answer.
const GREETING: Duration = Duration::from_secs(5);
/// A job's environment: its name, and the process that started it.
const JOB: &str = "SAKANA_SIDECAR_JOB";
const OWNER: &str = "SAKANA_SIDECAR_OWNER";

// libxpc, part of libSystem.
extern "C" {
    static _xpc_type_connection: c_void;
    static _xpc_type_dictionary: c_void;
    static _xpc_error_key_description: *const c_char;
    fn xpc_connection_create_mach_service(
        name: *const c_char,
        queue: *mut c_void,
        flags: u64,
    ) -> Xpc;
    fn xpc_connection_set_event_handler(connection: Xpc, handler: &Block<dyn Fn(Xpc)>);
    fn xpc_connection_resume(connection: Xpc);
    fn xpc_connection_cancel(connection: Xpc);
    fn xpc_connection_get_pid(connection: Xpc) -> i32;
    fn xpc_connection_send_message(connection: Xpc, message: Xpc);
    fn xpc_dictionary_create(keys: *const *const c_char, values: *const Xpc, count: usize) -> Xpc;
    fn xpc_dictionary_set_string(dictionary: Xpc, key: *const c_char, value: *const c_char);
    fn xpc_dictionary_get_string(dictionary: Xpc, key: *const c_char) -> *const c_char;
    fn xpc_get_type(object: Xpc) -> *const c_void;
    fn xpc_retain(object: Xpc) -> Xpc;
    fn xpc_release(object: Xpc);
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn getuid() -> u32;
}

/// `xpc_connection_set_peer_code_signing_requirement`, new in macOS 12.
type SetRequirement = unsafe extern "C" fn(Xpc, *const c_char) -> c_int;

fn set_requirement() -> Result<SetRequirement, String> {
    let symbol = newer(c"xpc_connection_set_peer_code_signing_requirement")?;
    // Safety: the symbol is that function, with this signature.
    Ok(unsafe { std::mem::transmute::<*mut c_void, SetRequirement>(symbol) })
}

/// A system function newer than the oldest macOS a Rust program runs on.
/// Found at run time: a direct import would stop every program that links
/// this crate from starting on an older system.
fn newer(name: &CStr) -> Result<*mut c_void, String> {
    /// `RTLD_DEFAULT`.
    const EVERY_IMAGE: *mut c_void = std::ptr::without_provenance_mut(usize::MAX - 1);
    // Safety: a lookup by name in the images already loaded.
    let symbol = unsafe { dlsym(EVERY_IMAGE, name.as_ptr()) };
    if symbol.is_null() {
        return Err("the sidecar channel needs macOS 12 or later".to_owned());
    }
    Ok(symbol)
}

/// Whether this program can use the channel at all, without opening one.
pub fn usable() -> Result<(), String> {
    set_requirement()?;
    signature::peer(&[]).map(drop)
}

/// What the host receives from the helper.
pub enum Event {
    Line(String),
    /// The connection is over, and why: the helper exited, or one side is not
    /// signed by the other's team. Sent once; nothing follows it.
    Closed(String),
}

/// What the job `job` must carry in its environment for [`listen`]: its name,
/// and this process as the host that owns it.
pub fn job_environment(job: &str) -> [(&'static str, String); 2] {
    [
        (JOB, job.to_owned()),
        (OWNER, std::process::id().to_string()),
    ]
}

/// Remove the launchd job `job` from this login session, which ends its
/// process. Either end does this for a job with nobody left to serve.
pub fn remove_job(job: &str) {
    // Safety: getuid has no preconditions.
    let target = format!("gui/{}/{job}", unsafe { getuid() });
    let _ = std::process::Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .output();
}

/// The host's end. Dropping it closes the connection.
pub struct Connection {
    xpc: Xpc,
    /// Why the connection is over, once it is.
    closed: Arc<OnceLock<String>>,
}

// Safety: libxpc connections are thread-safe objects.
unsafe impl Send for Connection {}
unsafe impl Sync for Connection {}

/// Connect to the helper launchd runs as `job`. Returns once a helper signed
/// by this program's team has answered, so no line reaches anyone else
/// holding the name.
pub fn connect(
    job: &str,
    on_event: impl Fn(Event) + Send + Sync + 'static,
) -> Result<Connection, String> {
    let xpc = open(job, 0, &[])?;
    let closed = Arc::new(OnceLock::new());
    let connection = Connection {
        xpc,
        closed: closed.clone(),
    };
    let (greeting, greeted) = mpsc::channel();
    let checked = AtomicBool::new(false);
    let handler = RcBlock::new(move |event: Xpc| match received(event, &checked) {
        Received::Hello => drop(greeting.send(Ok(()))),
        Received::Line(line) => on_event(Event::Line(line)),
        // After an interruption the next send would have launchd start the
        // helper again, with no greeting to check that one: the first error
        // of any kind ends the connection.
        Received::Refused(reason) => {
            if closed.set(reason.clone()).is_ok() {
                // Safety: a connection outlives its last event.
                unsafe { xpc_connection_cancel(xpc) };
                let _ = greeting.send(Err(reason.clone()));
                on_event(Event::Closed(reason));
            }
        }
    });
    // Safety: a live connection; libxpc copies the handler.
    unsafe {
        xpc_connection_set_event_handler(xpc, &handler);
        xpc_connection_resume(xpc);
    }
    send(xpc, HELLO, "")?;
    match greeted.recv_timeout(GREETING) {
        Ok(Ok(())) => Ok(connection),
        Ok(Err(reason)) => Err(reason),
        Err(_) => Err("the helper did not answer".to_owned()),
    }
}

impl Connection {
    /// Fails with the reason once the connection is over.
    pub fn send(&self, line: &str) -> Result<(), String> {
        match self.closed.get() {
            Some(reason) => Err(reason.clone()),
            None => send(self.xpc, LINE, line),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Safety: the one reference this value owns.
        unsafe {
            xpc_connection_cancel(self.xpc);
            xpc_release(self.xpc);
        }
    }
}

/// What the helper receives.
pub enum Incoming {
    Line(Caller, String),
    /// launchd did not hand this process the job's name: it was started by
    /// hand.
    Refused(String),
}

/// The caller a line came from, for the reply.
pub struct Caller(Xpc);

// Safety: libxpc connections are thread-safe objects.
unsafe impl Send for Caller {}

impl Caller {
    pub fn send(&self, line: &str) -> Result<(), String> {
        send(self.0, LINE, line)
    }
}

impl Drop for Caller {
    fn drop(&mut self) {
        // Safety: the reference `listen` retained for this value.
        unsafe { xpc_release(self.0) }
    }
}

/// Serve the job launchd started this process as. Lines arrive from one
/// owner: the process that started the job, which must be signed by this
/// helper's team with one of `callers` as its signing identifier. With no
/// owner soon after the start, or once the owner has left, the job is removed
/// and this process ends.
pub fn listen(callers: &[&str]) -> Result<mpsc::Receiver<Incoming>, String> {
    if callers.is_empty() {
        return Err("a helper must name the programs that may call it".to_owned());
    }
    let by_hand = "a helper is started by its host, not by hand";
    let job = std::env::var(JOB).map_err(|_| by_hand)?;
    let owner = std::env::var(OWNER).ok().and_then(|pid| pid.parse().ok());
    let owner: i32 = owner.ok_or(by_hand)?;
    let listener = open(&job, LISTENER, callers)?;
    let (sender, receiver) = mpsc::channel();
    // Set once, by the owner connecting or by the wait for it running out:
    // whichever comes second finds it set and stands down.
    let claimed = Arc::new(AtomicBool::new(false));
    // The host may have died before it connected, and launchd also starts
    // this process for a caller the requirement turns away: neither ever
    // shows up here to leave.
    let (unowned, waited) = (job.clone(), claimed.clone());
    std::thread::spawn(move || {
        std::thread::sleep(GREETING);
        if !waited.swap(true, Ordering::SeqCst) {
            leave(&unowned);
        }
    });
    let handler = RcBlock::new(move |caller: Xpc| {
        // Safety: libxpc passes a live object for the length of this call.
        if unsafe { xpc_get_type(caller) } != &raw const _xpc_type_connection {
            let _ = sender.send(Incoming::Refused(error_of(caller)));
            return;
        }
        // Another program that may call this helper has one of its own. The
        // kernel names the caller's process, so it cannot pass as the owner.
        // Safety: as above, for both calls.
        if unsafe { xpc_connection_get_pid(caller) } != owner
            || claimed.swap(true, Ordering::SeqCst)
        {
            unsafe { xpc_connection_cancel(caller) };
            return;
        }
        let (sender, job) = (sender.clone(), job.clone());
        let checked = AtomicBool::new(false);
        let handler = RcBlock::new(move |event: Xpc| match received(event, &checked) {
            // Safety: `caller` outlives its own handler.
            Received::Hello => drop(send(caller, HELLO, "")),
            Received::Line(line) => {
                // Safety: as above; the retain is released by `Caller`.
                let _ = sender.send(Incoming::Line(Caller(unsafe { xpc_retain(caller) }), line));
            }
            Received::Refused(_) => leave(&job),
        });
        // Safety: a live connection; libxpc copies the handler.
        unsafe {
            xpc_connection_set_event_handler(caller, &handler);
            xpc_connection_resume(caller);
        }
    });
    // Safety: a live connection; libxpc copies the handler. The listener is
    // never released: it lives as long as the process.
    unsafe {
        xpc_connection_set_event_handler(listener, &handler);
        xpc_connection_resume(listener);
    }
    Ok(receiver)
}

/// Nobody is left to serve: the job goes, and this process with it.
fn leave(job: &str) -> ! {
    remove_job(job);
    std::process::exit(0)
}

/// A suspended connection to (or, with [`LISTENER`], for) `job` that only
/// talks to code signed by this program's team and, when `peers` names any,
/// carrying one of those signing identifiers.
fn open(job: &str, flags: u64, peers: &[&str]) -> Result<Xpc, String> {
    let name = CString::new(job).map_err(|_| format!("bad job name {job:?}"))?;
    restricted(&name, flags, &signature::peer(peers)?)
}

/// A suspended connection that only talks to code meeting `requirement`.
fn restricted(name: &CStr, flags: u64, requirement: &CStr) -> Result<Xpc, String> {
    let set_requirement = set_requirement()?;
    // Safety: `name` outlives the call; a null queue is the default queue.
    let connection =
        unsafe { xpc_connection_create_mach_service(name.as_ptr(), std::ptr::null_mut(), flags) };
    // Safety: a live, not yet resumed connection; libxpc copies the text.
    let status = unsafe { set_requirement(connection, requirement.as_ptr()) };
    if status != 0 {
        // libxpc traps on the release of a connection that was never
        // activated, so this one is activated already cancelled.
        let ignore = RcBlock::new(|_: Xpc| {});
        // Safety: the one reference to a live connection.
        unsafe {
            xpc_connection_set_event_handler(connection, &ignore);
            xpc_connection_cancel(connection);
            xpc_connection_resume(connection);
            xpc_release(connection);
        }
        return Err(format!("cannot require a signed peer ({status})"));
    }
    Ok(connection)
}

/// Send `text` under `key`, the one key a message carries.
fn send(connection: Xpc, key: &CStr, text: &str) -> Result<(), String> {
    let text = CString::new(text).map_err(|_| "message contains a NUL byte".to_owned())?;
    // Safety: every object is live for the calls that use it; the message is
    // retained by libxpc until sent.
    unsafe {
        let message = xpc_dictionary_create(std::ptr::null(), std::ptr::null(), 0);
        xpc_dictionary_set_string(message, key.as_ptr(), text.as_ptr());
        xpc_connection_send_message(connection, message);
        xpc_release(message);
    }
    Ok(())
}

/// What a connection's handler is given.
enum Received {
    Hello,
    Line(String),
    /// An error event, or a message this end does not take.
    Refused(String),
}

/// Read `event`. libxpc has already held a message's sender to the
/// requirement, which cannot ask for the Hardened Runtime: that is read from
/// the greeting, and `checked` then lets this connection's lines through.
fn received(event: Xpc, checked: &AtomicBool) -> Received {
    // Safety: libxpc passes a live object for the length of the handler.
    if unsafe { xpc_get_type(event) } != &raw const _xpc_type_dictionary {
        return Received::Refused(error_of(event));
    }
    if text_of(event, HELLO).is_some() {
        match signature::hardened_sender(event) {
            Ok(()) => checked.store(true, Ordering::SeqCst),
            Err(reason) => return Received::Refused(reason),
        }
        return Received::Hello;
    }
    match text_of(event, LINE) {
        Some(line) if checked.load(Ordering::SeqCst) => Received::Line(line),
        _ => Received::Refused("unexpected message".to_owned()),
    }
}

/// The text the message `event` carries under `key`.
fn text_of(event: Xpc, key: &CStr) -> Option<String> {
    // Safety: a dictionary's string lives as long as the dictionary.
    unsafe {
        let text = xpc_dictionary_get_string(event, key.as_ptr());
        (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
    }
}

fn error_of(event: Xpc) -> String {
    // Safety: as in `text_of`; an error object reads like a dictionary.
    unsafe {
        let text = xpc_dictionary_get_string(event, _xpc_error_key_description);
        if text.is_null() {
            "unknown connection error".to_owned()
        } else {
            CStr::from_ptr(text).to_string_lossy().into_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returning the error releases the connection, which libxpc answers
    /// with a trap unless the connection was activated first.
    #[test]
    fn a_refused_requirement_is_an_error() {
        let refused = restricted(c"ai.sakana.sakanacode.test", 0, c"not a requirement");
        assert!(refused.is_err());
    }
}
