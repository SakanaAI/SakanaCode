//! Map the native tools, including the two bundled Wasm edit dialects.
use sakanacode_core::policy::Policy;
use serde_json::{json, Value};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

fn paths(cwd: &Path, name: &str, input: &Value) -> Vec<PathBuf> {
    if name == "apply_patch" {
        return input["input"]
            .as_str()
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                [
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Delete File: ",
                    "*** Move to: ",
                ]
                .iter()
                .find_map(|prefix| line.strip_prefix(prefix))
            })
            .map(|path| cwd.join(path.trim()))
            .collect();
    }
    ["path", "file_path"]
        .iter()
        .find_map(|key| input[key].as_str())
        .map(|path| cwd.join(path))
        .into_iter()
        .collect()
}

fn kind(tool: &str, input: &Value) -> &'static str {
    match tool {
        "read_file" | "read_image" | "read_skill" => "read",
        "apply_patch"
            if input["input"].as_str().is_some_and(|patch| {
                patch.contains("*** Delete File: ")
                    && !patch.contains("*** Add File: ")
                    && !patch.contains("*** Update File: ")
            }) =>
        {
            "delete"
        }
        "apply_patch" | "write_file" | "edit_file" => "edit",
        "delete_file" => "delete",
        "bash" | "powershell" => "execute",
        "grep" | "glob" | "search" | "web_search" => "search",
        "fetch" | "web_fetch" => "fetch",
        "think" | "update_plan" | "todo_write" => "think",
        _ => "other",
    }
}

pub(super) fn call(cwd: &Path, id: &str, tool: &str, args: &str) -> Value {
    let input: Value = serde_json::from_str(args).unwrap_or_else(|_| json!(args));
    let locations = paths(cwd, tool, &input)
        .iter()
        .map(|path| json!({"path":path}))
        .collect::<Vec<_>>();
    json!({"toolCallId":id,"title":tool,"kind":kind(tool,&input),"rawInput":input,
        "status":"in_progress","locations":locations})
}

pub(super) fn plan(call: &Value) -> Option<Value> {
    let input = &call["rawInput"];
    let list = match call["title"].as_str()? {
        "update_plan" => input["plan"].as_array()?,
        "todo_write" => input["todos"].as_array()?,
        _ => return None,
    };
    let entries: Vec<_> = list
        .iter()
        .filter_map(|step| {
            let text = step["step"].as_str().or_else(|| step["content"].as_str())?;
            let status = match step["status"].as_str()? {
                "completed" => "completed",
                "in_progress" => "in_progress",
                "pending" => "pending",
                _ => return None,
            };
            Some(json!({"content":text,"priority":"medium","status":status}))
        })
        .collect();
    (entries.len() == list.len()).then(|| json!({"sessionUpdate":"plan","entries":entries}))
}

// Only read bounded text via the same confinement checks as read_file.
fn snapshot(policy: &Policy, path: &Path) -> Option<String> {
    if !policy.check_write(path) {
        return None;
    }
    let mut text = String::new();
    policy
        .open_confined_read(path)
        .ok()?
        .take(1_048_577)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= 1_048_576).then_some(text)
}

pub(super) struct Edits(Vec<(PathBuf, Option<String>)>);

impl Edits {
    pub fn before(cwd: &Path, policy: &Policy, tool: &str, args: &str) -> Self {
        if !matches!(tool, "write_file" | "edit_file" | "apply_patch") {
            return Self(Vec::new());
        }
        let input = serde_json::from_str(args).unwrap_or_default();
        Self(
            paths(cwd, tool, &input)
                .into_iter()
                .take(32)
                .map(|path| {
                    let old = snapshot(policy, &path);
                    (path, old)
                })
                .collect(),
        )
    }

    fn changes(self, policy: &Policy) -> Vec<Value> {
        self.0
            .into_iter()
            .filter_map(|(path, old)| {
                let new = snapshot(policy, &path);
                if old == new {
                    return None;
                }
                let new = new.or_else(|| (!path.exists()).then(String::new))?;
                Some(json!({"type":"diff","path":path,"oldText":old,"newText":new}))
            })
            .collect()
    }
}

pub(super) fn result(
    id: &str,
    output: &str,
    code: Option<i32>,
    images: &[String],
    edits: Option<Edits>,
    policy: &Policy,
) -> Value {
    let failed = code.is_some_and(|n| n != 0)
        || output.starts_with("error:")
        || output.starts_with("Error:");
    let mut content = vec![json!({"type":"content","content":{"type":"text","text":output}})];
    for image in images {
        if let Some((mime, data)) = image
            .strip_prefix("data:")
            .and_then(|s| s.split_once(";base64,"))
        {
            content.push(
                json!({"type":"content","content":{"type":"image","mimeType":mime,"data":data}}),
            );
        }
    }
    if let Some(edits) = edits.filter(|_| !failed) {
        content.extend(edits.changes(policy));
    }
    json!({"sessionUpdate":"tool_call_update","toolCallId":id,
        "status":if failed {"failed"} else {"completed"},
        "rawOutput":{"output":output,"exitCode":code},"content":content})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn patch_paths_and_plugin_plans() {
        let root = std::env::current_dir().unwrap();
        let patch = call(
            &root,
            "a",
            "apply_patch",
            &json!({"input":"*** Begin Patch\n*** Delete File: a\n*** End Patch"}).to_string(),
        );
        assert_eq!(patch["kind"], "delete");
        assert_eq!(patch["locations"][0]["path"], json!(root.join("a")));
        let tool = call(
            &root,
            "b",
            "update_plan",
            r#"{"plan":[{"step":"Verify","status":"in_progress"}]}"#,
        );
        assert_eq!(plan(&tool).unwrap()["entries"][0]["content"], "Verify");
    }
}
