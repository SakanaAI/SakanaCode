//! The sub-agents a session started, read from the logs they write.
//!
//! The core sends a sub-agent's events to its parent agent, not to the
//! frontend. It also records every sub-agent as a session of its own, in the
//! same folder and format as the parent's, so those files say what each one
//! was asked and did. A session holds a lock on its file while it runs.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, TryLockError};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sakanacode_core::protocol::EventMsg;
use sakanacode_core::transcript::{self, session_file_path, sessions_dir, Record};
use serde_json::Value;

/// What the core puts before an agent's id to name its session.
const SESSION_PREFIX: &str = "session_for_";
/// Hex digits the core ends an agent's id with, after the name and a dash.
const ID_DIGITS: usize = 16;

/// How an agent is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    /// It ended on a reply.
    Done,
    /// It ended on anything else: a failure, a timeout, an interrupt.
    Stopped,
}

/// One sub-agent of a session.
#[derive(Clone, Debug)]
pub struct Agent {
    pub id: String,
    /// What the agent that started it called it.
    pub name: String,
    /// The instruction it was started with.
    pub task: String,
    /// How many agents stand between it and the session: zero when the
    /// session itself started it.
    pub depth: usize,
    pub status: Status,
    /// Unix epoch millis of its first and its latest record.
    pub started_ms: u64,
    pub updated_ms: u64,
    /// What it did so far, each with its time.
    pub events: Events,
}

/// A log's events, shared with whoever shows them.
pub type Events = Arc<Vec<(u64, EventMsg)>>;

/// A session's log as last read.
#[derive(Clone, Debug)]
struct Log {
    started_ms: u64,
    events: Events,
    running: bool,
}

/// The start of an agent's log, which tells whose agent it is.
#[derive(Clone, Debug)]
struct Head {
    started_ms: u64,
    /// `None` until the agent logged its instruction.
    task: Option<String>,
}

/// A call that starts an agent.
struct Call {
    name: String,
    task: String,
    began_ms: u64,
    ended_ms: Option<u64>,
    failed: bool,
    /// `spawn_sub_agent` answers at once with the agent's id;
    /// `run_sub_agent` answers with the agent's reply, once it ended.
    is_spawn: bool,
    id: Option<String>,
}

/// The logs under one workspace, each parsed again only once it changed.
#[derive(Clone, Debug)]
pub struct AgentLogs {
    cwd: PathBuf,
    logs: HashMap<String, Log>,
    /// The size each log had when it was last read, readable or not.
    sizes: HashMap<String, u64>,
    heads: HashMap<String, Head>,
}

