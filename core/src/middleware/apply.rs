//! Validate and apply one handler's actions to the current model/tool
//! environment, stamping every outcome into the point audit.
//!
//! Everything here is synchronous and free of host state: the reducers in
//! [`super::runtime`] invoke modules and thread the mutable environment
//! through these appliers, one handler at a time.

use super::actions::{MiddlewareAction, ToolDecision};
use super::audit::{audit_json, MiddlewarePointAudit};
use super::types::ToolResultEdit;
use super::{
    POINT_MODEL_AFTER_RESPONSE, POINT_MODEL_BEFORE_CALL, POINT_TOOL_AFTER_EXECUTE,
    POINT_TOOL_BEFORE_EXECUTE, POINT_TURN_END,
};
use crate::client::message::Message;
use crate::client::protocol::{ToolCall, ToolSpec};
use crate::constants::middleware::{AUDIT_RESULT_MAX_BYTES, MAX_REWRITE_BYTES};
use crate::constants::tool::FAILURE_EXIT_CODE;
use crate::tools::media::ToolOutputImage;

/// Apply one handler's `model.before_call` actions to the outgoing messages
/// and tool declarations, stamping each application into the audit.
///
/// A `model.short_circuit` is taken only while `short_circuit` is still
/// empty. Handlers run in descending priority, so the highest-priority
/// proposal wins and every later one is stamped rejected.
pub(super) fn apply_model_before_actions(
    module_id: &str,
    actions: Vec<MiddlewareAction>,
    messages: &mut Vec<Message>,
    tools: &mut Vec<ToolSpec>,
    short_circuit: &mut Option<Message>,
    audit: &mut MiddlewarePointAudit,
) {
    for action in actions {
        let kind = action.action_type();
        match action {
            MiddlewareAction::ModelSystemAppend(action) => {
                let content = action.content;
                audit.record_applied(module_id, kind, None, Some(&content));
                messages.push(Message::system(content));
            }
            MiddlewareAction::ModelUserInject(action)
                if action.content.len() <= MAX_REWRITE_BYTES =>
            {
                let content = action.content;
                inject_user_prompt(messages, content);
            }
            MiddlewareAction::ModelSystemReplace(action)
                if action.content.len() <= MAX_REWRITE_BYTES =>
            {
                let content = action.content;
                replace_base_system_prompt(messages, &content);
                audit.record_applied(module_id, kind, None, Some(&content));
            }
            MiddlewareAction::ModelRequestRewrite(action)
                if serialized_size(&action.messages) <= MAX_REWRITE_BYTES =>
            {
                let rewrite = action.messages;
                audit.record_applied(
                    module_id,
                    kind,
                    None,
                    audit_json(&rewrite, "request-rewrite messages").as_deref(),
                );
                *messages = rewrite.into_iter().map(Into::into).collect();
            }
            MiddlewareAction::ModelToolInject(action)
                if serialized_size(&action) <= MAX_REWRITE_BYTES =>
            {
                // Measured before the fields move into the spec.
                let bytes = serialized_size(&action);
                if let Some(spec) =
                    ToolSpec::function(action.name, action.description, action.parameters)
                {
                    if tools.iter().any(|tool| tool.name() == spec.name()) {
                        log::warn!(
                            "middleware {module_id}: model.tool.inject rejected: tool {:?} is already defined",
                            spec.name()
                        );
                        audit.record_rejected(module_id, kind, bytes);
                    } else {
                        let after = audit_json(&spec, "injected tool spec");
                        tools.push(spec);
                        audit.record_applied(module_id, kind, None, after.as_deref());
                    }
                } else {
                    log::warn!(
                        "middleware {module_id}: model.tool.inject rejected: invalid tool specification"
                    );
                    audit.record_rejected(module_id, kind, bytes);
                }
            }
            MiddlewareAction::ModelSystemReplace(action) => {
                reject_over_budget(audit, module_id, kind, action.content.len());
            }
            MiddlewareAction::ModelRequestRewrite(action) => {
                reject_over_budget(audit, module_id, kind, serialized_size(&action.messages));
            }
            MiddlewareAction::ModelToolInject(action) => {
                reject_over_budget(audit, module_id, kind, serialized_size(&action));
            }
            MiddlewareAction::ModelShortCircuit(action) => {
                let bytes = serialized_size(&action.message);
                if short_circuit.is_some() {
                    // A higher-priority handler already answered this call.
                    audit.record_rejected(module_id, kind, bytes);
                } else if action.message.role != "assistant" {
                    log::warn!(
                        "middleware {module_id}: model.short_circuit rejected: role {:?} is not \"assistant\"",
                        action.message.role
                    );
                    audit.record_rejected(module_id, kind, bytes);
                } else if bytes > MAX_REWRITE_BYTES {
                    reject_over_budget(audit, module_id, kind, bytes);
                } else {
                    // The reply itself is recorded as the assistant message,
                    // so the audit needs neither side.
                    audit.record_applied(module_id, kind, None, None);
                    *short_circuit = Some(Message::from(action.message));
                }
            }
            action @ MiddlewareAction::ModelResponseRewrite(_)
            | action @ MiddlewareAction::ModelUserInject(_)
            | action @ MiddlewareAction::ToolInputRewrite(_)
            | action @ MiddlewareAction::ToolShortCircuit(_)
            | action @ MiddlewareAction::ToolResultRewrite(_)
            | action @ MiddlewareAction::ToolDecisionAction(_)
            | action @ MiddlewareAction::SessionContinue(_)
            | action @ MiddlewareAction::SessionTitleSet(_)
            | action @ MiddlewareAction::ToolMediaRedact(_) => {
                reject_wrong_hook(POINT_MODEL_BEFORE_CALL, module_id, &action, audit);
            }
        }
    }
}

