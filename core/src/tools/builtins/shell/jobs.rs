//! Commands that outlive one wait. `bash` hands the model a job ID and
//! `bash_poll` collects the rest.
//!
//! Jobs belong to one turn. Only the turn future can look them up, and its end
//! stops them. [`run`] owns the process, its deadline, and its cleanup.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::run;
use crate::constants::tool::{BASH_MAX_JOBS, BASH_WAIT, CAPTURE_MAX_BYTES};
use crate::policy::Policy;
use crate::tools::tooldefs::ToolOutput;

tokio::task_local! {
    static JOBS: RefCell<HashMap<String, Arc<Job>>>;
}

/// Run `turn` with its own bash jobs, stopped when it returns.
pub async fn with_turn_scope<F: Future>(turn: F) -> F::Output {
    JOBS.scope(RefCell::default(), async {
        let result = turn.await;
        stop_turn_jobs().await;
        result
    })
    .await
}

/// Stop this turn's jobs and wait until their commands are killed. A turn
/// calls this before it reports its end.
pub async fn stop_turn_jobs() {
    let Ok(jobs) = JOBS.try_with(RefCell::take) else {
        return;
    };
    for job in jobs.values() {
        job.stop.cancel();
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
    started: Instant,
    output: Arc<Mutex<Unread>>,
    stop: CancellationToken,
    /// `bash_poll` asked for the stop, so it is not an error.
    terminated: AtomicBool,
    task: tokio::sync::Mutex<JoinHandle<anyhow::Result<ToolOutput>>>,
    reminded: AtomicBool,
}

impl Drop for Job {
    fn drop(&mut self) {
        // A forced abort can drop the scope before its async cleanup runs.
        self.task.get_mut().abort();
    }
}

/// What a command printed since the model last saw its output.
#[derive(Default)]
struct Unread {
    text: String,
    /// Where bytes were left out of `text`, and how many.
    gap: Option<(usize, usize)>,
    /// An earlier part was already delivered.
    yielded: bool,
}

impl Unread {
    /// Append, dropping the middle once the text outgrows the capture limit.
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
        if self.text.len() > CAPTURE_MAX_BYTES {
            let keep = CAPTURE_MAX_BYTES / 4;
            let (start, dropped) = self
                .gap
                .unwrap_or_else(|| (self.text.floor_char_boundary(keep), 0));
            let end = self.text.ceil_char_boundary(self.text.len() - keep);
            self.text.drain(start..end);
            self.gap = Some((start, dropped + end - start));
        }
    }

    fn take(&mut self) -> String {
        self.yielded = true;
        let mut text = std::mem::take(&mut self.text);
        if let Some((at, dropped)) = self.gap.take() {
            text.insert_str(at, &format!("\n[{dropped} bytes omitted]\n"));
        }
        text
    }
}

/// The tool result for a command that ended.
fn finish(
    result: anyhow::Result<ToolOutput>,
    output: &Mutex<Unread>,
    terminated: bool,
) -> anyhow::Result<ToolOutput> {
    let (yielded, unread) = {
        let mut output = output.lock().unwrap();
        (output.yielded, output.take())
    };
    match result {
        Ok(mut done) => {
            if yielded {
                // Keep the exit code and elapsed lines, then only what is new.
                let header = done.output.match_indices('\n').nth(1);
                let body = header.map_or(done.output.len(), |(at, _)| at + 1);
                done.output.truncate(body);
                done.output.push_str(&unread);
            }
            Ok(done)
        }
        Err(_) if terminated => Ok(ToolOutput::text(format!("Process terminated\n{unread}"))),
        Err(error) => anyhow::bail!("{error:#}\n{unread}"),
    }
}

/// Run `command`, returning its result or, if it outlasts the wait, a job ID.
pub(super) async fn start(
    policy: Policy,
    workdir: PathBuf,
    command: String,
    timeout: Duration,
    cancel: CancellationToken,
) -> anyhow::Result<ToolOutput> {
    let started = Instant::now();
    let output = Arc::new(Mutex::new(Unread::default()));
    let stop = cancel.child_token();
    let command = {
        let (output, stop) = (Arc::clone(&output), stop.clone());
        async move {
            let sink = |text: &str| output.lock().unwrap().push(text);
            run(&policy, &workdir, &command, timeout, &stop, &sink).await
        }
    };
    // Outside a turn or at capacity, wait for the command to end.
    if !matches!(
        JOBS.try_with(|jobs| jobs.borrow().len() < BASH_MAX_JOBS),
        Ok(true)
    ) {
        return finish(command.await, &output, false);
    }

    let id = format!("{:016x}", rand::random::<u64>());
    let job = Arc::new(Job {
        started,
        output,
        stop,
        terminated: AtomicBool::new(false),
        task: tokio::sync::Mutex::new(tokio::spawn(command)),
        reminded: AtomicBool::new(false),
    });
    JOBS.with(|jobs| jobs.borrow_mut().insert(id.clone(), Arc::clone(&job)));
    wait(&id, &job).await
}

/// Wait for a job again, stopping it first if `terminate`.
pub(super) async fn poll(id: &str, terminate: bool) -> anyhow::Result<ToolOutput> {
    let job = JOBS
        .try_with(|jobs| jobs.borrow().get(id).cloned())
        .ok()
        .flatten()
        .context("unknown or expired bash job")?;
    if terminate {
        job.terminated.store(true, Ordering::Relaxed);
        job.stop.cancel();
    }
    wait(id, &job).await
}

/// Wait for `job` to end. While it runs, return only its new output.
async fn wait(id: &str, job: &Job) -> anyhow::Result<ToolOutput> {
    let Ok(mut task) = job.task.try_lock() else {
        if job.terminated.load(Ordering::Relaxed) {
            return Ok(ToolOutput::text(
                "Termination requested. The active poll will return the result.",
            ));
        }
        anyhow::bail!("bash job already being polled");
    };
    if let Ok(result) = tokio::time::timeout(BASH_WAIT, &mut *task).await {
        JOBS.with(|jobs| jobs.borrow_mut().remove(id));
        return finish(result?, &job.output, job.terminated.load(Ordering::Relaxed));
    }
    Ok(ToolOutput::text(format!(
        "Process running with job ID {id}\nelapsed {:.1}s\nUse bash_poll before ending this turn.\n{}",
        job.started.elapsed().as_secs_f64(),
        job.output.lock().unwrap().take()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_output_keeps_both_ends_past_the_capture_limit() {
        let mut unread = Unread::default();
        unread.push("FIRST");
        // Three-byte characters, so the cuts fall inside one.
        for _ in 0..5 {
            unread.push(&"日".repeat(CAPTURE_MAX_BYTES / 4));
        }
        unread.push("LAST");
        let total = 9 + 5 * (CAPTURE_MAX_BYTES / 4) * 3;
        let text = unread.take();
        assert!(text.starts_with("FIRST日") && text.ends_with("日LAST"));
        assert!(text.len() <= CAPTURE_MAX_BYTES + 64);
        let (head, rest) = text.split_once("\n[").unwrap();
        let (dropped, tail) = rest.split_once(" bytes omitted]\n").unwrap();
        let dropped: usize = dropped.parse().unwrap();
        assert_eq!(head.len() + dropped + tail.len(), total);
        assert_eq!(unread.take(), "");
    }
}