impl AgentLogs {
    /// A reader for the sessions of `cwd`, with nothing read yet.
    pub fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_owned(),
            logs: HashMap::new(),
            sizes: HashMap::new(),
            heads: HashMap::new(),
        }
    }

    /// The agents of session `session_id`, each followed by the ones it
    /// started, after reading what changed since the last call.
    ///
    /// Reads files, so it can take a while on long logs. Best-effort, like
    /// every transcript read: an agent whose log cannot be read is left out.
    pub fn list(&mut self, session_id: &str) -> Vec<Agent> {
        let on_disk = agent_ids(&self.cwd);
        let mut agents = Vec::new();
        self.collect(session_id, 0, &on_disk, &mut BTreeSet::new(), &mut agents);
        agents
    }

    /// Add the agents `session` started to `agents`. `taken` holds the ids
    /// already matched to a call.
    fn collect(
        &mut self,
        session: &str,
        depth: usize,
        on_disk: &[String],
        taken: &mut BTreeSet<String>,
        agents: &mut Vec<Agent>,
    ) {
        self.refresh(session);
        let calls = self
            .logs
            .get(session)
            .map(|log| calls(&log.events))
            .unwrap_or_default();
        let mut found = Vec::new();
        // Reported ids first, so the search below cannot take one of them.
        for call in &calls {
            let id = call.id.clone().filter(|id| taken.insert(id.clone()));
            found.push(id);
        }
        for (call, id) in calls.iter().zip(&mut found) {
            // A spawn that answered without an id started nothing.
            let refused = call.is_spawn && call.ended_ms.is_some();
            if call.id.is_none() && !refused {
                *id = self.search(call, on_disk, taken);
            }
        }
        for (call, id) in calls.into_iter().zip(found) {
            let Some(id) = id else { continue };
            let session = session_of(&id);
            self.refresh(&session);
            let Some(log) = self.logs.get(&session) else {
                continue;
            };
            agents.push(Agent {
                id,
                name: call.name,
                task: task(&log.events).unwrap_or(&call.task).to_owned(),
                depth,
                status: status(log, call.failed),
                started_ms: log.started_ms,
                updated_ms: log.events.last().map_or(log.started_ms, |(ts, _)| *ts),
                events: Arc::clone(&log.events),
            });
            self.collect(&session, depth + 1, on_disk, taken, agents);
        }
    }

    /// Find the agent of a call that reported no id: the first one of its
    /// name that started while the call ran.
    ///
    /// One on the call's task goes first, as another session may run an agent
    /// of that name. Middleware can rewrite the task, so it need not match.
    fn search(
        &mut self,
        call: &Call,
        on_disk: &[String],
        taken: &mut BTreeSet<String>,
    ) -> Option<String> {
        let ran = call.began_ms..=call.ended_ms.unwrap_or(u64::MAX);
        let mut best = None;
        for id in on_disk {
            if name_of(id) != Some(&call.name) || taken.contains(id) {
                continue;
            }
            let Some(head) = self.head(id).filter(|head| ran.contains(&head.started_ms)) else {
                continue;
            };
            let other_task = head.task.as_ref().is_some_and(|task| *task != call.task);
            let candidate = (other_task, head.started_ms, id);
            if best.is_none_or(|best| candidate < best) {
                best = Some(candidate);
            }
        }
        let (.., id) = best?;
        taken.insert(id.clone());
        Some(id.clone())
    }

    /// The start of agent `id`'s log. An old workspace holds many of them,
    /// so this reads no further than it has to, and only once.
    fn head(&mut self, id: &str) -> Option<Head> {
        if let Some(head) = self.heads.get(id).filter(|head| head.task.is_some()) {
            return Some(head.clone());
        }
        let head = read_head(&session_file_path(&self.cwd, &session_of(id)))?;
        self.heads.insert(id.to_owned(), head.clone());
        Some(head)
    }

    /// Read `session`'s log if it changed since it was last read.
    fn refresh(&mut self, session: &str) {
        let path = session_file_path(&self.cwd, session);
        // Before the size: what an ended session wrote is all in the file.
        let known = self.logs.get(session);
        let running = known.is_none_or(|log| log.running) && is_running(&path);
        if let Some(log) = self.logs.get_mut(session) {
            log.running = running;
        }
        let size = std::fs::metadata(&path).map_or(0, |meta| meta.len());
        if size == 0 || self.sizes.insert(session.to_owned(), size) == Some(size) {
            return;
        }
        // A record caught halfway through its write reads as an error; the
        // file then changes again, and the next call finds the whole one.
        if let Some((started_ms, events)) = read_log(&path) {
            let log = Log {
                started_ms,
                events: Arc::new(events),
                running,
            };
            self.logs.insert(session.to_owned(), log);
        }
    }
}

/// The session agent `id` is recorded as.
fn session_of(id: &str) -> String {
    format!("{SESSION_PREFIX}{id}")
}

/// The name in an agent's id, or `None` when `id` is not one.
fn name_of(id: &str) -> Option<&str> {
    let (name, digits) = id.rsplit_once('-')?;
    let is_id = digits.len() == ID_DIGITS && digits.bytes().all(|b| b.is_ascii_hexdigit());
    is_id.then_some(name)
}

/// The ids of every agent recorded under `cwd`.
fn agent_ids(cwd: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(sessions_dir(cwd)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_prefix(SESSION_PREFIX)?.strip_suffix(".jsonl")?;
            name_of(id).map(|_| id.to_owned())
        })
        .collect()
}