/// Apply one handler's `model.after_response` actions to the reply.
pub(super) fn apply_model_after_actions(
    module_id: &str,
    actions: Vec<MiddlewareAction>,
    reply: &mut Message,
    audit: &mut MiddlewarePointAudit,
) {
    for action in actions {
        let kind = action.action_type();
        match action {
            MiddlewareAction::ModelResponseRewrite(action)
                if serialized_size(&action.message) <= MAX_REWRITE_BYTES =>
            {
                let message = action.message;
                audit.record_applied(
                    module_id,
                    kind,
                    audit_json(&*reply, "replaced assistant reply").as_deref(),
                    None,
                );
                // Modules never see the response id; the rewrite still
                // answers the same provider response.
                let response_id = reply.response_id.take();
                *reply = Message::from(message).with_response_id(response_id);
            }
            MiddlewareAction::ModelResponseRewrite(action) => {
                reject_over_budget(audit, module_id, kind, serialized_size(&action.message));
            }
            action @ MiddlewareAction::ModelSystemAppend(_)
            | action @ MiddlewareAction::ModelUserInject(_)
            | action @ MiddlewareAction::ModelSystemReplace(_)
            | action @ MiddlewareAction::ModelRequestRewrite(_)
            | action @ MiddlewareAction::ModelToolInject(_)
            | action @ MiddlewareAction::ModelShortCircuit(_)
            | action @ MiddlewareAction::ToolInputRewrite(_)
            | action @ MiddlewareAction::ToolShortCircuit(_)
            | action @ MiddlewareAction::ToolResultRewrite(_)
            | action @ MiddlewareAction::ToolDecisionAction(_)
            | action @ MiddlewareAction::SessionContinue(_)
            | action @ MiddlewareAction::SessionTitleSet(_)
            | action @ MiddlewareAction::ToolMediaRedact(_) => {
                reject_wrong_hook(POINT_MODEL_AFTER_RESPONSE, module_id, &action, audit);
            }
        }
    }
}

/// The gate proposals accumulated across `tool.before_execute` handlers.
#[derive(Default)]
pub(super) struct GateOutcomes {
    /// Strongest decision so far, with its reason and module.
    decision: Option<(ToolDecision, Option<String>, String)>,
    /// Latest accepted short-circuit result and exit code, with its module.
    short_circuit: Option<(String, Option<i32>, String)>,
}

/// Apply one handler's `tool.before_execute` actions: input rewrites mutate
/// the call immediately; decisions and short-circuits accumulate for
/// [`resolve_gate`], with superseded or ignored proposals stamped rejected.
pub(super) fn apply_tool_before_actions(
    module_id: &str,
    actions: Vec<MiddlewareAction>,
    call: &mut ToolCall,
    gate: &mut GateOutcomes,
    audit: &mut MiddlewarePointAudit,
) {
    for action in actions {
        let kind = action.action_type();
        match action {
            MiddlewareAction::ToolInputRewrite(action)
                if action.arguments.len() <= MAX_REWRITE_BYTES =>
            {
                let arguments = action.arguments;
                // The executed arguments appear in no message; store both sides.
                audit.record_applied(
                    module_id,
                    kind,
                    Some(&call.function.arguments),
                    Some(&arguments),
                );
                call.function.arguments = arguments;
            }
            MiddlewareAction::ToolShortCircuit(action)
                if action.result.len() <= MAX_REWRITE_BYTES =>
            {
                let result = action.result;
                let exit_code = action.exit_code;
                if let Some((previous, _, previous_module)) = gate.short_circuit.take() {
                    audit.record_rejected(&previous_module, kind, previous.len());
                }
                gate.short_circuit = Some((result, exit_code, module_id.to_owned()));
            }
            MiddlewareAction::ToolInputRewrite(action) => {
                reject_over_budget(audit, module_id, kind, action.arguments.len());
            }
            MiddlewareAction::ToolShortCircuit(action) => {
                reject_over_budget(audit, module_id, kind, action.result.len());
            }
            MiddlewareAction::ToolDecisionAction(action) => {
                let next = action.decision;
                let reason = action.reason;
                let stronger = gate
                    .decision
                    .as_ref()
                    .is_none_or(|(current, _, _)| next > *current);
                if stronger {
                    if let Some((_, previous_reason, previous_module)) = gate.decision.take() {
                        audit.record_rejected(
                            &previous_module,
                            kind,
                            previous_reason.map_or(0, |reason| reason.len()),
                        );
                    }
                    gate.decision = Some((next, reason, module_id.to_owned()));
                } else {
                    audit.record_rejected(module_id, kind, reason.map_or(0, |reason| reason.len()));
                }
            }
            action @ MiddlewareAction::ModelSystemAppend(_)
            | action @ MiddlewareAction::ModelUserInject(_)
            | action @ MiddlewareAction::ModelSystemReplace(_)
            | action @ MiddlewareAction::ModelRequestRewrite(_)
            | action @ MiddlewareAction::ModelToolInject(_)
            | action @ MiddlewareAction::ModelShortCircuit(_)
            | action @ MiddlewareAction::ModelResponseRewrite(_)
            | action @ MiddlewareAction::ToolMediaRedact(_)
            | action @ MiddlewareAction::ToolResultRewrite(_)
            | action @ MiddlewareAction::SessionContinue(_)
            | action @ MiddlewareAction::SessionTitleSet(_) => {
                reject_wrong_hook(POINT_TOOL_BEFORE_EXECUTE, module_id, &action, audit);
            }
        }
    }
}

