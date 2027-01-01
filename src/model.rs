use agent_client_protocol::v1::schema::*;
use halter_protocol::ReasoningEffort;
use halter_providers::{
    OpenAiProvider, Provider, ProviderTimeouts, ResiliencePolicy, ResponsesOptions,
};
use serde_json::{Map, Value, json};
use std::time::Duration;
use std::{env, path::PathBuf, sync::Arc};
use tokio::sync::watch;

const PRESET: &str = "reasoning_preset";
const STREAM_IDLE_ENV: &str = "OMLX_STREAM_IDLE_SECS";
const DEFAULT_STREAM_IDLE_SECS: u64 = 180;
const MAX_STREAM_IDLE_SECS: u64 = 3600;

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

fn model_label(id: &str) -> &str {
    match id {
        "NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp" => "Mistral 5 Nano 95B/A7B · ablated · oQ4e",
        "Qwen4-35B-A3B-6bit" => "Qwen4 35B/A3B · 6bit",
        "Qwen4-35B-A3B-abliterated-MLX-43GB" => "Qwen4 35B/A3B · ablated · 43GB",
        _ => id,
    }
}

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
    pub provider: OpenAiProvider,
    pub effort: ReasoningEffort,
    pub max_tokens: u32,
    values: Choices,
}

pub struct Model {
    models: Vec<String>,
    current: watch::Sender<Arc<Selection>>,
    file: PathBuf,
    extra: Map<String, Value>,
}

// Halter appends /v1/responses. Accept the existing versioned oMLX URL.
fn responses_root(base: &str) -> anyhow::Result<&str> {
    let base = base.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    let url = url::Url::parse(root)?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    anyhow::ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "expected an HTTPS oMLX endpoint or HTTP loopback"
    );
    Ok(root)
}

fn extensions(mut body: Map<String, Value>, preset: &Preset) -> anyhow::Result<Map<String, Value>> {
    // An explicit template effort takes precedence over reasoning.effort
    // in oMLX. Remove it so the selected preset is authoritative.
    if let Some(kwargs) = body.get_mut("chat_template_kwargs") {
        let kwargs = kwargs
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("invalid chat template options"))?;
        kwargs.remove("reasoning_effort");
    }
    body.insert("thinking_budget".into(), json!(preset.budget));
    for field in ["reasoning_effort", "max_tokens", "max_output_tokens"] {
        body.remove(field);
    }
    Ok(body)
}

fn selection(extra: &Map<String, Value>, values: Choices) -> anyhow::Result<Arc<Selection>> {
    let preset = PRESETS
        .iter()
        .find(|p| p.id == values[PRESET])
        .ok_or_else(|| anyhow::anyhow!("invalid preset"))?;
    let base = env::var("OMLX_BASE_URL")?;
    let provider = OpenAiProvider::new_with_headers_and_resilience(
        env::var("OMLX_API_KEY").unwrap_or_default(),
        responses_root(&base)?,
        &[],
        None,
        ResponsesOptions::default(),
        local_resilience_policy()?,
        Arc::new(crate::diagnostics::TimeoutOrigin),
    )?
    .with_extra_body(extensions(extra.clone(), preset)?)?;
    Ok(Arc::new(Selection {
        model: values["model"].clone(),
        provider,
        effort: serde_json::from_value(preset.effort.into())?,
        max_tokens: preset.max_tokens,
        values,
    }))
}

fn local_resilience_policy() -> anyhow::Result<ResiliencePolicy> {
    let configured = match env::var(STREAM_IDLE_ENV) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    resilience_policy(configured.as_deref())
}

fn resilience_policy(configured_stream_idle: Option<&str>) -> anyhow::Result<ResiliencePolicy> {
    let seconds = match configured_stream_idle {
        Some(value) => value.parse::<u64>().map_err(|_| {
            anyhow::anyhow!(
                "{STREAM_IDLE_ENV} must be an integer between 1 and {MAX_STREAM_IDLE_SECS}"
            )
        })?,
        None => DEFAULT_STREAM_IDLE_SECS,
    };
    anyhow::ensure!(
        (1..=MAX_STREAM_IDLE_SECS).contains(&seconds),
        "{STREAM_IDLE_ENV} must be between 1 and {MAX_STREAM_IDLE_SECS} seconds"
    );
    Ok(ResiliencePolicy {
        timeouts: ProviderTimeouts {
            stream_idle: Duration::from_secs(seconds),
            ..ProviderTimeouts::default()
        },
        ..ResiliencePolicy::default()
    })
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
    pub fn provider_timeouts(&self) -> Option<ProviderTimeouts> {
        self.current
            .borrow()
            .provider
            .resilience_policy()
            .map(|policy| policy.timeouts)
    }
    pub fn config(&self) -> Vec<SessionConfigOption> {
        let current = self.current.borrow();
        let models = self
            .models
            .iter()
            .map(|m| SessionConfigSelectOption::new(m.clone(), model_label(m)))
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
    fn responses_url_keeps_proxy_prefix_and_strips_one_version() {
        for (base, root) in [
            ("https://host/proxy/v1/", "https://host/proxy"),
            ("http://localhost:8000/v1", "http://localhost:8000"),
            ("http://[::1]:8000", "http://[::1]:8000"),
        ] {
            assert_eq!(responses_root(base).unwrap(), root);
        }
        for base in [
            "http://example.com/v1",
            "https://user@host/v1",
            "https://host/v1?query",
            "https://host/v1#fragment",
        ] {
            assert!(responses_root(base).is_err(), "{base}");
        }
    }

    #[test]
    fn invalid_template_options_fail_before_starting_a_session() {
        let body = [("chat_template_kwargs".into(), json!(false))]
            .into_iter()
            .collect();
        assert!(extensions(body, &BALANCED).is_err());
    }

    #[test]
    fn local_provider_uses_a_longer_stream_idle_default() {
        let policy = resilience_policy(None).unwrap();
        assert_eq!(
            policy.timeouts.stream_idle,
            Duration::from_secs(DEFAULT_STREAM_IDLE_SECS)
        );
        assert_eq!(policy.timeouts.request, ProviderTimeouts::default().request);
    }

    #[test]
    fn local_provider_accepts_a_configured_stream_idle_timeout() {
        let policy = resilience_policy(Some("240")).unwrap();
        assert_eq!(policy.timeouts.stream_idle, Duration::from_secs(240));
    }

    #[test]
    fn local_provider_rejects_invalid_stream_idle_timeouts() {
        for value in ["", "0", "3601", "not-a-number"] {
            let error = resilience_policy(Some(value)).unwrap_err();
            assert!(error.to_string().contains(STREAM_IDLE_ENV));
        }
    }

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
