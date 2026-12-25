//! Signals that ask the process to stop.

use std::future::poll_fn;
use std::task::Poll;

#[cfg(unix)]
use tokio::signal::unix::{signal, Signal as Listener, SignalKind};
#[cfg(windows)]
use tokio::signal::windows::{ctrl_c, CtrlC as Listener};

/// The signals that ask the process to stop, each with its exit code.
#[derive(Debug)]
pub struct StopSignals {
    listeners: Vec<(Listener, i32)>,
}

impl StopSignals {
    /// Listen for SIGINT, SIGTERM and SIGHUP.
    ///
    /// From here on they no longer end the process. One that arrives before
    /// [`recv`](Self::recv) is called is kept for it. A SIGTERM or SIGHUP that
    /// the process was started to ignore stays ignored.
    #[cfg(unix)]
    pub fn listen() -> Self {
        let listeners = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
            .into_iter()
            // `nohup` ignores SIGHUP so that the process outlives its terminal.
            // SIGINT is exempt: a script's background jobs start with it
            // ignored, and `kill -INT` is expected to work on them.
            .filter(|&number| number == libc::SIGINT || !is_ignored(number))
            .filter_map(|number| {
                let listener = signal(SignalKind::from_raw(number)).ok()?;
                Some((listener, 128 + number))
            })
            .collect();
        Self { listeners }
    }

    /// Listen for Ctrl-C.
    ///
    /// From here on it no longer ends the process. One that arrives before
    /// [`recv`](Self::recv) is called is kept for it.
    #[cfg(windows)]
    pub fn listen() -> Self {
        let listeners = ctrl_c()
            .into_iter()
            .map(|listener| (listener, 130))
            .collect();
        Self { listeners }
    }

    /// Wait for the next of the signals.
    ///
    /// # Returns
    ///
    /// Its exit code: 130 for SIGINT and Ctrl-C, 143 for SIGTERM, and 129 for
    /// SIGHUP.
    pub async fn recv(&mut self) -> i32 {
        poll_fn(|cx| {
            self.listeners
                .iter_mut()
                .find_map(|(listener, code)| listener.poll_recv(cx).is_ready().then_some(*code))
                .map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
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