/// Whether the session logging to `path` still runs.
fn is_running(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    // A session creates its file, locks it, then writes. Taking the lock
    // between the first two would leave the session without a log, so an
    // empty file is left alone.
    if file.metadata().map_or(0, |meta| meta.len()) == 0 {
        return true;
    }
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// The start of the log at `path`, up to the instruction.
fn read_head(path: &Path) -> Option<Head> {
    let mut started_ms = None;
    for line in BufReader::new(File::open(path).ok()?).lines() {
        let Ok(record) = serde_json::from_str::<Value>(&line.ok()?) else {
            break;
        };
        started_ms = started_ms.or_else(|| record["ts"].as_u64());
        if record["role"] == "user" {
            return Some(Head {
                started_ms: started_ms?,
                task: Some(record["content"].as_str().unwrap_or_default().to_owned()),
            });
        }
    }
    let started_ms = started_ms?;
    Some(Head {
        started_ms,
        task: None,
    })
}

/// The instruction an agent was started with, once logged.
fn task(events: &[(u64, EventMsg)]) -> Option<&str> {
    events.iter().find_map(|(_, msg)| match msg {
        EventMsg::UserMessage(input) => Some(input.text()),
        _ => None,
    })
}

/// When the log at `path` began, and its events.
fn read_log(path: &Path) -> Option<(u64, Vec<(u64, EventMsg)>)> {
    let records = transcript::read_records(path).ok()?;
    let started_ms = records.first()?.ts();
    let answered: HashSet<String> = records
        .into_iter()
        .filter_map(|record| match record {
            Record::Message { message, .. } => message.tool_call_id,
            _ => None,
        })
        .collect();
    let mut events = transcript::history_events(path).ok()?;
    // The core gives every call without a result a failed one, as a resumed
    // session needs. Here such a call may still be running.
    events.retain(|(_, msg)| match msg {
        EventMsg::ToolCallEnd { call_id, .. } => answered.contains(call_id),
        _ => true,
    });
    Some((started_ms, events))
}

/// How the agent behind `log` is doing; `failed` when the call that ran it
/// did.
fn status(log: &Log, failed: bool) -> Status {
    if log.running {
        return Status::Running;
    }
    // An interrupted agent may have logged half a reply, which reads like a
    // whole one.
    if failed {
        return Status::Stopped;
    }
    let last = log.events.iter().rev().find(|(_, msg)| {
        !matches!(
            msg,
            EventMsg::TokenUsage { .. } | EventMsg::Compacted { .. }
        )
    });
    match last {
        Some((_, EventMsg::AgentMessage { .. })) => Status::Done,
        _ => Status::Stopped,
    }
}

/// The calls in `events` that start an agent, in order.
fn calls(events: &[(u64, EventMsg)]) -> Vec<Call> {
    let mut calls = Vec::new();
    let mut open: HashMap<&str, usize> = HashMap::new();
    for (ts, msg) in events {
        match msg {
            EventMsg::ToolCallBegin {
                call_id,
                tool,
                args,
            } if matches!(tool.as_str(), "spawn_sub_agent" | "run_sub_agent") => {
                let args: Value = serde_json::from_str(args).unwrap_or_default();
                let text = |key: &str| args[key].as_str().unwrap_or_default().to_owned();
                open.insert(call_id, calls.len());
                calls.push(Call {
                    name: text("name"),
                    task: text("instruction"),
                    began_ms: *ts,
                    ended_ms: None,
                    failed: false,
                    is_spawn: tool == "spawn_sub_agent",
                    id: None,
                });
            }
            EventMsg::ToolCallEnd {
                call_id,
                output,
                exit_code,
                ..
            } => {
                if let Some(at) = open.remove(call_id.as_str()) {
                    let call = &mut calls[at];
                    call.ended_ms = Some(*ts);
                    call.failed = exit_code.is_some_and(|code| code != 0);
                    call.id = reported_id(&call.name, output);
                }
            }
            _ => {}
        }
    }
    calls
}

/// The id of the agent `name` in what `spawn_sub_agent` answered.
fn reported_id(name: &str, output: &str) -> Option<String> {
    let rest = output.strip_prefix(&format!("spawned sub-agent {name} ("))?;
    let (id, _) = rest.split_once(')')?;
    (name_of(id) == Some(name)).then(|| id.to_owned())
}

#[cfg(test)]
pub(crate) mod fixture {
    //! Sessions that started agents, written as the core writes them.

    use super::*;
    use std::time::{Duration, Instant};

    /// A `spawn_sub_agent` or `run_sub_agent` call at `ts`.
    pub(crate) fn start(ts: u64, call_id: &str, tool: &str, name: &str, task: &str) -> String {
        let args = serde_json::json!({
            "name": name, "system_prompt": "p", "instruction": task,
        });
        serde_json::json!({
            "type": "message", "ts": ts, "role": "assistant", "content": "",
            "tool_calls": [{
                "id": call_id, "type": "function",
                "function": { "name": tool, "arguments": args.to_string() },
            }],
        })
        .to_string()
    }

    /// The result of call `call_id` at `ts`.
    pub(crate) fn end(ts: u64, call_id: &str, output: &str) -> String {
        serde_json::json!({
            "type": "message", "ts": ts, "role": "tool",
            "content": output, "tool_call_id": call_id,
        })
        .to_string()
    }

    /// What `spawn_sub_agent` answers for agent `id`.
    pub(crate) fn spawned(id: &str) -> String {
        format!(
            "spawned sub-agent {} ({id}); its response will arrive asynchronously",
            name_of(id).unwrap()
        )
    }

    /// Hold agent `id`'s log open, as a running agent does.
    pub(crate) fn hold(cwd: &Path, id: &str) -> sakanacode_core::transcript::Transcript {
        let held = sakanacode_core::transcript::Transcript::open(cwd, &session_of(id));
        assert!(!held.in_use());
        held
    }

    /// End the agent `id` that [`hold`] keeps running.
    pub(crate) fn release(cwd: &Path, id: &str, held: sakanacode_core::transcript::Transcript) {
        drop(held);
        // The lock belongs to the open file description, so a child that a
        // parallel test forked while `held` was open keeps it until it execs.
        let path = session_file_path(cwd, &session_of(id));
        let deadline = Instant::now() + Duration::from_secs(10);
        while is_running(&path) {
            assert!(Instant::now() < deadline, "the lock outlived its holder");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Write agent `id`'s log.
    pub(crate) fn seed_agent(cwd: &Path, id: &str, lines: &[String]) {
        crate::sessions::fixture::write(cwd, &session_of(id), lines);
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{end, hold, release, seed_agent, spawned, start};
    use super::*;
    use crate::sessions::fixture::{message_at, write};

    const REVIEWER: &str = "reviewer-00000000000000aa";
    const TESTER: &str = "tester-00000000000000bb";
    const TESTER_2: &str = "tester-00000000000000cc";

    fn log(ts: u64, task: &str, reply: Option<&str>) -> Vec<String> {
        let mut lines = vec![message_at(ts, "system", "p"), message_at(ts, "user", task)];
        lines.extend(reply.map(|text| message_at(ts + 5, "assistant", text)));
        lines
    }

    fn summary(agents: &[Agent]) -> Vec<(&str, usize, Status)> {
        agents
            .iter()
            .map(|a| (a.id.as_str(), a.depth, a.status))
            .collect()
    }

    /// A spawned agent is found by the id its call reported, and one it
    /// started follows it a level deeper.
    #[test]
    fn lists_spawned_agents_and_the_ones_they_started() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        write(
            cwd,
            "main",
            &[
                message_at(1, "user", "go"),
                start(10, "c1", "spawn_sub_agent", "reviewer", "review it"),
                end(11, "c1", &spawned(REVIEWER)),
            ],
        );
        let mut reviewer = log(12, "review it", None);
        reviewer.push(start(20, "n1", "run_sub_agent", "tester", "test it"));
        reviewer.push(end(40, "n1", "passed"));
        reviewer.push(message_at(41, "assistant", "looks good"));
        seed_agent(cwd, REVIEWER, &reviewer);
        seed_agent(cwd, TESTER, &log(21, "test it", Some("passed")));

        let agents = AgentLogs::new(cwd).list("main");
        assert_eq!(
            summary(&agents),
            [(REVIEWER, 0, Status::Done), (TESTER, 1, Status::Done)]
        );
        assert_eq!(agents[0].task, "review it");
        assert_eq!((agents[0].started_ms, agents[0].updated_ms), (12, 41));
    }

    /// `run_sub_agent` reports no id: its agent is the one of that name and
    /// task that started while the call ran. Two calls never share one, and
    /// another session's agent is not taken for this one's.
    #[test]
    fn matches_an_unreported_agent_by_name_time_and_task() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let other_task = "tester-00000000000000dd";
        let too_early = "tester-00000000000000ee";
        write(
            cwd,
            "main",
            &[
                start(10, "c1", "run_sub_agent", "tester", "test it"),
                start(10, "c2", "run_sub_agent", "tester", "test it"),
                end(50, "c1", "ok"),
                end(50, "c2", "ok"),
            ],
        );
        seed_agent(cwd, too_early, &log(5, "test it", Some("ok")));
        seed_agent(cwd, other_task, &log(11, "something else", Some("ok")));
        seed_agent(cwd, TESTER, &log(12, "test it", Some("ok")));
        seed_agent(cwd, TESTER_2, &log(13, "test it", Some("ok")));

        let agents = AgentLogs::new(cwd).list("main");
        assert_eq!(
            summary(&agents),
            [(TESTER, 0, Status::Done), (TESTER_2, 0, Status::Done)]
        );
    }

    /// Middleware can rewrite what a call passes on. The agent still counts
    /// as the call's, under the task it was really given.
    #[test]
    fn an_agent_on_a_rewritten_task_is_still_found() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        write(
            cwd,
            "main",
            &[
                start(10, "c1", "run_sub_agent", "tester", "test it"),
                end(50, "c1", "ok"),
            ],
        );
        seed_agent(cwd, TESTER, &log(12, "test it, politely", Some("ok")));

        let agents = AgentLogs::new(cwd).list("main");
        assert_eq!(summary(&agents), [(TESTER, 0, Status::Done)]);
        assert_eq!(agents[0].task, "test it, politely");
    }

    /// A run in progress shows up before its call ends, runs for as long as
    /// its log is held, and what it logs meanwhile is read.
    #[test]
    fn follows_a_running_agent_to_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        write(
            cwd,
            "main",
            &[start(10, "c1", "run_sub_agent", "tester", "test it")],
        );
        seed_agent(cwd, TESTER, &log(12, "test it", None));
        let held = hold(cwd, TESTER);

        let mut logs = AgentLogs::new(cwd);
        let agents = logs.list("main");
        assert_eq!(summary(&agents), [(TESTER, 0, Status::Running)]);
        assert_eq!(agents[0].events.len(), 1);

        seed_agent(cwd, TESTER, &log(12, "test it", Some("passed")));
        let agents = logs.list("main");
        assert_eq!(summary(&agents), [(TESTER, 0, Status::Running)]);
        assert_eq!(agents[0].events.len(), 2);

        release(cwd, TESTER, held);
        assert_eq!(summary(&logs.list("main")), [(TESTER, 0, Status::Done)]);
    }

    /// An agent that ended without a reply is stopped, even when the last
    /// record is cut off; what was read before that stays.
    #[test]
    fn an_agent_without_a_reply_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        write(
            cwd,
            "main",
            &[start(10, "c1", "run_sub_agent", "tester", "test it")],
        );
        let mut lines = log(12, "test it", None);
        seed_agent(cwd, TESTER, &lines);
        let held = hold(cwd, TESTER);
        let mut logs = AgentLogs::new(cwd);
        assert_eq!(summary(&logs.list("main")), [(TESTER, 0, Status::Running)]);

        lines.push(r#"{"type":"message","ts":13,"ro"#.to_owned());
        seed_agent(cwd, TESTER, &lines);
        release(cwd, TESTER, held);
        let agents = logs.list("main");
        assert_eq!(summary(&agents), [(TESTER, 0, Status::Stopped)]);
        assert_eq!(agents[0].events.len(), 1);
    }

    /// An interrupted agent can leave half a reply. Its call failed, so it is
    /// not taken for a finished one.
    #[test]
    fn a_failed_run_is_stopped_whatever_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let failed = r#"{"type":"message","ts":50,"role":"tool","content":"error: sub-agent cancelled","tool_call_id":"c1","exit_code":1}"#;
        write(
            cwd,
            "main",
            &[
                start(10, "c1", "run_sub_agent", "tester", "test it"),
                failed.to_owned(),
            ],
        );
        seed_agent(cwd, TESTER, &log(12, "test it", Some("The tests are")));
        let agents = AgentLogs::new(cwd).list("main");
        assert_eq!(summary(&agents), [(TESTER, 0, Status::Stopped)]);
    }

    /// An agent's file exists for a moment before the agent locks it. The
    /// reader must not hold that lock, or the agent would run unlogged.
    #[test]
    fn an_empty_log_is_never_locked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.jsonl");
        std::fs::write(&path, "").unwrap();
        let held = File::open(&path).unwrap();
        held.lock().unwrap();
        assert!(is_running(&path));
        drop(held);
        assert!(is_running(&path), "not judged by its lock");
    }

    /// A call that never started an agent, or names none, lists nothing.
    #[test]
    fn a_refused_call_lists_no_agent() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        write(
            cwd,
            "main",
            &[
                start(10, "c1", "spawn_sub_agent", "tester", "test it"),
                end(11, "c1", "failed to spawn sub-task"),
            ],
        );
        let mut logs = AgentLogs::new(cwd);
        assert!(logs.list("main").is_empty());
        assert!(logs.list("no-such-session").is_empty());
    }
}
