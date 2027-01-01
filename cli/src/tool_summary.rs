//! A tool call's input in one line, in the words every frontend shows.

use serde_json::Map;
use serde_json::Value;

use crate::textutils::one_line_clip;

/// The input of a tool call that names an agent or a skill: the agent's name
/// and the first line of its task, the agents a wait is for, or the skill's
/// id.
fn named_summary(tool: &str, args: &str) -> Option<String> {
    let args: Value = serde_json::from_str(args).ok()?;
    match tool {
        "spawn_sub_agent" | "run_sub_agent" => {
            let name = args.get("name")?.as_str()?;
            let task = args
                .get("instruction")
                .and_then(Value::as_str)
                .and_then(|text| text.lines().find(|line| !line.trim().is_empty()))
                .unwrap_or_default();
            Some(format!("{name}  {task}"))
        }
        "wait_sub_tasks" => {
            let ids: Vec<&str> = args
                .get("subtask_ids")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect();
            Some(ids.join(", "))
        }
        // The skills module takes either spelling from the model.
        "read_skill" => {
            let id = args.get("id").or_else(|| args.get("skill_id"))?;
            Some(id.as_str()?.to_owned())
        }
        _ => None,
    }
}

/// A tool's input as one line: the agent or skill the call names, else the
/// first common field a JSON call carries (see [`lead_field`]), else the raw
/// arguments.
pub(crate) fn summarize_args(tool: &str, args: &str) -> String {
    let lead = named_summary(tool, args).or_else(|| {
        let fields = serde_json::from_str::<Value>(args).ok()?;
        lead_field(fields.as_object()?).map(|(_, value)| value.to_owned())
    });
    one_line_clip(lead.as_deref().unwrap_or(args), 80)
}

/// The field that says what a call is about (command/path/pattern/…),
/// the first of them a call carries as a string.
pub(crate) fn lead_field(fields: &Map<String, Value>) -> Option<(&'static str, &str)> {
    [
        "command",
        "cmd",
        "path",
        "file_path",
        "pattern",
        "query",
        "url",
        "name",
    ]
    .into_iter()
    .find_map(|key| Some((key, fields.get(key)?.as_str()?)))
}

#[cfg(test)]
mod tests {
    use super::summarize_args;

    #[test]
    fn summarize_args_probes_json_fields() {
        assert_eq!(summarize_args("bash", r#"{"command":"ls -la"}"#), "ls -la");
        assert_eq!(
            summarize_args("bash", r#"{"file_path":"/a/b.rs"}"#),
            "/a/b.rs"
        );
        assert_eq!(summarize_args("bash", r#"{"pattern":"foo.*"}"#), "foo.*");
        assert_eq!(
            summarize_args("bash", "just plain   text"),
            "just plain text"
        );
        // A line break in the value is flattened for the row.
        assert_eq!(summarize_args("bash", r#"{"command":"a\nb"}"#), "a b");
        // Only the lead field: the other arguments stay out of the row.
        let read = r#"{"path":"src/a.rs","offset":120,"limit":40}"#;
        assert_eq!(summarize_args("read_file", read), "src/a.rs");
    }

    /// A sub-agent call reads as the agent it is about, not as raw JSON.
    #[test]
    fn sub_agent_calls_name_their_agents() {
        let spawn = r#"{"name":"auth","system_prompt":"You trace code.","instruction":"\nTrace the refresh.\nReport the file."}"#;
        for tool in ["spawn_sub_agent", "run_sub_agent"] {
            assert_eq!(summarize_args(tool, spawn), "auth Trace the refresh.");
        }
        assert_eq!(
            summarize_args(
                "wait_sub_tasks",
                r#"{"subtask_ids":["auth-01","relay-02"],"timeout_ms":10000}"#
            ),
            "auth-01, relay-02"
        );
        // Arguments that do not parse fall back to the plain summary.
        assert_eq!(summarize_args("spawn_sub_agent", "not json"), "not json");
    }

    /// A skill read reads as the skill it asks for, under either name the
    /// id goes by.
    #[test]
    fn a_skill_read_names_its_skill() {
        for args in [r#"{"id":"deploy"}"#, r#"{"skill_id":"deploy"}"#] {
            assert_eq!(summarize_args("read_skill", args), "deploy");
        }
    }
}
