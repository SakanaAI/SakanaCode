//! Host primitives behind the `sakanacode:tool/auth` imports.
//!
//! A wasm tool module owns its provider's auth logic (token formats,
//! refresh), but the sandbox takes three capabilities away from it: opening
//! the user's browser, listening on a loopback port for the OAuth redirect,
//! and coordinating across its own concurrent invocations. This module
//! supplies exactly those. Credential custody itself is
//! [`crate::credentials`] — a module's vault namespace is its manifest id.
//!
//! Everything here is deliberately synchronous: auth imports are called on
//! the tool's `spawn_blocking` worker thread. Blocking host calls are not
//! interrupted by the wasm epoch deadline, so each carries its own timeout.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::constants::tool::auth::{
    AUTHORIZE_TIMEOUT, LOCK_TIMEOUT, MAX_REDIRECT_REQUEST_BYTES, REDIRECT_URI_PLACEHOLDER,
};
use crate::sliceutils::find_subslice;

/// Names currently locked, across every module (names are pre-qualified
/// with the module id, so modules can never contend with each other).
static LOCKS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static LOCKS_CV: Condvar = Condvar::new();

/// Acquire `qualified`, waiting up to [`LOCK_TIMEOUT`] for the holder.
pub fn lock_acquire(qualified: &str) -> Result<(), String> {
    let deadline = Instant::now() + LOCK_TIMEOUT;
    let mut held = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if !held.contains(qualified) {
            held.insert(qualified.to_owned());
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!(
                "auth lock {qualified:?} still held after {}s",
                LOCK_TIMEOUT.as_secs()
            ));
        }
        held = LOCKS_CV
            .wait_timeout(held, deadline - now)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

pub fn lock_release(qualified: &str) {
    let mut held = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    if held.remove(qualified) {
        drop(held);
        LOCKS_CV.notify_all();
    }
}

/// Run one interactive authorization for `module_id`: bind the loopback
/// listener, substitute its redirect URI into the template, open the
/// browser, and wait for the redirect. Returns the exact redirect URI (a
/// token exchange must echo it) and the redirect's raw query string.
///
/// Browser dispatch honors `SAKANA_BROWSER_CMD` (run that program with the
/// URL as its argument — automation and unusual setups) and
/// `SAKANA_NO_BROWSER` (log the URL for manual opening).
pub fn authorize_interactive(module_id: &str, template: &str) -> Result<(String, String), String> {
    if !template.contains(REDIRECT_URI_PLACEHOLDER) {
        return Err(format!(
            "auth-url template must contain {REDIRECT_URI_PLACEHOLDER}"
        ));
    }
    let listener = RedirectListener::bind().map_err(|e| format!("{e:#}"))?;
    let url = template.replace(
        REDIRECT_URI_PLACEHOLDER,
        &crate::login::percent_encode(&listener.redirect_uri),
    );
    if !allowed_auth_url(&url) {
        return Err("authorization URL must be https (or loopback http)".to_owned());
    }
    if let Some(cmd) = std::env::var_os("SAKANA_BROWSER_CMD") {
        let _ = std::process::Command::new(cmd).arg(&url).spawn();
    } else if std::env::var_os("SAKANA_NO_BROWSER").is_some() {
        crate::wasm_runtime::wasm_module_log(
            module_id,
            "info",
            &format!("SAKANA_NO_BROWSER set; open this URL to authorize: {url}"),
        );
    } else {
        crate::login::open_browser(&url);
    }
    let redirect_uri = listener.redirect_uri.clone();
    let query = listener
        .wait_for_redirect(AUTHORIZE_TIMEOUT)
        .map_err(|e| format!("{e:#}"))?;
    Ok((redirect_uri, query))
}

/// A bound loopback listener waiting for one OAuth redirect.
pub struct RedirectListener {
    listener: TcpListener,
    pub redirect_uri: String,
}

impl RedirectListener {
    pub fn bind() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("bind loopback")?;
        let port = listener.local_addr().context("loopback addr")?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}/callback"),
        })
    }

    /// Accept connections until one GETs `/callback`; returns its raw query
    /// string (possibly empty). Non-callback requests (favicon probes) get
    /// a 404 and the wait continues.
    pub fn wait_for_redirect(self, timeout: Duration) -> Result<String> {
        self.listener
            .set_nonblocking(true)
            .context("listener nonblocking")?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some(query) = handle_redirect(stream) {
                        return Ok(query);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e).context("accept loopback connection"),
            }
            if Instant::now() >= deadline {
                anyhow::bail!("authorization timed out after {}s", timeout.as_secs());
            }
        }
    }
}

