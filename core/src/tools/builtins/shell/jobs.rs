//! Jobs belong to one turn. Only the turn future can look them up. Spawned
//! readers receive the buffers and cancellation token, never the registry.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context};
use tokio::process::Child;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::super::process_output::{read_into, CappedCapture};
use crate::constants::tool::CAPTURE_MAX_BYTES;
use crate::process_tree::ProcessTree;
use crate::tools::tooldefs::ToolOutput;

const MAX_JOBS: usize = 4;
const MAX_WAIT_MS: u64 = 180_000;

tokio::task_local! {
    static JOBS: RefCell<HashMap<String, Arc<Job>>>;
}

pub async fn with_turn_scope<F: Future>(turn: F) -> F::Output {
    JOBS.scope(RefCell::default(), async {
        let result = turn.await;
        stop_turn_jobs().await;
        result
    })
    .await
}

/// Stop this turn's jobs and wait until their commands are gone. A turn calls
/// this before it reports its end.
pub async fn stop_turn_jobs() {
    let Ok(jobs) = JOBS.try_with(RefCell::take) else {
        return;
    };
    for job in jobs.values() {
        job.state.stop.cancel();
    }
    for job in jobs.into_values() {
        let _ = (&mut *job.task.lock().await).await;
    }
}

/// A note for a model that ends its turn with uncollected jobs: they would be
/// stopped with their output unread. Each job is named in one note at most.
pub fn turn_jobs_reminder() -> Option<String> {
    JOBS.try_with(|jobs| {
        let jobs = jobs.borrow();
        let mut ids: Vec<_> = jobs
            .iter()
            .filter(|(_, job)| !job.reminded.swap(true, Ordering::Relaxed))
            .map(|(id, _)| id.as_str())
            .collect();
        ids.sort_unstable();
        (!ids.is_empty()).then(|| {
            format!(
                "Bash jobs {} have not been collected. Call bash_poll for each one to wait \
                 for its result, or with terminate to stop it. Jobs left at the end of this \
                 turn are stopped and their output is lost.",
                ids.join(", ")
            )
        })
    })
    .ok()
    .flatten()
}

struct Job {
    state: Arc<CommandState>,
    task: tokio::sync::Mutex<JoinHandle<Completion>>,
    reminded: AtomicBool,
}

impl Drop for Job {
    fn drop(&mut self) {
        // A forced abort can drop the scope before its async cleanup runs.
        self.task.get_mut().abort();
    }
}

struct CommandState {
    started: Instant,
    stop: CancellationToken,
    stdout: Mutex<CappedCapture>,
    stderr: Mutex<CappedCapture>,
}

impl CommandState {
    fn take_tails(&self, finished: bool) -> String {
        let mut text = self.stdout.lock().unwrap().take_window("stdout", finished);
        text.push_str(&self.stderr.lock().unwrap().take_window("stderr", finished));
        text
    }

    fn finish(&self, (status, elapsed): Completion) -> anyhow::Result<ToolOutput> {
        let code = match status {
            Ok(Some(code)) => code,
            Ok(None) => {
                return Ok(ToolOutput::text(format!(
                    "Process terminated\nelapsed {elapsed:.1}s{}",
                    self.take_tails(true)
                )))
            }
            Err(error) => {
                anyhow::bail!("{error:#}\nelapsed {elapsed:.1}s{}", self.take_tails(true))
            }
        };
        // Keep the replay headers even when bash_poll collects the exit.
        Ok(ToolOutput {
            output: format!(
                "exit code {code}\nelapsed {elapsed:.1}s\n{}{}",
                self.stdout.lock().unwrap().finish("stdout"),
                self.stderr.lock().unwrap().finish("stderr"),
            ),
            exit_code: Some(code),
            ..ToolOutput::text("")
        })
    }
}

// None means an explicit stop. Interrupts and timeouts remain tool errors.
type Completion = (anyhow::Result<Option<i32>>, f64);