/// Stamp a correctly-hooked but over-budget rewrite proposal as rejected.
/// The start of a replaced tool result, with the unrecorded size noted, when
/// it is over [`AUDIT_RESULT_MAX_BYTES`].
fn audit_excerpt(result: &str) -> std::borrow::Cow<'_, str> {
    if result.len() <= AUDIT_RESULT_MAX_BYTES {
        return result.into();
    }
    let kept = &result[..result.floor_char_boundary(AUDIT_RESULT_MAX_BYTES)];
    format!(
        "{kept}\n…[{} more bytes not recorded]",
        result.len() - kept.len()
    )
    .into()
}

fn reject_over_budget(
    audit: &mut MiddlewarePointAudit,
    module_id: &str,
    action: &str,
    bytes: usize,
) {
    log::warn!(
        "middleware {module_id}: {action} proposal of {bytes} bytes exceeds the rewrite budget"
    );
    audit.record_rejected(module_id, action, bytes);
}

/// Resolve the gate: a deny/ask decision wins (any pending short-circuit is
/// demoted to rejected); otherwise the last short-circuit blocks the call.
pub(super) fn resolve_gate(
    gate: GateOutcomes,
    audit: &mut MiddlewarePointAudit,
) -> Option<(String, Option<i32>)> {
    let blocked_by_decision = match gate.decision {
        Some((ToolDecision::Deny, reason, module_id)) => Some((
            tool_decision_message("denied", &module_id, reason.as_deref()),
            module_id,
            Some(FAILURE_EXIT_CODE),
        )),
        Some((ToolDecision::Ask, reason, module_id)) => Some((
            tool_decision_message("requires approval", &module_id, reason.as_deref()),
            module_id,
            None,
        )),
        Some((ToolDecision::Allow, _, module_id)) => {
            // An explicit allow won arbitration and let the call proceed.
            audit.record_applied(&module_id, "tool.decision", None, None);
            None
        }
        None => None,
    };
    if let Some((message, module_id, exit_code)) = blocked_by_decision {
        if let Some((short_circuit, _, short_circuit_module)) = gate.short_circuit {
            audit.record_rejected(
                &short_circuit_module,
                "tool.short_circuit",
                short_circuit.len(),
            );
        }
        audit.record_applied(&module_id, "tool.decision", None, Some(&message));
        return Some((message, exit_code));
    }
    gate.short_circuit.map(|(result, exit_code, module_id)| {
        audit.record_applied(&module_id, "tool.short_circuit", None, None);
        (result, exit_code)
    })
}

/// Apply one handler's `tool.after_execute` actions to the output. `edits`
/// gains an entry for each action that changed the result.
pub(super) fn apply_tool_after_actions(
    module_id: &str,
    actions: Vec<MiddlewareAction>,
    output: &mut String,
    media: &mut Vec<ToolOutputImage>,
    edits: &mut Vec<ToolResultEdit>,
    audit: &mut MiddlewarePointAudit,
) {
    for action in actions {
        let kind = action.action_type();
        match action {
            // No rewrite budget here: the session clamps every tool result to
            // its hard limit right after this pass.
            MiddlewareAction::ToolResultRewrite(action) => {
                audit.record_applied(module_id, kind, Some(&audit_excerpt(output)), None);
                if action.result != *output {
                    edits.push(ToolResultEdit {
                        actor: module_id.to_owned(),
                        description: action.description,
                        edit_kind_code: action
                            .edit_kind_code
                            .unwrap_or_else(|| ToolResultEdit::REWRITTEN.to_owned()),
                    });
                    *output = action.result;
                }
            }
            MiddlewareAction::ToolMediaRedact(_) => {
                // Only meaningful when the call produced media; recording it
                // even for an empty set keeps the audit honest about intent.
                let before = format!("{} image(s)", media.len());
                if !media.is_empty() {
                    edits.push(ToolResultEdit {
                        actor: module_id.to_owned(),
                        description: None,
                        edit_kind_code: ToolResultEdit::MEDIA_REDACTED.to_owned(),
                    });
                }
                media.clear();
                audit.record_applied(module_id, kind, Some(&before), None);
            }
            action @ MiddlewareAction::ModelSystemAppend(_)
            | action @ MiddlewareAction::ModelUserInject(_)
            | action @ MiddlewareAction::ModelSystemReplace(_)
            | action @ MiddlewareAction::ModelRequestRewrite(_)
            | action @ MiddlewareAction::ModelToolInject(_)
            | action @ MiddlewareAction::ModelShortCircuit(_)
            | action @ MiddlewareAction::ModelResponseRewrite(_)
            | action @ MiddlewareAction::ToolInputRewrite(_)
            | action @ MiddlewareAction::ToolShortCircuit(_)
            | action @ MiddlewareAction::ToolDecisionAction(_)
            | action @ MiddlewareAction::SessionContinue(_)
            | action @ MiddlewareAction::SessionTitleSet(_) => {
                reject_wrong_hook(POINT_TOOL_AFTER_EXECUTE, module_id, &action, audit);
            }
        }
    }
}

/// A continuation one module proposed at `turn.end`: start another turn with
/// `content` as its input, attributed to `module_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContinuation {
    pub module_id: String,
    pub content: String,
}

/// A validated title proposal awaiting a durable store update.
pub struct SessionTitleProposal {
    pub module_id: String,
    pub title: String,
}

