//! ACP's selectors and the older mode/model views share one source of truth.
use crate::{cli::PermissionMode, spawn::ClientSettings};
use sakanacode_core::model_catalog;
use serde_json::{json, Value};

use super::{invalid, RpcResult};

#[derive(Clone)]
pub(super) struct Config {
    pub client: ClientSettings,
    pub sandbox: PermissionMode,
    pub auto: bool,
}

fn selector(id: &str, category: &str, name: &str, current: &str, options: Vec<Value>) -> Value {
    json!({"id":id,"type":"select","category":category,"name":name,
        "currentValue":current,"options":options})
}

impl Config {
    fn models(&self) -> Vec<String> {
        let mut ids = model_catalog::model_ids();
        if !ids.contains(&self.client.model) {
            ids.insert(0, self.client.model.clone());
        }
        ids
    }

    fn mode(&self) -> &'static str {
        if self.auto {
            "auto"
        } else {
            "ask"
        }
    }

    pub fn options(&self) -> Value {
        let mut options = vec![
            selector(
                "mode",
                "mode",
                "Tool approvals",
                self.mode(),
                vec![
                    json!({"value":"ask","name":"Ask before running tools"}),
                    json!({"value":"auto","name":"Auto-approve within launch policy"}),
                ],
            ),
            selector(
                "model",
                "model",
                "Model",
                &self.client.model,
                self.models()
                    .iter()
                    .map(|id| json!({"value":id,"name":id}))
                    .collect(),
            ),
        ];
        if let Some(effort) = &self.client.effort {
            options.push(selector(
                "reasoning_effort",
                "thought_level",
                "Reasoning effort",
                effort,
                model_catalog::reasoning_efforts(&self.client.model)
                    .iter()
                    .map(|e| json!({"value":e,"name":e}))
                    .collect(),
            ));
        }
        Value::Array(options)
    }

    pub fn model_state(&self) -> Value {
        let available = self
            .models()
            .into_iter()
            .map(|id| {
                json!({"modelId": id, "name": id,
                "_meta":{"reasoningEfforts":model_catalog::reasoning_efforts(&id)}})
            })
            .collect::<Vec<_>>();
        json!({"currentModelId": self.client.model, "availableModels": available})
    }

    pub fn response(&self) -> Value {
        json!({
            "configOptions":self.options(),
            "modes":{"currentModeId":self.mode(),"availableModes":[
                {"id":"ask","name":"Ask before running tools"},
                {"id":"auto","name":"Auto-approve within launch policy"}]},
            "models":self.model_state()
        })
    }

    pub fn set(&mut self, key: &str, value: &str) -> RpcResult<()> {
        match key {
            "model" if self.models().iter().any(|id| id == value) => {
                let efforts = model_catalog::reasoning_efforts(value);
                if !self
                    .client
                    .effort
                    .as_ref()
                    .is_some_and(|e| efforts.contains(e))
                {
                    self.client.effort = efforts.first().cloned();
                }
                self.client.model = value.to_owned();
            }
            "mode" if matches!(value, "ask" | "auto") => self.auto = value == "auto",
            "reasoning_effort"
                if model_catalog::reasoning_efforts(&self.client.model)
                    .iter()
                    .any(|e| e == value) =>
            {
                self.client.effort = Some(value.to_owned())
            }
            _ => return Err(invalid("Unknown option or unsupported value")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn approval_mode_cannot_relax_the_sandbox() {
        let mut config = Config {
            client: ClientSettings {
                model: "example".into(),
                model_named: true,
                effort: None,
                web_search: false,
            },
            sandbox: PermissionMode::ReadOnly,
            auto: false,
        };
        assert!(config.set("mode", "full-access").is_err());
        config.set("mode", "auto").unwrap();
        assert_eq!(config.sandbox, PermissionMode::ReadOnly);
        assert_eq!(config.options()[0]["currentValue"], "auto");
        assert!(config.set("reasoning_effort", "unlisted").is_err());
    }
}
