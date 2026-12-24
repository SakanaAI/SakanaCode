//! Stopping the run on a signal.

use std::future::poll_fn;
use std::task::Poll;

#[cfg(unix)]
use tokio::signal::unix::{signal, Signal as Listener, SignalKind};
#[cfg(windows)]
use tokio::signal::windows::{ctrl_c, CtrlC as Listener};

/// Listen for the signals that stop the run, each with its exit code.
///
/// From here on they no longer end the process. One that arrives before
/// [`first`] is called is kept for it. A SIGTERM or SIGHUP that the process was
/// started to ignore stays ignored.
#[cfg(unix)]
pub fn listen() -> Vec<(Listener, i32)> {
    [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
        .into_iter()
        // `nohup` ignores SIGHUP so that the run outlives its terminal. SIGINT
        // is exempt: a script's background jobs start with it ignored, and
        // `kill -INT` is expected to work on them.
        .filter(|&number| number == libc::SIGINT || !is_ignored(number))
        .filter_map(|number| {
            let listener = signal(SignalKind::from_raw(number)).ok()?;
            Some((listener, 128 + number))
        })
        .collect()
}

/// Listen for Ctrl-C, which stops the run, with its exit code.
///
/// From here on it no longer ends the process. One that arrives before
/// [`first`] is called is kept for it.
#[cfg(windows)]
pub fn listen() -> Vec<(Listener, i32)> {
    ctrl_c()
        .into_iter()
        .map(|listener| (listener, 130))
        .collect()
}

/// Wait for the first of `signals`.
///
/// # Returns
///
/// Its exit code.
pub async fn first(mut signals: Vec<(Listener, i32)>) -> i32 {
    poll_fn(|cx| {
        signals
            .iter_mut()
            .find_map(|(listener, code)| listener.poll_recv(cx).is_ready().then_some(*code))
            .map_or(Poll::Pending, Poll::Ready)
    })
    .await
}

#[cfg(unix)]
fn is_ignored(number: libc::c_int) -> bool {
    // SAFETY: all zeroes is a valid `sigaction`, and a null new action makes
    // the call only read the current one.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(number, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}
