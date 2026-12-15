//! Keep the stdin loop free to receive cancellation while any number of tools wait.
use sakanacode_core::agent::ToolApproval;
use serde_json::{json, Value};
use std::{collections::HashMap, path::Path};
use tokio::sync::oneshot;

use super::{send, tools};

#[derive(Hash, Eq, PartialEq)]
struct Scope {
    session: String,
    tool: String,
    arguments: String,
}

#[derive(Default)]
pub(super) struct Permissions {
    next: u64,
    pending: HashMap<String, (Scope, oneshot::Sender<bool>)>,
    remembered: HashMap<Scope, bool>,
}

impl Permissions {
    pub fn ask(&mut self, session: &str, cwd: &Path, request: ToolApproval) {
        let ToolApproval {
            tool,
            arguments,
            call_id,
            reply,
        } = request;
        let scope = Scope {
            session: session.to_owned(),
            tool,
            arguments,
        };
        if let Some(allow) = self.remembered.get(&scope) {
            let _ = reply.send(*allow);
            return;
        }
        self.next += 1;
        let id = format!("approval-{}", self.next);
        let call = tools::call(cwd, &call_id, &scope.tool, &scope.arguments);
        self.pending.insert(id.clone(), (scope, reply));
        send(
            json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{
            "sessionId":session,"toolCall":call,"options":[
                {"optionId":"allow_once","kind":"allow_once","name":"Allow once"},
                {"optionId":"allow_always","kind":"allow_always","name":"Allow identical calls this session"},
                {"optionId":"reject_once","kind":"reject_once","name":"Reject once"},
                {"optionId":"reject_always","kind":"reject_always","name":"Reject identical calls this session"}
            ]}}),
        );
    }

    pub fn answer(&mut self, frame: &Value) {
        let Some(id) = frame["id"].as_str() else {
            return;
        };
        let Some((scope, reply)) = self.pending.remove(id) else {
            return;
        };
        let outcome = &frame["result"]["outcome"];
        let option = if outcome["outcome"] == "selected" && frame.get("error").is_none() {
            outcome["optionId"].as_str()
        } else {
            None
        };
        let allow = matches!(option, Some("allow_once" | "allow_always"));
        if reply.send(allow).is_ok() && matches!(option, Some("allow_always" | "reject_always")) {
            self.remembered.insert(scope, allow);
        }
    }

    pub fn clear(&mut self, session: &str, close: bool) {
        self.pending
            .retain(|_, (scope, _)| scope.session != session);
        if close {
            self.remembered.retain(|scope, _| scope.session != session);
        }
    }
}