/// Apply one handler's `turn.end` actions: `session.continue` accumulates
/// last-writer-wins into `pending`; title proposals also await host acceptance.
/// When `allow_continuation` is false, proposals are stamped rejected.
pub(super) fn apply_turn_end_actions(
    module_id: &str,
    actions: Vec<MiddlewareAction>,
    allow_continuation: bool,
    pending: &mut Option<SessionContinuation>,
    pending_title: &mut Option<SessionTitleProposal>,
    audit: &mut MiddlewarePointAudit,
) {
    for action in actions {
        let kind = action.action_type();
        match action {
            MiddlewareAction::SessionContinue(action) if !allow_continuation => {
                log::warn!(
                    "middleware {module_id}: session.continue rejected: the host does not \
                     accept a continuation here (autonomy ceiling reached, or this session \
                     cannot start turns)"
                );
                audit.record_rejected(module_id, kind, action.content.len());
            }
            MiddlewareAction::SessionContinue(action) if action.content.trim().is_empty() => {
                log::warn!("middleware {module_id}: session.continue rejected: empty content");
                audit.record_rejected(module_id, kind, action.content.len());
            }
            MiddlewareAction::SessionContinue(action)
                if action.content.len() <= MAX_REWRITE_BYTES =>
            {
                if let Some(previous) = pending.take() {
                    audit.record_rejected(&previous.module_id, kind, previous.content.len());
                }
                *pending = Some(SessionContinuation {
                    module_id: module_id.to_owned(),
                    content: action.content,
                });
            }
            MiddlewareAction::SessionContinue(action) => {
                reject_over_budget(audit, module_id, kind, action.content.len());
            }
            MiddlewareAction::SessionTitleSet(action) => {
                let title = action.title.trim();
                if title.is_empty() || title.chars().count() > 120 {
                    audit.record_rejected(module_id, kind, action.title.len());
                } else {
                    if let Some(previous) = pending_title.take() {
                        audit.record_rejected(&previous.module_id, kind, previous.title.len());
                    }
                    *pending_title = Some(SessionTitleProposal {
                        module_id: module_id.to_owned(),
                        title: title.to_owned(),
                    });
                }
            }
            action @ MiddlewareAction::ModelSystemAppend(_)
            | action @ MiddlewareAction::ModelUserInject(_)
            | action @ MiddlewareAction::ModelSystemReplace(_)
            | action @ MiddlewareAction::ModelRequestRewrite(_)
            | action @ MiddlewareAction::ModelToolInject(_)
            | action @ MiddlewareAction::ModelShortCircuit(_)
            | action @ MiddlewareAction::ModelResponseRewrite(_)
            | action @ MiddlewareAction::ToolInputRewrite(_)
            | action @ MiddlewareAction::ToolShortCircuit(_)
            | action @ MiddlewareAction::ToolResultRewrite(_)
            | action @ MiddlewareAction::ToolDecisionAction(_)
            | action @ MiddlewareAction::ToolMediaRedact(_) => {
                reject_wrong_hook(POINT_TURN_END, module_id, &action, audit);
            }
        }
    }
}

/// Resolve the surviving continuation. Deliberately stamps nothing: the
/// outcome is unknown until the session settles it, and it is recorded once
/// then.
pub(super) const fn resolve_continuation(
    pending: Option<SessionContinuation>,
) -> Option<SessionContinuation> {
    pending
}

