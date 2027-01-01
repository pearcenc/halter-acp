use halter::prelude::HarnessConfig;
use std::env;

const THRESHOLD_ENV: &str = "HALTER_ACP_COMPACTION_THRESHOLD";
const TOOL_MODE_ENV: &str = "HALTER_ACP_TOOL_MODE";
const MIN_THRESHOLD: u64 = 32_768;
const DEFAULT_THRESHOLD: u64 = crate::CONTEXT_SIZE as u64 * 4 / 5;

pub struct RuntimeConfig {
    pub compaction_threshold: u64,
    pub inspect_only: bool,
}

impl RuntimeConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let threshold = env::var(THRESHOLD_ENV)
            .map(Some)
            .or_else(|error| match error {
                env::VarError::NotPresent => Ok(None),
                env::VarError::NotUnicode(_) => {
                    Err(anyhow::anyhow!("{THRESHOLD_ENV} must contain valid UTF-8"))
                }
            })?;
        let mode = env::var(TOOL_MODE_ENV)
            .map(Some)
            .or_else(|error| match error {
                env::VarError::NotPresent => Ok(None),
                env::VarError::NotUnicode(_) => {
                    Err(anyhow::anyhow!("{TOOL_MODE_ENV} must contain valid UTF-8"))
                }
            })?;
        Self::parse(threshold.as_deref(), mode.as_deref())
    }

    fn parse(threshold: Option<&str>, mode: Option<&str>) -> anyhow::Result<Self> {
        // Keep at least the same request headroom as Halter's normal default.
        let maximum = HarnessConfig::default()
            .context
            .resolve(Some(crate::CONTEXT_SIZE))?
            .compaction_threshold;
        let invalid = || {
            anyhow::anyhow!(
                "{THRESHOLD_ENV} must be an integer between {MIN_THRESHOLD} and {maximum}"
            )
        };
        let compaction_threshold = match threshold {
            Some(value) => value.parse::<u64>().map_err(|_| invalid())?,
            None => DEFAULT_THRESHOLD,
        };
        anyhow::ensure!(
            (MIN_THRESHOLD..=maximum).contains(&compaction_threshold),
            "{}",
            invalid()
        );
        let inspect_only = match mode {
            None | Some("coding") => false,
            Some("inspect") => true,
            Some(_) => anyhow::bail!("{TOOL_MODE_ENV} must be coding or inspect"),
        };
        Ok(Self {
            compaction_threshold,
            inspect_only,
        })
    }

    pub fn apply(&self, config: &mut HarnessConfig) {
        config.context.compaction_threshold = Some(self.compaction_threshold);
        config.tools.enabled = if self.inspect_only {
            vec!["read", "glob", "grep"]
        } else {
            vec!["read", "glob", "grep", "write", "edit", "shell"]
        }
        .into_iter()
        .map(String::from)
        .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_compact_at_eighty_percent_and_keep_coding_tools() {
        let settings = RuntimeConfig::parse(None, None).unwrap();
        let mut config = HarnessConfig::default();
        settings.apply(&mut config);
        assert_eq!(config.context.compaction_threshold, Some(209_715));
        assert!(config.tools.enabled.iter().any(|tool| tool == "shell"));
    }

    #[test]
    fn configured_inspection_has_no_mutating_or_shell_tools() {
        let settings = RuntimeConfig::parse(Some("196608"), Some("inspect")).unwrap();
        let mut config = HarnessConfig::default();
        settings.apply(&mut config);
        assert_eq!(config.context.compaction_threshold, Some(196_608));
        assert_eq!(config.tools.enabled, ["read", "glob", "grep"]);
    }

    #[test]
    fn invalid_settings_fail_without_echoing_the_value() {
        for value in [
            "",
            "0",
            "32767",
            "242145",
            "262144",
            "-1",
            "1.5",
            "private-value",
        ] {
            let error = RuntimeConfig::parse(Some(value), None)
                .err()
                .unwrap()
                .to_string();
            assert!(error.starts_with(THRESHOLD_ENV));
            assert!(!error.contains("private-value"));
        }
        assert!(RuntimeConfig::parse(None, Some("all")).is_err());
        for value in ["32768", "242144"] {
            assert!(RuntimeConfig::parse(Some(value), Some("coding")).is_ok());
        }
    }
}