async fn run(
    mut child: Child,
    tree: ProcessTree,
    state: Arc<CommandState>,
    cancel: CancellationToken,
    deadline: tokio::time::Instant,
    timeout: Duration,
) -> Completion {
    let wait = async {
        let (out, err) = tokio::join!(
            read_into(child.stdout.take(), &state.stdout, CAPTURE_MAX_BYTES),
            read_into(child.stderr.take(), &state.stderr, CAPTURE_MAX_BYTES),
        );
        out.context("read stdout")?;
        err.context("read stderr")?;
        let status = child.wait().await.context("bash")?;
        anyhow::Ok(Some(status.code().unwrap_or(-1)))
    };
    let result = tokio::select! {
        _ = cancel.cancelled() => Err(anyhow::anyhow!("command cancelled")),
        _ = state.stop.cancelled() => Ok(None),
        result = tokio::time::timeout_at(deadline, wait) => result.unwrap_or_else(|_| {
            Err(anyhow::anyhow!("command timed out after {}s", timeout.as_secs_f64()))
        }),
    };
    if matches!(result, Ok(Some(_))) {
        tree.release();
    } else {
        drop(tree);
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    (result, state.started.elapsed().as_secs_f64())
}

pub(super) async fn start(
    mut command: tokio::process::Command,
    cancel: CancellationToken,
    timeout: Duration,
    started: Instant,
    yield_ms: Option<u64>,
) -> anyhow::Result<ToolOutput> {
    ensure!(!cancel.is_cancelled(), "cancelled");
    let first_wait =
        Duration::from_millis(yield_ms.unwrap_or(MAX_WAIT_MS).clamp(1_000, MAX_WAIT_MS));
    // Ordinary calls can still run synchronously outside a turn or at capacity.
    // Reject an explicit request for an unavailable slot before starting bash.
    let slot = JOBS.try_with(|jobs| jobs.borrow().len() < MAX_JOBS).ok();
    if yield_ms.is_some() && first_wait < timeout {
        ensure!(
            slot.context("yield requires an active turn")?,
            "poll or stop an existing bash job first (limit {MAX_JOBS})"
        );
    }
    let child = command.spawn().context("spawn bash")?;
    let tree = ProcessTree::of(&child);
    let deadline = tokio::time::Instant::now() + timeout;
    let state = Arc::new(CommandState {
        started,
        stop: CancellationToken::new(),
        stdout: Mutex::default(),
        stderr: Mutex::default(),
    });
    let run = run(child, tree, Arc::clone(&state), cancel, deadline, timeout);
    if first_wait >= timeout || slot != Some(true) {
        return state.finish(run.await);
    }

    let id = format!("{:016x}", rand::random::<u64>());
    let job = Arc::new(Job {
        state,
        task: tokio::sync::Mutex::new(tokio::spawn(run)),
        reminded: AtomicBool::new(false),
    });
    JOBS.with(|jobs| jobs.borrow_mut().insert(id.clone(), Arc::clone(&job)));
    wait(&id, &job, first_wait, false).await
}

pub(super) async fn poll(
    id: &str,
    yield_ms: Option<u64>,
    terminate: bool,
) -> anyhow::Result<ToolOutput> {
    let job = JOBS
        .try_with(|jobs| jobs.borrow().get(id).cloned())
        .ok()
        .flatten()
        .context("unknown or expired bash job")?;
    let ms = yield_ms.unwrap_or(120_000).clamp(5_000, MAX_WAIT_MS);
    wait(id, &job, Duration::from_millis(ms), terminate).await
}

async fn wait(
    id: &str,
    job: &Job,
    duration: Duration,
    terminate: bool,
) -> anyhow::Result<ToolOutput> {
    if terminate {
        job.state.stop.cancel();
    }
    let Ok(mut task) = job.task.try_lock() else {
        if terminate {
            return Ok(ToolOutput::text(
                "Termination requested. The active poll will return the result.",
            ));
        }
        anyhow::bail!("bash job already being polled");
    };
    if let Ok(result) = tokio::time::timeout(duration, &mut *task).await {
        JOBS.with(|jobs| jobs.borrow_mut().remove(id));
        return job.state.finish(result?);
    }
    Ok(ToolOutput::text(format!(
        "Process running with job ID {id}\nelapsed {:.1}s\nUse bash_poll before ending this turn.{}",
        job.state.started.elapsed().as_secs_f64(),
        job.state.take_tails(false)
    )))
}