/// Handle one connection; `Some(query)` when it was the callback redirect.
fn handle_redirect(mut stream: TcpStream) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 2048];
    while find_subslice(&buf, b"\r\n\r\n").is_none() {
        if buf.len() > MAX_REDIRECT_REQUEST_BYTES {
            respond(&mut stream, "400 Bad Request", "bad request");
            return None;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let head = String::from_utf8_lossy(&buf);
    let mut parts = head.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (path, query) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));
    if method != "GET" || path != "/callback" {
        respond(&mut stream, "404 Not Found", "not found");
        return None;
    }
    respond(
        &mut stream,
        "200 OK",
        "<html><body><p>Authorization received. You can close this window and \
         return to sakanacode.</p></body></html>",
    );
    Some(query.to_owned())
}

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    // Best-effort: the redirect is already captured or rejected.
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Https only, except plain http to the loopback host (dev/test servers).
fn allowed_auth_url(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    ["http://127.0.0.1", "http://localhost", "http://[::1]"]
        .iter()
        .any(|prefix| {
            url.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '/', '?']))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_contention_waits_for_release() {
        lock_acquire("m/refresh").unwrap();
        let waiter = std::thread::spawn(|| {
            let start = Instant::now();
            lock_acquire("m/refresh").unwrap();
            lock_release("m/refresh");
            start.elapsed()
        });
        std::thread::sleep(Duration::from_millis(100));
        lock_release("m/refresh");
        let waited = waiter.join().unwrap();
        assert!(waited >= Duration::from_millis(90), "waited {waited:?}");
    }

    #[test]
    fn independent_locks_do_not_contend() {
        lock_acquire("a/x").unwrap();
        lock_acquire("b/x").unwrap(); // returns immediately
        lock_release("a/x");
        lock_release("b/x");
    }

    #[test]
    fn releasing_an_unheld_lock_is_a_noop() {
        lock_release("never/held");
    }

    #[test]
    fn redirect_wait_answers_callback_and_ignores_noise() {
        let listener = RedirectListener::bind().unwrap();
        let uri = listener.redirect_uri.clone();
        let addr = uri.strip_prefix("http://").unwrap();
        let addr = addr.strip_suffix("/callback").unwrap().to_owned();

        let driver = std::thread::spawn(move || {
            let get = |target: &str| {
                let mut s = TcpStream::connect(&addr).unwrap();
                s.write_all(format!("GET {target} HTTP/1.1\r\n\r\n").as_bytes())
                    .unwrap();
                let mut out = String::new();
                let _ = s.read_to_string(&mut out);
                out
            };
            let noise = get("/favicon.ico");
            assert!(noise.contains("404"), "{noise}");
            let ok = get("/callback?code=abc&state=xyz");
            assert!(ok.contains("200 OK"), "{ok}");
        });

        let query = listener.wait_for_redirect(Duration::from_secs(10)).unwrap();
        assert_eq!(query, "code=abc&state=xyz");
        driver.join().unwrap();
    }

    #[test]
    fn redirect_wait_times_out() {
        let listener = RedirectListener::bind().unwrap();
        let err = listener
            .wait_for_redirect(Duration::from_millis(120))
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err:#}");
    }

    #[test]
    fn auth_url_scheme_is_enforced() {
        assert!(allowed_auth_url(
            "https://accounts.google.com/o/oauth2/auth"
        ));
        assert!(allowed_auth_url("http://127.0.0.1:8080/auth"));
        assert!(allowed_auth_url("http://localhost:8080/auth"));
        assert!(!allowed_auth_url("http://evil.example.com/auth"));
        assert!(!allowed_auth_url("http://localhost.evil.example.com/auth"));
        assert!(!allowed_auth_url("ftp://127.0.0.1/auth"));
    }

    #[test]
    fn authorize_rejects_template_without_placeholder() {
        let err = authorize_interactive("m", "https://x.example/auth").unwrap_err();
        assert!(err.contains("{{REDIRECT_URI}}"), "{err}");
    }

    #[test]
    fn authorize_rejects_non_https_auth_pages() {
        // Fails scheme validation before any browser could open.
        let err = authorize_interactive(
            "m",
            "http://evil.example.com/auth?redirect_uri={{REDIRECT_URI}}",
        )
        .unwrap_err();
        assert!(err.contains("https"), "{err}");
    }
}
