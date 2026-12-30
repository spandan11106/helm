//! Loading and validation of `helm.toml`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    pub limits: Limits,
    pub roles: Roles,
    pub checks: Checks,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Limits {
    pub max_rounds: u32,
    pub max_usd: f64,
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
}

fn default_max_depth() -> u32 {
    2
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Roles {
    pub main: Role,
    pub planner: Role,
    pub implementer: Role,
    pub reviewer: Role,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Role {
    pub model: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Checks {
    pub commands: Vec<String>,
}

impl Role {
    /// Split at the FIRST '/' into (provider_id, model_id).
    /// Errors if '/' is missing, or either side is empty/whitespace.
    pub fn split_model(&self) -> Result<(String, String)> {
        let Some((provider, model)) = self.model.split_once('/') else {
            bail!(
                "model {:?} must be of the form \"provider/model\"",
                self.model
            );
        };
        if provider.trim().is_empty() || model.trim().is_empty() {
            bail!("model {:?} has an empty provider or model id", self.model);
        }
        Ok((provider.to_string(), model.to_string()))
    }
}

impl Config {
    /// Read + parse + validate.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let config: Config = toml::from_str(&text)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("invalid config {}", path.display()))?;
        Ok(config)
    }

    /// Validate limits, role models and checks.
    pub fn validate(&self) -> Result<()> {
        if self.limits.max_rounds == 0 {
            bail!("limits.max_rounds must be > 0");
        }
        if !self.limits.max_usd.is_finite() || self.limits.max_usd <= 0.0 {
            bail!("limits.max_usd must be finite and > 0");
        }
        self.roles.main.split_model()?;
        self.roles.planner.split_model()?;
        self.roles.implementer.split_model()?;
        self.roles.reviewer.split_model()?;
        if self.checks.commands.is_empty() {
            bail!("checks.commands must not be empty");
        }
        for (i, cmd) in self.checks.commands.iter().enumerate() {
            if cmd.trim().is_empty() {
                bail!("checks.commands[{i}] is blank");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const VALID: &str = r#"
[limits]
max_rounds = 3
max_usd = 2.0
max_depth = 2

[roles.main]
model = "deepseek/deepseek-v4-pro"

[roles.planner]
model = "deepseek/deepseek-v4-pro"

[roles.implementer]
model = "deepseek/deepseek-flash"

[roles.reviewer]
model = "deepseek/deepseek-v4-pro"

[checks]
commands = ["cargo build", "cargo test"]
"#;

    fn write_temp(contents: &str) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().expect("temp file");
        f.write_all(contents.as_bytes()).expect("write");
        f
    }

    #[test]
    fn parses_and_validates_valid_config() {
        let f = write_temp(VALID);
        let cfg = Config::load(f.path()).expect("valid config loads");
        assert_eq!(cfg.limits.max_rounds, 3);
        assert_eq!(cfg.limits.max_usd, 2.0);
        assert_eq!(cfg.limits.max_depth, 2);
        assert_eq!(cfg.checks.commands.len(), 2);
        let (p, m) = cfg.roles.implementer.split_model().expect("split");
        assert_eq!((p.as_str(), m.as_str()), ("deepseek", "deepseek-flash"));
    }

    #[test]
    fn max_depth_defaults_when_omitted() {
        let without_depth = VALID.replace("max_depth = 2\n", "");
        let cfg: Config = toml::from_str(&without_depth).expect("parse");
        assert_eq!(cfg.limits.max_depth, 2);
    }

    #[test]
    fn missing_slash_in_model_fails() {
        let cfg: Config = toml::from_str(VALID).expect("parse");
        let mut bad = cfg.clone();
        bad.roles.reviewer.model = "no-slash".into();
        assert!(bad.validate().is_err());
        assert!(bad.roles.implementer.clone().split_model().is_ok());
    }

    #[test]
    fn empty_or_blank_side_fails_split() {
        let mut role = Role {
            model: "/model".into(),
        };
        assert!(role.split_model().is_err());
        role.model = "provider/".into();
        assert!(role.split_model().is_err());
        role.model = "provider/   ".into();
        assert!(role.split_model().is_err());
        role.model = "provider/model".into();
        assert!(role.split_model().is_ok());
    }

    #[test]
    fn empty_commands_fails() {
        let cfg: Config = toml::from_str(VALID).expect("parse");
        let mut bad = cfg;
        bad.checks.commands.clear();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn blank_command_fails() {
        let cfg: Config = toml::from_str(VALID).expect("parse");
        let mut bad = cfg;
        bad.checks.commands = vec!["cargo build".into(), "  ".into()];
        assert!(bad.validate().is_err());
    }

    #[test]
    fn zero_max_rounds_fails() {
        let cfg: Config = toml::from_str(VALID).expect("parse");
        let mut bad = cfg;
        bad.limits.max_rounds = 0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn non_positive_max_usd_fails() {
        let cfg: Config = toml::from_str(VALID).expect("parse");
        let mut bad = cfg.clone();
        bad.limits.max_usd = 0.0;
        assert!(bad.validate().is_err());
        bad.limits.max_usd = -1.0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn load_reports_path_on_missing_file() {
        let err = Config::load(Path::new("/nonexistent/helm.toml")).unwrap_err();
        assert!(err.to_string().contains("helm.toml"));
    }
}
