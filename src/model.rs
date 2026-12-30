use agent_client_protocol::v1::schema::*;
use halter_providers::ChatProvider;
use serde_json::{Map, Value, json};
use std::{env, path::PathBuf, sync::Arc};
use tokio::sync::watch;

const PRESET: &str = "reasoning_preset";

struct Preset {
    id: &'static str,
    label: &'static str,
    effort: &'static str,
    budget: u32,
    max_tokens: u32,
}

const BALANCED: Preset = Preset {
    id: "balanced",
    label: "Balanced",
    effort: "high",
    budget: 2048,
    max_tokens: 8192,
};
const PRESETS: [Preset; 4] = [
    Preset {
        id: "fast",
        label: "Fast",
        effort: "low",
        budget: 512,
        max_tokens: 4096,
    },
    BALANCED,
    Preset {
        id: "deep",
        label: "Deep",
        effort: "max",
        budget: 4096,
        max_tokens: 12288,
    },
    Preset {
        id: "extended",
        label: "Extended",
        effort: "max",
        budget: 8192,
        max_tokens: 16384,
    },
];

pub fn output_ceiling() -> u32 {
    PRESETS.iter().map(|p| p.max_tokens).max().unwrap()
}

// Preserve exact legacy pairs. An unmatched pair uses the new default.
fn restored_preset(saved: &Choices) -> &'static Preset {
    PRESETS
        .iter()
        .find(|p| match saved.get(PRESET) {
            Some(id) => id == p.id,
            None => {
                saved.get("reasoning_effort").is_some_and(|v| v == p.effort)
                    && saved
                        .get("thinking_budget")
                        .and_then(|v| v.parse::<u32>().ok())
                        == Some(p.budget)
            }
        })
        .unwrap_or(&BALANCED)
}

type Choices = std::collections::BTreeMap<String, String>;

pub struct Selection {
    pub model: String,
    pub provider: ChatProvider,
    pub max_tokens: u32,
    values: Choices,
}

pub struct Model {
    models: Vec<String>,
    current: watch::Sender<Arc<Selection>>,
    file: PathBuf,
    extra: Map<String, Value>,
}

fn selection(extra: &Map<String, Value>, values: Choices) -> anyhow::Result<Arc<Selection>> {
    let mut body = extra.clone();
    let preset = PRESETS
        .iter()
        .find(|p| p.id == values[PRESET])
        .ok_or_else(|| anyhow::anyhow!("invalid preset"))?;
    let kwargs = body
        .entry("chat_template_kwargs")
        .or_insert_with(|| json!({}));
    anyhow::ensure!(kwargs.is_object(), "invalid chat template options");
    kwargs["reasoning_effort"] = json!(preset.effort);
    body.insert("thinking_budget".into(), json!(preset.budget));
    // Halter encodes max_tokens from the resolved model, outside extra fields.
    body.remove("max_tokens");
    let provider = ChatProvider::new(
        &env::var("OMLX_BASE_URL")?,
        env::var("OMLX_API_KEY").ok(),
        body,
    )?;
    Ok(Arc::new(Selection {
        model: values["model"].clone(),
        provider,
        max_tokens: preset.max_tokens,
        values,
    }))
}

pub fn unique_options(options: &[InitialSessionConfigOption]) -> bool {
    let mut ids = std::collections::HashSet::new();
    options.iter().all(|entry| ids.insert(&entry.config_id))
}

impl Model {
    pub fn new(state: PathBuf, id: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !id.is_empty()
                && id.len() <= 128
                && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "invalid session id"
        );
        let extra: Map<String, Value> =
            serde_json::from_str(&env::var("OMLX_EXTRA_BODY").unwrap_or_else(|_| "{}".into()))?;
        let default = env::var("OMLX_MODEL")?;
        let mut models = vec![default.clone()];
        for name in env::var("OMLX_ALTERNATIVES")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
        {
            if !name.is_empty() && !models.iter().any(|x| x == name) {
                models.push(name.to_owned());
            }
        }
        let file = state.join(format!("{id}.controls.json"));
        let saved: Choices = if file.exists() {
            serde_json::from_slice(&std::fs::read(&file)?)?
        } else {
            // Sessions created before the reasoning controls stored only a model.
            std::fs::read_to_string(state.join(format!("{id}.model")))
                .ok()
                .map(|m| Choices::from([("model".into(), m)]))
                .unwrap_or_default()
        };
        let model = saved
            .get("model")
            .filter(|m| models.contains(m))
            .cloned()
            .unwrap_or(default);
        let values = Choices::from([
            ("model".into(), model),
            (PRESET.into(), restored_preset(&saved).id.into()),
        ]);
        let current = watch::channel(selection(&extra, values)?).0;
        Ok(Self {
            file,
            models,
            current,
            extra,
        })
    }
    pub fn subscribe(&self) -> watch::Receiver<Arc<Selection>> {
        self.current.subscribe()
    }
    pub fn config(&self) -> Vec<SessionConfigOption> {
        let current = self.current.borrow();
        let models = self
            .models
            .iter()
            .map(|m| SessionConfigSelectOption::new(m.clone(), m.clone()))
            .collect::<Vec<_>>();
        let presets = PRESETS
            .iter()
            .map(|p| {
                SessionConfigSelectOption::new(p.id, p.label).description(format!(
                    "{} effort · {} thinking tokens · {} total tokens",
                    p.effort, p.budget, p.max_tokens
                ))
            })
            .collect::<Vec<_>>();
        vec![
            SessionConfigOption::select("model", "Model", current.model.clone(), models)
                .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                PRESET,
                "Reasoning",
                current.values[PRESET].clone(),
                presets,
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        ]
    }

    fn accepts(&self, id: &str, value: &str) -> bool {
        match id {
            "model" => self.models.iter().any(|model| model == value),
            PRESET => PRESETS.iter().any(|preset| preset.id == value),
            _ => false,
        }
    }

    // Initial options are advisory. Apply supported choices together so
    // a failed save cannot leave a partially changed configuration.
    pub fn apply_initial(&self, options: Vec<InitialSessionConfigOption>) -> anyhow::Result<()> {
        let mut values = self.current.borrow().values.clone();
        for option in options {
            if let SessionConfigOptionValue::ValueId { value } = option.value {
                let id = option.config_id.to_string();
                let value = value.to_string();
                if self.accepts(&id, &value) {
                    values.insert(id, value);
                }
            }
        }
        if values != self.current.borrow().values {
            self.save(values)?;
        }
        Ok(())
    }

    pub fn set(&self, id: &SessionConfigId, value: &SessionConfigOptionValue) -> bool {
        let SessionConfigOptionValue::ValueId { value } = value else {
            return false;
        };
        let id = id.to_string();
        let value = value.to_string();
        if !self.accepts(&id, &value) {
            return false;
        }
        let mut values = self.current.borrow().values.clone();
        values.insert(id, value);
        self.save(values).is_ok()
    }

    fn save(&self, values: Choices) -> anyhow::Result<()> {
        let next = selection(&self.extra, values)?;
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec(&next.values)?)?;
        std::fs::rename(tmp, &self.file)?;
        self.current.send_replace(next);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_matching_legacy_pairs_and_defaults_otherwise() {
        for (effort, budget, expected) in [
            ("max", "8192", "extended"),
            ("max", "4096", "deep"),
            ("low", "512", "fast"),
            ("max", "2048", "balanced"),
        ] {
            let saved = Choices::from([
                ("reasoning_effort".into(), effort.into()),
                ("thinking_budget".into(), budget.into()),
            ]);
            assert_eq!(restored_preset(&saved).id, expected);
        }
    }
}
