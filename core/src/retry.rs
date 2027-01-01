//! Utilities for retrying operations.
use std::future::Future;
use std::time::Duration;

use rand::Rng;
use tokio_util::sync::CancellationToken;

/// Classify an error according to whether it may be retried.
///
/// Implementations indicate whether an error is retryable through
/// [`MaybeRetryable::is_retryable`] and may recommend a delay through
/// [`MaybeRetryable::retry_after`].
pub trait MaybeRetryable {
    /// Return whether the error is retryable.
    fn is_retryable(&self) -> bool;

    /// Return the recommended delay before retrying the operation.
    ///
    /// Return `None` when no recommendation is available. The retry runner will
    /// then use the next delay from its normal schedule.
    fn retry_after(&self) -> Option<Duration>;
}

/// Generate a sequence of delays between retry attempts.
pub trait Schedule: Sync + Send {
    /// The iterator returned by [`Schedule::delays`].
    type Iter: Iterator<Item = Duration> + Send;

    /// Generate the delays, starting with the delay before the first retry.
    fn delays(&self) -> Self::Iter;

    /// Return the maximum number of retry attempts, if bounded.
    fn max_attempts(&self) -> Option<usize> {
        None
    }
}

/// Sakana Code's standard retry schedule.
///
/// Each delay is calculated using the following formula:
///
/// `delay[n] = jitter * min(base_duration * factor.powi(n), max_duration)`
///
/// Here, `jitter` is drawn uniformly from the configured `low..high` range, and
/// `n` is the zero-based retry index. Without configured jitter, `jitter` is
/// effectively `1.0`.
#[derive(Clone, Debug)]
pub struct StdSchedule {
    base_duration: Duration,
    factor: f64,
    max_duration: Duration,
    max_attempts: Option<usize>,
    mul_jitter: Option<(f64, f64)>,
}

impl StdSchedule {
    /// Construct a schedule with the given base duration in milliseconds.
    ///
    /// The factor defaults to `1.0`, and both the maximum duration and the
    /// number of attempts are unbounded.
    pub fn from_millis(millis: u64) -> Self {
        Self {
            base_duration: Duration::from_millis(millis),
            ..Self::default()
        }
    }

    /// Set the exponential growth factor.
    pub const fn with_factor(mut self, factor: f64) -> Self {
        self.factor = factor;
        self
    }

    /// Set the maximum delay between attempts.
    pub const fn with_max_duration(mut self, max_duration: Duration) -> Self {
        self.max_duration = max_duration;
        self
    }

    /// Set the maximum number of retry attempts.
    pub const fn with_max_attempts(mut self, max_attempts: usize) -> Self {
        self.max_attempts = Some(max_attempts);
        self
    }

    /// Set the range of multiplicative jitter.
    pub fn with_mul_jitter(mut self, low: f64, high: f64) -> Self {
        assert!(
            high >= low,
            "retry-delay jitter distribution is invalid. (high={high} must be larger than low={low})");
        self.mul_jitter = Some((low, high));
        self
    }
}

impl Default for StdSchedule {
    fn default() -> Self {
        Self {
            base_duration: Duration::from_millis(1000),
            factor: 1.0,
            max_duration: Duration::MAX,
            max_attempts: None,
            mul_jitter: None,
        }
    }
}

impl Schedule for StdSchedule {
    type Iter = Box<dyn Iterator<Item = Duration> + Send>;

    fn delays(&self) -> Self::Iter {
        let base_duration = self.base_duration;
        let factor = self.factor;
        let max_duration = self.max_duration;
        let max_attempts = self.max_attempts;
        let mul_jitter = self.mul_jitter;

        Box::new((0..max_attempts.unwrap_or(usize::MAX)).map(move |n| {
            let coef = factor.powi(i32::try_from(n).unwrap_or(i32::MAX));
            let jitter_coef: f64 = if let Some((low, high)) = mul_jitter {
                rand::thread_rng().gen_range(low..high)
            } else {
                1.0
            };
            max_duration
                .min(base_duration.mul_f64(coef))
                .mul_f64(jitter_coef)
        }))
    }

    fn max_attempts(&self) -> Option<usize> {
        self.max_attempts
    }
}

/// Special error type representing the execution is stopped due to timeout or
/// cancellation.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TimeoutOrCancelled {
    Timeout,
    Cancelled,
}

