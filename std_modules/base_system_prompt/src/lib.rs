//! Base system-prompt middleware.
//!
//! This embedded module runs at `model.before_call`, renders the configured
//! MiniJinja template from host-provided request context, and replaces the
//! leading system message. It intentionally does not preserve the prior base
//! prompt: the template is authoritative.

#[allow(warnings)]
mod bindings;

use bindings::sakanacode::middleware::host;
use bindings::Guest;

use jiff::tz::Offset;
use jiff::Timestamp;
use minijinja::{context, Environment, UndefinedBehavior};
use sakanacode_sdk::middleware as protocol;
use serde::Deserialize;
use serde_json::json;

use protocol::MiddlewareEventEnvelope as Envelope;
use protocol::MiddlewareEventPayload as EventPayload;

const PLUGIN_API: &str = "sakanacode.middleware.v0";

#[derive(Deserialize, Default)]
struct Parameters {
    #[serde(default)]
    template: String,
}

struct Component;

impl Guest for Component {
    fn handle(event_json: String) -> String {
        handle_inner(&event_json)
    }

    /// Offer no slash commands.
    fn slash_commands(_context_json: String) -> String {
        protocol::no_slash_commands()
    }
}

fn empty_response(invocation_id: &str) -> String {
    json!({
        "plugin_api": PLUGIN_API,
        "invocation_id": invocation_id,
        "actions": [],
    })
    .to_string()
}

fn handle_inner(event_json: &str) -> String {
    let event: Envelope = match serde_json::from_str(event_json) {
        Ok(event) => event,
        Err(error) => {
            host::log(
                "warn",
                &format!("base_system_prompt: invalid event: {error}"),
            );
            return empty_response("");
        }
    };
    let EventPayload::ModelBeforeCallPayload(payload) = &event.payload else {
        return empty_response(&event.invocation_id);
    };

    let parameters = match serde_json::from_str::<Parameters>(&host::parameters()) {
        Ok(parameters) => parameters,
        Err(error) => {
            host::log(
                "warn",
                &format!(
                    "base_system_prompt: invalid parameters; keeping the current prompt: {error}"
                ),
            );
            return empty_response(&event.invocation_id);
        }
    };
    let Some(template_source) = configured_template(&parameters) else {
        return empty_response(&event.invocation_id);
    };

    let project_name = project_name(&event.runtime.cwd);
    let current_date = utc_date(event.timestamp_ms);
    let active_model = event.runtime.active_model.unwrap_or_default();
    let active_model_metadata = event.runtime.active_model_metadata.as_ref();
    let reasoning_effort = event
        .runtime
        .reasoning_effort
        .as_deref()
        .unwrap_or_default();
    let turn_id = event.turn_id.unwrap_or_default();
    let original_system_prompt = payload
        .messages
        .iter()
        .find(|message| message.role == "system")
        .and_then(|message| message.content.clone())
        .unwrap_or_default();
    let user_message = payload
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "user")
        .and_then(|message| message.content.clone())
        .unwrap_or_default();

    let mut environment = Environment::new();
    environment.set_undefined_behavior(UndefinedBehavior::Strict);
    let rendered = match environment
        .template_from_str(template_source)
        .and_then(|template| {
            template.render(context! {
                cwd => &event.runtime.cwd,
                project_name => &project_name,
                active_model => &active_model,
                active_model_metadata => active_model_metadata,
                reasoning_effort => reasoning_effort,
                is_subagent => event.runtime.is_subagent,
                original_system_prompt => &original_system_prompt,
                session_id => &event.session_id,
                turn_id => &turn_id,
                timestamp_ms => event.timestamp_ms,
                user_message => &user_message,
                messages => &payload.messages,
                tools => &payload.tools,
                ui_kind => &event.runtime.ui_kind,
                current_date => &current_date,
            })
        }) {
        Ok(rendered) if !rendered.trim().is_empty() => rendered,
        Ok(_) => {
            host::log(
                "warn",
                "base_system_prompt: template rendered an empty prompt; keeping the current prompt",
            );
            return empty_response(&event.invocation_id);
        }
        Err(error) => {
            host::log(
                "warn",
                &format!("base_system_prompt: template render failed: {error}"),
            );
            return empty_response(&event.invocation_id);
        }
    };

    json!({
        "plugin_api": PLUGIN_API,
        "invocation_id": event.invocation_id,
        "actions": [{
            "type": "model.system.replace",
            "content": rendered,
        }],
    })
    .to_string()
}

fn project_name(cwd: &str) -> String {
    cwd.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_owned()
}

/// `timestamp_ms` as a UTC `YYYY-MM-DD` date.
fn utc_date(timestamp_ms: u64) -> String {
    let at = i64::try_from(timestamp_ms)
        .ok()
        .and_then(|ms| Timestamp::from_millisecond(ms).ok());
    // Not `strftime`: its formatter adds about 180 KB to the wasm module.
    Offset::UTC
        .to_datetime(at.unwrap_or_default())
        .date()
        .to_string()
}

fn configured_template(parameters: &Parameters) -> Option<&str> {
    (!parameters.template.trim().is_empty()).then_some(parameters.template.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::num::NonZeroU64;

    /// The embedded default template, extracted from its TOML wrapper.
    fn manifest_template() -> &'static str {
        include_str!("../manifest.toml")
            .split_once("template = \"\"\"")
            .and_then(|(_, rest)| rest.split_once("\"\"\""))
            .map(|(template, _)| template)
            .expect("manifest.toml carries a triple-quoted template")
    }

    #[test]
    fn project_name_uses_the_last_path_component() {
        assert_eq!(project_name("/work/project/"), "project");
        assert_eq!(project_name(r"C:\work\project"), "project");
    }

    #[test]
    fn utc_date_formats_the_utc_calendar_day() {
        // 2026-10-28T23:59:59.999Z
        assert_eq!(utc_date(1_793_231_999_999), "2026-10-28");
    }

    #[test]
    fn configured_template_requires_non_empty_content() {
        let configured = Parameters {
            template: "hello {{ cwd }}".into(),
        };
        assert_eq!(configured_template(&configured), Some("hello {{ cwd }}"));
        assert_eq!(configured_template(&Parameters::default()), None);
        assert_eq!(
            configured_template(&Parameters {
                template: " \n ".into(),
            }),
            None
        );
    }

    #[test]
    fn the_default_template_renders_model_facts() {
        let mut environment = Environment::new();
        environment.set_undefined_behavior(UndefinedBehavior::Strict);
        let template = environment
            .template_from_str(manifest_template())
            .expect("the default template parses");
        let metadata = protocol::ModelMetadata {
            id: "fugu-max".into(),
            context_window: NonZeroU64::new(400_000),
            is_representative: Some(true),
            is_preferred: None,
            disabled: false,
        };
        let render = |model: &str, metadata: Option<protocol::ModelMetadata>, effort: &str| {
            template
                .render(context! {
                    cwd => "/work/sakanacode",
                    project_name => "sakanacode",
                    active_model => model,
                    active_model_metadata => metadata,
                    reasoning_effort => effort,
                    is_subagent => false,
                    original_system_prompt => "",
                    current_date => "2026-12-13",
                    ui_kind => "cli",
                })
                .expect("the default template renders")
        };

        let rendered = render("fugu-max", Some(metadata.clone()), "high");
        assert!(rendered.contains("Active model: fugu-max (reasoning effort: high)."));

        let without_window = protocol::ModelMetadata {
            context_window: None,
            ..metadata
        };
        assert!(render("fugu-max", Some(without_window), "").contains("Active model: fugu-max."));
    }
}

bindings::export!(Component with_types_in bindings);
