//! The run's writes, and how long a stopped run waits for them.

use std::future::Future;
use std::time::Duration;

use tokio::io::{AsyncWriteExt, Stdout};
use tokio::sync::watch;
use tokio::time::sleep;

/// How long a stopped run waits for a write to finish.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Where a run writes: stdout, stderr, and the `-o` file.
///
/// A write waits as long as its reader takes. Once a stop signal has arrived,
/// a write that has not finished within a grace period is given up, even one
/// that is still progressing, and every write after it is skipped.
#[derive(Debug)]
pub struct Output {
    stdout: Stdout,
    stop: watch::Receiver<bool>,
    lost: bool,
}

impl Output {
    /// Create the output of a run. `stop` holds whether a stop signal has
    /// arrived.
    pub fn new(stop: watch::Receiver<bool>) -> Self {
        Self {
            stdout: tokio::io::stdout(),
            stop,
            lost: false,
        }
    }

    /// Write `bytes` to stdout, if stdout still takes them.
    pub async fn write(&mut self, bytes: &[u8]) {
        let stdout = &mut self.stdout;
        let write = async {
            let _ = stdout.write_all(bytes).await;
            let _ = stdout.flush().await;
        };
        limited(&mut self.stop, &mut self.lost, STOP_GRACE, write).await;
    }

    /// Write a line to stderr, if stderr still takes it.
    pub async fn note(&mut self, line: &str) {
        // `eprintln!` would panic once the terminal is gone. While nobody reads
        // stderr it would also block this thread, which waits for the signals.
        self.wait(async {
            let mut stderr = tokio::io::stderr();
            let _ = stderr.write_all(format!("{line}\n").as_bytes()).await;
            let _ = stderr.flush().await;
        })
        .await;
    }

    /// Wait for a write to somewhere else.
    ///
    /// # Returns
    ///
    /// What `write` returns, or `None` if it was given up or skipped.
    pub async fn wait<T>(&mut self, write: impl Future<Output = T>) -> Option<T> {
        limited(&mut self.stop, &mut self.lost, STOP_GRACE, write).await
    }

    /// Whether a stop signal has arrived.
    pub fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// Whether a write was given up.
    pub fn lost(&self) -> bool {
        self.lost
    }
}

/// Wait for `write`, but no longer than `grace` once `stop` is set.
///
/// Sets `lost` and returns `None` when that time runs out. With `lost` already
/// set, returns `None` without starting `write`.
async fn limited<T>(
    stop: &mut watch::Receiver<bool>,
    lost: &mut bool,
    grace: Duration,
    write: impl Future<Output = T>,
) -> Option<T> {
    if *lost {
        return None;
    }
    let expired = async {
        stop.wait_for(|&stopped| stopped).await.ok()?;
        sleep(grace).await;
        Some(())
    };
    tokio::select! {
        // A write that did finish counts, however late this task is polled.
        biased;
        written = write => Some(written),
        Some(()) = expired => {
            *lost = true;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::time::{timeout, Instant};

    use super::*;

    /// Far longer than any wait below needs, so that a busy machine cannot
    /// fail a test.
    const GENEROUS: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_blocked_write_waits_while_no_stop_has_arrived() {
        let (_stop, mut stopped) = watch::channel(false);
        let mut lost = false;

        let write = limited(&mut stopped, &mut lost, Duration::ZERO, pending::<()>());

        assert!(timeout(Duration::from_millis(200), write).await.is_err());
        assert!(!lost);
    }

    #[tokio::test]
    async fn a_write_blocked_since_the_stop_is_given_up_and_the_next_is_skipped() {
        let (stop, mut stopped) = watch::channel(false);
        let mut lost = false;
        let grace = Duration::from_millis(50);

        let blocked = limited(&mut stopped, &mut lost, grace, pending::<()>());
        let (given_up, stopped_at) = tokio::join!(timeout(GENEROUS, blocked), async {
            stop.send(true).unwrap();
            Instant::now()
        });
        assert_eq!(given_up, Ok(None));
        assert!(stopped_at.elapsed() >= grace);
        assert!(lost);

        let mut started = false;
        let next = limited(&mut stopped, &mut lost, GENEROUS, async { started = true });
        assert_eq!(next.await, None);
        assert!(!started);
    }

    #[tokio::test]
    async fn a_write_that_finishes_after_the_stop_is_kept() {
        let (_stop, mut stopped) = watch::channel(true);
        let mut lost = false;

        let write = limited(&mut stopped, &mut lost, GENEROUS, async {
            sleep(Duration::from_millis(10)).await;
            "written"
        });

        assert_eq!(write.await, Some("written"));
        assert!(!lost);
    }
}