impl std::fmt::Display for TimeoutOrCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(f, "timeout"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for TimeoutOrCancelled {}

/// Run a cooperatively cancellable asynchronous operation with retries.
///
/// Repeatedly invokes `body` with a clone of `cancel` when it returns a
/// retryable error. Cancellation is checked before each attempt and during
/// backoff waits; once an attempt is in flight, `body` handles `cancel`
/// itself.
///
/// Before each retry, `on_retry` is called with the error, the one-based retry
/// count, and the selected delay. Returning `false` from `on_retry` stops the
/// retry loop.
///
/// # Returns
///
/// The inner result contains the operation's result. The outer result reports
/// cancellation triggered through `cancel` before an attempt starts or while
/// waiting to retry. This function never returns
/// [`TimeoutOrCancelled::Timeout`].
///
/// If `Result<T, E>` can represent cancellation itself, the outer result can be
/// collapsed with the following idiom:
///
/// `run_with_retry(...).await.unwrap_or_else(|_| canceled_result)`
pub async fn run_with_retry<S, F, Fut, G, T, E>(
    scheduler: &S,
    cancel: &CancellationToken,
    mut on_retry: G,
    mut body: F,
) -> Result<Result<T, E>, TimeoutOrCancelled>
where
    F: FnMut(CancellationToken) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    E: MaybeRetryable,
    G: FnMut(&E, usize, Duration) -> bool,
    S: Schedule,
{
    let mut delays = scheduler.delays();
    let mut count = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(TimeoutOrCancelled::Cancelled);
        }
        // Let the in-flight attempt own `cancel` rather than racing an outer
        // `select!`: operations with partial progress (such as streaming LLM
        // replies) need to settle and return what they already received.
        match body(cancel.clone()).await {
            Ok(ret) => return Ok(Ok(ret)),
            Err(err) if err.is_retryable() => {
                if cancel.is_cancelled() {
                    return Err(TimeoutOrCancelled::Cancelled);
                }
                let Some(delay) = delays.next() else {
                    return Ok(Err(err));
                };
                let delay = err.retry_after().unwrap_or(delay);

                count += 1;
                if !on_retry(&err, count, delay) {
                    return Ok(Err(err));
                }

                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        return Err(TimeoutOrCancelled::Cancelled);
                    }
                    () = tokio::time::sleep(delay) => {}
                }
            }
            Err(err) => return Ok(Err(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TestErr(bool);

    impl MaybeRetryable for TestErr {
        fn is_retryable(&self) -> bool {
            self.0
        }

        fn retry_after(&self) -> Option<Duration> {
            None
        }
    }

    #[tokio::test]
    async fn cancellation_lets_in_flight_body_settle_its_partial_result() {
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let schedule = StdSchedule::from_millis(1).with_max_attempts(3);

        let result = run_with_retry(
            &schedule,
            &cancel,
            |_, _, _| true,
            |token| {
                let trigger = cancel_trigger.clone();
                async move {
                    trigger.cancel();
                    token.cancelled().await;
                    // Yield once to prove an outer select does not drop the
                    // body while it finishes settling its partial result.
                    tokio::task::yield_now().await;
                    Ok::<_, TestErr>("partial")
                }
            },
        )
        .await;

        assert_eq!(result, Ok(Ok("partial")));
    }

    #[tokio::test]
    async fn cancellation_before_first_attempt_skips_body() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let attempts = Arc::new(AtomicUsize::new(0));
        let schedule = StdSchedule::from_millis(1).with_max_attempts(3);

        let result = run_with_retry(
            &schedule,
            &cancel,
            |_, _, _| true,
            |_| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, TestErr>("should not run")
                }
            },
        )
        .await;

        assert_eq!(result, Err(TimeoutOrCancelled::Cancelled));
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancellation_racing_a_retryable_error_skips_on_retry() {
        let cancel = CancellationToken::new();
        let retries = Arc::new(AtomicUsize::new(0));
        let schedule = StdSchedule::from_millis(1).with_max_attempts(3);

        let result = run_with_retry(
            &schedule,
            &cancel,
            |_, _, _| {
                retries.fetch_add(1, Ordering::SeqCst);
                true
            },
            |token| async move {
                token.cancel();
                Err::<(), _>(TestErr(true))
            },
        )
        .await;

        assert_eq!(result, Err(TimeoutOrCancelled::Cancelled));
        assert_eq!(retries.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancellation_in_on_retry_stops_even_with_zero_delay() {
        let cancel = CancellationToken::new();
        let attempts = Arc::new(AtomicUsize::new(0));
        let schedule = StdSchedule::from_millis(0).with_max_attempts(5);

        let result = run_with_retry(
            &schedule,
            &cancel,
            |_, _, _| {
                cancel.cancel();
                true
            },
            |_| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>(TestErr(true))
                }
            },
        )
        .await;

        assert_eq!(result, Err(TimeoutOrCancelled::Cancelled));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