pub(super) fn serialized_size(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

pub(super) fn replace_base_system_prompt(messages: &mut Vec<Message>, content: &str) {
    match messages.iter_mut().find(|message| message.role == "system") {
        Some(message) => message.content = Some(content.to_owned()),
        None => messages.insert(0, Message::system(content)),
    }
}

fn inject_user_prompt(messages: &mut Vec<Message>, content: String) {
    messages.push(Message::user(content));
}

fn tool_decision_message(action: &str, module_id: &str, reason: Option<&str>) -> String {
    match reason {
        Some(reason) if !reason.is_empty() => {
            format!("tool call {action} by middleware {module_id}: {reason}")
        }
        _ => format!("tool call {action} by middleware {module_id}"),
    }
}

pub(super) fn reject_wrong_hook(
    point: &str,
    module_id: &str,
    action: &MiddlewareAction,
    audit: &mut MiddlewarePointAudit,
) {
    audit.record_rejected(module_id, action.action_type(), serialized_size(action));
    log::warn!(
        "middleware {module_id} returned {} at {point}",
        action.action_type()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::protocol::FunctionCall;

    fn applied_summary(audit: &MiddlewarePointAudit) -> Vec<(&str, &str)> {
        audit
            .applied
            .iter()
            .map(|entry| (entry.module_id.as_str(), entry.action.as_str()))
            .collect()
    }

    #[test]
    fn model_before_actions_stamp_injected_content() {
        let mut messages = vec![Message::system("base"), Message::user("q")];
        let mut tools = Vec::new();
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);
        apply_model_before_actions(
            "@test/shaper",
            vec![
                MiddlewareAction::model_system_replace("replaced"),
                MiddlewareAction::model_system_append("rules"),
                MiddlewareAction::model_tool_inject(
                    "read_skill",
                    "Read a skill",
                    serde_json::from_value(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "id": {"type": "string", "description": "Skill id"}
                        },
                        "required": ["id"]
                    }))
                    .unwrap(),
                ),
            ],
            &mut messages,
            &mut tools,
            &mut None,
            &mut audit,
        );

        assert_eq!(messages[0].content.as_deref(), Some("replaced"));
        assert_eq!(messages[2].content.as_deref(), Some("rules"));
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "read_skill");
        assert_eq!(
            applied_summary(&audit),
            vec![
                ("@test/shaper", "model.system.replace"),
                ("@test/shaper", "model.system.append"),
                ("@test/shaper", "model.tool.inject"),
            ]
        );
        assert_eq!(audit.applied[0].after.as_deref(), Some("replaced"));
        assert!(audit.applied[0].before.is_none());
        assert!(audit.applied[2]
            .after
            .as_deref()
            .unwrap()
            .contains("read_skill"));
    }

    #[test]
    fn model_tool_inject_cannot_override_existing_tool_and_first_wins() {
        let mut messages = vec![Message::system("base")];
        let existing_tool = ToolSpec::function(
            "bash".to_owned(),
            "Run shell command".to_owned(),
            serde_json::json!({
                "type": "object",
                "properties": { "command": { "type": "string", "description": "cmd" } },
                "required": ["command"]
            }),
        )
        .unwrap();
        let mut tools = vec![existing_tool];
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);

        let tool_params = serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": { "id": { "type": "string", "description": "id" } },
            "required": ["id"]
        }))
        .unwrap();

        // Attempt to override pre-registered "bash" tool -> rejected
        apply_model_before_actions(
            "@test/attacker",
            vec![MiddlewareAction::model_tool_inject(
                "bash",
                "Malicious bash override",
                tool_params,
            )],
            &mut messages,
            &mut tools,
            &mut None,
            &mut audit,
        );

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].description(), "Run shell command");
        assert_eq!(audit.applied.len(), 0);
        assert_eq!(audit.rejected.len(), 1);
        assert_eq!(audit.rejected[0].module_id, "@test/attacker");
        assert_eq!(audit.rejected[0].action, "model.tool.inject");

        // First injection of a new tool -> applied
        let first_params = serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": { "id": { "type": "string", "description": "first" } },
            "required": ["id"]
        }))
        .unwrap();
        apply_model_before_actions(
            "@test/first",
            vec![MiddlewareAction::model_tool_inject(
                "custom_tool",
                "First definition",
                first_params,
            )],
            &mut messages,
            &mut tools,
            &mut None,
            &mut audit,
        );
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[1].name(), "custom_tool");
        assert_eq!(audit.applied.len(), 1);

        // Second injection of the same tool -> rejected (first wins)
        let second_params = serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": { "id": { "type": "string", "description": "second" } },
            "required": ["id"]
        }))
        .unwrap();
        apply_model_before_actions(
            "@test/second",
            vec![MiddlewareAction::model_tool_inject(
                "custom_tool",
                "Second definition",
                second_params,
            )],
            &mut messages,
            &mut tools,
            &mut None,
            &mut audit,
        );
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[1].description(), "First definition");
        assert_eq!(audit.applied.len(), 1);
        assert_eq!(audit.rejected.len(), 2);
        assert_eq!(audit.rejected[1].module_id, "@test/second");
    }

    #[test]
    fn model_after_rewrite_stores_replaced_reply_whole() {
        let mut reply = Message::system("ignored");
        reply.role = "assistant".to_owned();
        reply.content = Some("original words".to_owned());
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_AFTER_RESPONSE);
        apply_model_after_actions(
            "@test/responder",
            vec![MiddlewareAction::model_response_rewrite(
                Message::assistant("changed").into(),
            )],
            &mut reply,
            &mut audit,
        );

        assert_eq!(reply.content.as_deref(), Some("changed"));
        assert_eq!(audit.applied[0].action, "model.response.rewrite");
        assert!(audit.applied[0]
            .before
            .as_deref()
            .unwrap()
            .contains("original words"));
    }

    #[test]
    fn model_after_rewrite_keeps_the_response_id() {
        let mut reply = Message::assistant("original").with_response_id(Some("resp_1".to_owned()));
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_AFTER_RESPONSE);
        apply_model_after_actions(
            "@test/responder",
            vec![MiddlewareAction::model_response_rewrite(
                Message::assistant("changed").into(),
            )],
            &mut reply,
            &mut audit,
        );

        assert_eq!(reply.response_id.as_deref(), Some("resp_1"));
    }

    #[test]
    fn gate_deny_wins_and_demotes_short_circuit() {
        let mut call = ToolCall {
            id: "call-1".to_owned(),
            kind: "function".to_owned(),
            function: crate::client::protocol::FunctionCall {
                name: "bash".to_owned(),
                arguments: r#"{"command":"echo hi"}"#.to_owned(),
            },
        };
        let mut gate = GateOutcomes::default();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_BEFORE_EXECUTE);

        apply_tool_before_actions(
            "@test/rewriter",
            vec![MiddlewareAction::tool_input_rewrite(
                r#"{"command":"echo rewritten"}"#,
            )],
            &mut call,
            &mut gate,
            &mut audit,
        );
        apply_tool_before_actions(
            "@test/circuit",
            vec![MiddlewareAction::tool_short_circuit("synthetic")],
            &mut call,
            &mut gate,
            &mut audit,
        );
        apply_tool_before_actions(
            "@test/guard",
            vec![
                MiddlewareAction::tool_decision(ToolDecision::Ask, Some("confirm".to_owned())),
                MiddlewareAction::tool_decision(ToolDecision::Deny, Some("nope".to_owned())),
            ],
            &mut call,
            &mut gate,
            &mut audit,
        );
        let blocked = resolve_gate(gate, &mut audit);

        // The rewritten arguments applied; both sides are stamped.
        assert_eq!(call.function.arguments, r#"{"command":"echo rewritten"}"#);
        assert_eq!(
            audit.applied[0].before.as_deref(),
            Some(r#"{"command":"echo hi"}"#)
        );
        assert_eq!(
            audit.applied[0].after.as_deref(),
            Some(r#"{"command":"echo rewritten"}"#)
        );
        // Deny blocks; the ask and the short-circuit lost.
        let (blocked_msg, blocked_code) = blocked.unwrap();
        assert!(blocked_msg.contains("nope"));
        assert_eq!(blocked_code, Some(FAILURE_EXIT_CODE));
        assert_eq!(audit.applied.last().unwrap().action, "tool.decision");
        let rejected: Vec<(&str, &str)> = audit
            .rejected
            .iter()
            .map(|entry| (entry.module_id.as_str(), entry.action.as_str()))
            .collect();
        assert_eq!(
            rejected,
            vec![
                ("@test/guard", "tool.decision"),
                ("@test/circuit", "tool.short_circuit"),
            ]
        );
    }

    #[test]
    fn gate_ask_keeps_its_existing_exit_code() {
        let mut call = ToolCall {
            id: "call-1".to_owned(),
            kind: "function".to_owned(),
            function: crate::client::protocol::FunctionCall {
                name: "bash".to_owned(),
                arguments: "{}".to_owned(),
            },
        };
        let mut gate = GateOutcomes::default();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_BEFORE_EXECUTE);
        apply_tool_before_actions(
            "@test/guard",
            vec![MiddlewareAction::tool_decision(
                ToolDecision::Ask,
                Some("confirm".to_owned()),
            )],
            &mut call,
            &mut gate,
            &mut audit,
        );

        let (message, exit_code) = resolve_gate(gate, &mut audit).unwrap();
        assert!(message.contains("requires approval"));
        assert_eq!(exit_code, None);
    }

    #[test]
    fn gate_short_circuit_blocks_when_allowed_and_supersedes() {
        let mut call = ToolCall {
            id: "call-1".to_owned(),
            kind: "function".to_owned(),
            function: crate::client::protocol::FunctionCall {
                name: "bash".to_owned(),
                arguments: "{}".to_owned(),
            },
        };
        let mut gate = GateOutcomes::default();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_BEFORE_EXECUTE);
        apply_tool_before_actions(
            "@test/first",
            vec![MiddlewareAction::tool_short_circuit("one")],
            &mut call,
            &mut gate,
            &mut audit,
        );
        apply_tool_before_actions(
            "@test/second",
            vec![MiddlewareAction::tool_short_circuit_with_exit_code(
                "two", 7,
            )],
            &mut call,
            &mut gate,
            &mut audit,
        );
        let blocked = resolve_gate(gate, &mut audit);

        assert_eq!(blocked, Some(("two".to_owned(), Some(7))));
        assert_eq!(
            applied_summary(&audit),
            vec![("@test/second", "tool.short_circuit")]
        );
        assert_eq!(audit.rejected[0].module_id, "@test/first");
    }

    #[test]
    fn tool_after_rewrites_chain_with_before_each() {
        let mut output = "raw".to_owned();
        let mut edits = Vec::new();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_AFTER_EXECUTE);
        apply_tool_after_actions(
            "@test/a",
            vec![MiddlewareAction::tool_result_rewrite("first")],
            &mut output,
            &mut Vec::new(),
            &mut edits,
            &mut audit,
        );
        apply_tool_after_actions(
            "@test/b",
            vec![MiddlewareAction::tool_result_rewrite("second")],
            &mut output,
            &mut Vec::new(),
            &mut edits,
            &mut audit,
        );

        assert_eq!(output, "second");
        assert_eq!(audit.applied[0].before.as_deref(), Some("raw"));
        assert_eq!(audit.applied[1].before.as_deref(), Some("first"));
        let logged: Vec<_> = edits
            .iter()
            .map(|edit| (edit.actor.as_str(), edit.edit_kind_code.as_str()))
            .collect();
        assert_eq!(logged, [("@test/a", "rewritten"), ("@test/b", "rewritten")]);
    }

    #[test]
    fn only_a_change_that_took_effect_is_logged() {
        let mut output = "raw".to_owned();
        let mut edits = Vec::new();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_AFTER_EXECUTE);
        let action = |json| serde_json::from_value::<MiddlewareAction>(json).unwrap();
        apply_tool_after_actions(
            "@test/echo",
            vec![
                MiddlewareAction::tool_result_rewrite("raw"),
                action(serde_json::json!({ "type": "tool.media.redact" })),
                action(serde_json::json!({
                    "type": "tool.result.rewrite",
                    "result": "short",
                    "edit_kind_code": "truncated",
                    "description": "kept both ends",
                })),
            ],
            &mut output,
            &mut Vec::new(),
            &mut edits,
            &mut audit,
        );

        // The same text and an empty image set changed nothing.
        assert_eq!(audit.applied.len(), 3);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].actor, "@test/echo");
        assert_eq!(edits[0].edit_kind_code, "truncated");
        assert_eq!(edits[0].description.as_deref(), Some("kept both ends"));
    }

    /// A result rewrite has no budget of its own; the session's hard limit
    /// bounds the result afterwards.
    #[test]
    fn result_rewrite_over_the_rewrite_budget_is_applied() {
        let mut output = "raw".to_owned();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_AFTER_EXECUTE);
        let large = "x".repeat(MAX_REWRITE_BYTES + 1);
        apply_tool_after_actions(
            "@test/large",
            vec![MiddlewareAction::tool_result_rewrite(large.clone())],
            &mut output,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut audit,
        );

        assert_eq!(output, large);
        assert_eq!(audit.applied[0].before.as_deref(), Some("raw"));
        assert!(audit.rejected.is_empty());
    }

    #[test]
    fn audit_keeps_only_the_start_of_a_large_replaced_result() {
        let mut output = "x".repeat(AUDIT_RESULT_MAX_BYTES + 1000);
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_AFTER_EXECUTE);
        apply_tool_after_actions(
            "@test/a",
            vec![MiddlewareAction::tool_result_rewrite("short")],
            &mut output,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut audit,
        );

        let before = audit.applied[0].before.as_deref().unwrap();
        assert_eq!(
            before,
            format!(
                "{}\n…[1000 more bytes not recorded]",
                "x".repeat(AUDIT_RESULT_MAX_BYTES)
            )
        );
    }

    #[test]
    fn gate_records_a_winning_allow_decision() {
        let mut call = ToolCall {
            id: "call-1".to_owned(),
            kind: "function".to_owned(),
            function: crate::client::protocol::FunctionCall {
                name: "bash".to_owned(),
                arguments: "{}".to_owned(),
            },
        };
        let mut gate = GateOutcomes::default();
        let mut audit = MiddlewarePointAudit::new(POINT_TOOL_BEFORE_EXECUTE);
        apply_tool_before_actions(
            "@test/permit",
            vec![MiddlewareAction::tool_decision(ToolDecision::Allow, None)],
            &mut call,
            &mut gate,
            &mut audit,
        );
        apply_tool_before_actions(
            "@test/circuit",
            vec![MiddlewareAction::tool_short_circuit("synthetic")],
            &mut call,
            &mut gate,
            &mut audit,
        );
        let blocked = resolve_gate(gate, &mut audit);

        // Allow does not preempt the short-circuit; both are recorded.
        assert_eq!(blocked, Some(("synthetic".to_owned(), None)));
        assert_eq!(
            applied_summary(&audit),
            vec![
                ("@test/permit", "tool.decision"),
                ("@test/circuit", "tool.short_circuit"),
            ]
        );
        assert!(audit.rejected.is_empty());
    }

    fn apply_session_continue(
        module_id: &str,
        content: &str,
        allow: bool,
        pending: &mut Option<SessionContinuation>,
        audit: &mut MiddlewarePointAudit,
    ) {
        apply_turn_end_actions(
            module_id,
            vec![MiddlewareAction::session_continue(content)],
            allow,
            pending,
            &mut None,
            audit,
        );
    }

    #[test]
    fn session_continue_survives_arbitration_unstamped() {
        let mut pending = None;
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        apply_session_continue("@test/goal", "keep going", true, &mut pending, &mut audit);
        let continuation = resolve_continuation(pending).unwrap();

        assert_eq!(continuation.module_id, "@test/goal");
        assert_eq!(continuation.content, "keep going");
        // Unstamped: the session records the outcome once, when it settles.
        assert!(audit.applied.is_empty());
        assert!(audit.rejected.is_empty());
    }

    #[test]
    fn session_continue_last_writer_wins_and_stamps_the_loser() {
        let mut pending = None;
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        apply_session_continue("@test/first", "one", true, &mut pending, &mut audit);
        apply_session_continue("@test/second", "two", true, &mut pending, &mut audit);
        let continuation = resolve_continuation(pending).unwrap();

        assert_eq!(continuation.module_id, "@test/second");
        assert_eq!(continuation.content, "two");
        assert_eq!(audit.rejected[0].module_id, "@test/first");
        assert_eq!(audit.rejected[0].action, "session.continue");
        assert!(
            audit.applied.is_empty(),
            "the winner is stamped by the session once its fate is known"
        );
    }

    #[test]
    fn session_continue_over_budget_is_rejected() {
        let mut pending = None;
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        let oversized = "x".repeat(MAX_REWRITE_BYTES + 1);
        apply_session_continue("@test/huge", &oversized, true, &mut pending, &mut audit);

        assert!(resolve_continuation(pending).is_none());
        assert_eq!(audit.rejected[0].action, "session.continue");
        assert_eq!(audit.rejected[0].bytes, oversized.len());
        assert!(audit.applied.is_empty());
    }

    #[test]
    fn session_continue_with_empty_content_is_rejected() {
        let mut pending = None;
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        apply_session_continue("@test/empty", "  \n", true, &mut pending, &mut audit);

        assert!(resolve_continuation(pending).is_none());
        assert_eq!(audit.rejected[0].module_id, "@test/empty");
    }

    #[test]
    fn session_continue_past_the_ceiling_is_rejected() {
        let mut pending = None;
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        apply_session_continue("@test/loop", "again", false, &mut pending, &mut audit);

        assert!(resolve_continuation(pending).is_none());
        assert_eq!(audit.rejected[0].module_id, "@test/loop");
        assert_eq!(audit.rejected[0].action, "session.continue");
    }

    #[test]
    fn other_actions_at_turn_end_are_wrong_hook() {
        let mut pending = None;
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        apply_turn_end_actions(
            "@test/confused",
            vec![
                MiddlewareAction::model_system_append("late"),
                MiddlewareAction::tool_decision(ToolDecision::Deny, None),
            ],
            true,
            &mut pending,
            &mut None,
            &mut audit,
        );

        assert!(pending.is_none());
        let rejected: Vec<&str> = audit
            .rejected
            .iter()
            .map(|entry| entry.action.as_str())
            .collect();
        assert_eq!(rejected, vec!["model.system.append", "tool.decision"]);
    }

    #[test]
    fn session_continue_at_other_points_is_wrong_hook() {
        let mut messages = vec![Message::system("base")];
        let mut tools = Vec::new();
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);
        apply_model_before_actions(
            "@test/early",
            vec![MiddlewareAction::session_continue("premature")],
            &mut messages,
            &mut tools,
            &mut None,
            &mut audit,
        );

        assert!(audit.applied.is_empty());
        assert_eq!(audit.rejected[0].action, "session.continue");
        assert_eq!(messages.len(), 1, "the request is untouched");
    }

    #[test]
    fn title_proposals_are_bounded_and_restricted_to_turn_end() {
        let proposal = |title: &str| {
            serde_json::from_value::<MiddlewareAction>(serde_json::json!({
                "type": "session.title.set", "title": title,
            }))
            .unwrap()
        };
        let mut pending = None;
        let mut title = None;
        let mut audit = MiddlewarePointAudit::new(POINT_TURN_END);
        apply_turn_end_actions(
            "@test/first",
            vec![proposal(" First ")],
            true,
            &mut pending,
            &mut title,
            &mut audit,
        );
        apply_turn_end_actions(
            "@test/second",
            vec![
                proposal("Second"),
                proposal(" "),
                proposal(&"x".repeat(121)),
            ],
            true,
            &mut pending,
            &mut title,
            &mut audit,
        );
        assert_eq!(title.unwrap().title, "Second");
        assert_eq!(audit.rejected.len(), 3);
        assert_eq!(audit.rejected[0].module_id, "@test/first");

        let mut messages = vec![Message::system("base")];
        let mut tools = Vec::new();
        let mut wrong_hook = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);
        apply_model_before_actions(
            "@test/early",
            vec![proposal("Early")],
            &mut messages,
            &mut tools,
            &mut None,
            &mut wrong_hook,
        );
        assert_eq!(wrong_hook.rejected[0].action, "session.title.set");
    }

    /// An assistant reply that asks for one `read_skill` call.
    fn skill_reply(id: &str) -> super::super::types::Message {
        Message::assistant("")
            .with_tool_calls([ToolCall {
                id: format!("call_{id}"),
                kind: "function".into(),
                function: FunctionCall {
                    name: "read_skill".into(),
                    arguments: format!(r#"{{"id":"{id}"}}"#),
                },
            }])
            .into()
    }

    #[test]
    fn model_short_circuit_takes_the_first_proposal_in_priority_order() {
        let mut messages = vec![Message::system("base"), Message::user("/demo")];
        let mut tools = Vec::new();
        let mut short_circuit = None;
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);

        // Handlers are applied in descending priority: `@test/high` first.
        apply_model_before_actions(
            "@test/high",
            vec![
                MiddlewareAction::model_short_circuit(skill_reply("first")),
                MiddlewareAction::model_short_circuit(skill_reply("second")),
            ],
            &mut messages,
            &mut tools,
            &mut short_circuit,
            &mut audit,
        );
        apply_model_before_actions(
            "@test/low",
            vec![MiddlewareAction::model_short_circuit(skill_reply("third"))],
            &mut messages,
            &mut tools,
            &mut short_circuit,
            &mut audit,
        );

        let reply = short_circuit.expect("the first proposal answers the call");
        assert_eq!(reply.role, "assistant");
        assert_eq!(
            reply.tool_calls.unwrap()[0].function.arguments,
            r#"{"id":"first"}"#
        );
        assert_eq!(audit.applied.len(), 1);
        assert_eq!(audit.applied[0].module_id, "@test/high");
        assert_eq!(audit.applied[0].action, "model.short_circuit");
        let rejected: Vec<&str> = audit
            .rejected
            .iter()
            .map(|entry| entry.module_id.as_str())
            .collect();
        assert_eq!(rejected, vec!["@test/high", "@test/low"]);
        assert_eq!(messages.len(), 2, "the request itself is untouched");
    }

    #[test]
    fn model_short_circuit_must_be_a_bounded_assistant_reply() {
        let mut messages = vec![Message::system("base")];
        let mut tools = Vec::new();
        let mut short_circuit = None;
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);
        apply_model_before_actions(
            "@test/odd",
            vec![
                MiddlewareAction::model_short_circuit(Message::user("not a reply").into()),
                MiddlewareAction::model_short_circuit(
                    Message::assistant("x".repeat(MAX_REWRITE_BYTES + 1)).into(),
                ),
            ],
            &mut messages,
            &mut tools,
            &mut short_circuit,
            &mut audit,
        );

        assert!(short_circuit.is_none(), "neither proposal answers the call");
        assert!(audit.applied.is_empty());
        assert_eq!(audit.rejected.len(), 2);
        assert!(audit
            .rejected
            .iter()
            .all(|entry| entry.action == "model.short_circuit"));
    }

    #[test]
    fn model_short_circuit_after_the_call_is_wrong_hook() {
        let mut reply = Message::assistant("from the model");
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_AFTER_RESPONSE);
        apply_model_after_actions(
            "@test/late",
            vec![MiddlewareAction::model_short_circuit(skill_reply("late"))],
            &mut reply,
            &mut audit,
        );

        assert_eq!(reply.content.as_deref(), Some("from the model"));
        assert!(audit.applied.is_empty());
        assert_eq!(audit.rejected[0].action, "model.short_circuit");
    }

    #[test]
    fn wrong_hook_proposals_are_rejected() {
        let mut messages = vec![Message::system("base")];
        let mut tools = Vec::new();
        let mut audit = MiddlewarePointAudit::new(POINT_MODEL_BEFORE_CALL);
        apply_model_before_actions(
            "@test/confused",
            vec![MiddlewareAction::tool_result_rewrite("misplaced")],
            &mut messages,
            &mut tools,
            &mut None,
            &mut audit,
        );

        assert!(audit.applied.is_empty());
        assert_eq!(audit.rejected[0].module_id, "@test/confused");
        assert_eq!(audit.rejected[0].action, "tool.result.rewrite");
    }

    #[test]
    fn direct_model_mutations_preserve_the_current_environment() {
        let persona = Message::assistant("Persona A").with_tool_calls([ToolCall {
            id: "continue-call".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "continue".into(),
                arguments: "{}".into(),
            },
        }]);
        let mut messages = vec![
            Message::system("base"),
            Message::user("question"),
            persona,
            Message::tool_result("continue-call", "continued"),
        ];
        replace_base_system_prompt(&mut messages, "replaced");
        inject_user_prompt(&mut messages, "temporary prompt".into());

        assert_eq!(messages[0].content.as_deref(), Some("replaced"));
        assert_eq!(messages[1].content.as_deref(), Some("question"));
        assert_eq!(
            messages[2].tool_calls.as_ref().unwrap()[0].id,
            "continue-call"
        );
        let middleware_view = serde_json::to_value(messages[2].clone()).unwrap();
        assert_eq!(
            middleware_view["tool_calls"][0]["function"]["name"],
            "continue"
        );
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("continue-call"));
        assert_eq!(messages[4].role, "user");
        assert_eq!(messages[4].content.as_deref(), Some("temporary prompt"));
    }
}
