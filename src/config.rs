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
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    #[serde(default = "default_max_teams")]
    pub max_teams: u32,
    #[serde(default = "default_max_parallel_turns")]
    pub max_parallel_turns: u32,
    #[serde(default = "default_turn_timeout_secs")]
    pub turn_timeout_secs: u64,
    #[serde(default = "default_escalate_after_failed_rounds")]
    pub escalate_after_failed_rounds: u32,
    #[serde(default = "default_fast_path")]
    pub fast_path: bool,
    #[serde(default = "default_fast_path_max_files")]
    pub fast_path_max_files: u32,
    #[serde(default = "default_fast_path_max_changed_lines")]
    pub fast_path_max_changed_lines: u32,
}

fn default_max_depth() -> u32 {
    2
}

fn default_max_teams() -> u32 {
    12
}

fn default_max_parallel_turns() -> u32 {
    4
}

fn default_turn_timeout_secs() -> u64 {
    900
}

fn default_escalate_after_failed_rounds() -> u32 {
    1
}

fn default_fast_path() -> bool {
    true
}

fn default_fast_path_max_files() -> u32 {
    5
}

fn default_fast_path_max_changed_lines() -> u32 {
    250
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Roles {
    pub main: Role,
    pub planner: Role,
    pub implementer: Role,
    pub reviewer: Role,
    /// Optional cheap recovery agent used before escalating a frozen team to main.
    /// Falls back to the planner role's model when omitted.
    #[serde(default)]
    pub triage: Option<Role>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Role {
    pub model: String,
    /// Stronger model used once `limits.escalate_after_failed_rounds` is reached.
    #[serde(default)]
    pub escalation_model: Option<String>,
    /// OpenCode agent step limit (`steps`); role-specific defaults are used when absent.
    #[serde(default)]
    pub steps: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Checks {
    pub commands: Vec<String>,
}

impl Role {
    /// Split at the FIRST '/' into (provider_id, model_id).
    /// Errors if '/' is missing, or either side is empty/whitespace.
    pub fn split_model(&self) -> Result<(String, String)> {
        split_model_str(&self.model)
    }

    pub fn split_escalation_model(&self) -> Result<Option<(String, String)>> {
        self.escalation_model
            .as_deref()
            .map(split_model_str)
            .transpose()
    }
}

impl Roles {
    pub fn triage_role(&self) -> &Role {
        self.triage.as_ref().unwrap_or(&self.planner)
    }
}

fn split_model_str(model: &str) -> Result<(String, String)> {
    let Some((provider, model_id)) = model.split_once('/') else {
        bail!("model {model:?} must be of the form \"provider/model\"");
    };
    if provider.trim().is_empty() || model_id.trim().is_empty() {
        bail!("model {model:?} has an empty provider or model id");
    }
    Ok((provider.to_string(), model_id.to_string()))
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

    /// Validate limits, role models, escalation models, steps and checks.
    pub fn validate(&self) -> Result<()> {
        if self.limits.max_rounds == 0 {
            bail!("limits.max_rounds must be > 0");
        }
        if self.limits.max_teams == 0 {
            bail!("limits.max_teams must be > 0");
        }
        if self.limits.max_parallel_turns == 0 {
            bail!("limits.max_parallel_turns must be > 0");
        }
        if self.limits.turn_timeout_secs == 0 {
            bail!("limits.turn_timeout_secs must be > 0");
        }
        if self.limits.escalate_after_failed_rounds == 0 {
            bail!("limits.escalate_after_failed_rounds must be > 0");
        }
        if self.limits.fast_path_max_files == 0 {
            bail!("limits.fast_path_max_files must be > 0");
        }
        if self.limits.fast_path_max_changed_lines == 0 {
            bail!("limits.fast_path_max_changed_lines must be > 0");
        }
        let mut roles = vec![
            &self.roles.main,
            &self.roles.planner,
            &self.roles.implementer,
            &self.roles.reviewer,
        ];
        if let Some(triage) = &self.roles.triage {
            roles.push(triage);
        }
        for role in roles {
            role.split_model()?;
            role.split_escalation_model()?;
            if matches!(role.steps, Some(0)) {
                bail!("role steps must be > 0 when set");
            }
        }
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
max_teams = 12
max_parallel_turns = 4
turn_timeout_secs = 900
escalate_after_failed_rounds = 1
fast_path = true
fast_path_max_files = 5
fast_path_max_changed_lines = 250

[roles.main]
model = "deepseek/deepseek-v4-pro"

[roles.planner]
model = "deepseek/deepseek-v4-pro"

[roles.implementer]
model = "deepseek/deepseek-flash"
escalation_model = "deepseek/deepseek-v4-pro"
steps = 30

[roles.reviewer]
model = "deepseek/deepseek-v4-pro"

[roles.triage]
model = "deepseek/deepseek-flash"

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
        assert_eq!(cfg.limits.max_depth, 2);
        assert_eq!(cfg.limits.max_teams, 12);
        assert_eq!(cfg.limits.max_parallel_turns, 4);
        assert_eq!(cfg.limits.turn_timeout_secs, 900);
        assert_eq!(cfg.limits.escalate_after_failed_rounds, 1);
        assert!(cfg.limits.fast_path);
        assert!(cfg.limits.fast_path);
        assert_eq!(cfg.limits.fast_path_max_files, 5);
        assert_eq!(cfg.limits.fast_path_max_changed_lines, 250);
        assert_eq!(cfg.checks.commands.len(), 2);
        let (p, m) = cfg.roles.implementer.split_model().expect("split");
        assert_eq!((p.as_str(), m.as_str()), ("deepseek", "deepseek-flash"));
        assert_eq!(cfg.roles.implementer.steps, Some(30));
        assert!(
            cfg.roles
                .implementer
                .split_escalation_model()
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn limits_default_when_omitted() {
        let minimal = r#"
[limits]
max_rounds = 3
[roles.main]
model = "a/b"
[roles.planner]
model = "a/b"
[roles.implementer]
model = "a/b"
[roles.reviewer]
model = "a/b"
[checks]
commands = ["true"]
"#;
        let cfg: Config = toml::from_str(minimal).expect("parse");
        cfg.validate().expect("valid");
        assert_eq!(cfg.limits.max_depth, 2);
        assert_eq!(cfg.limits.max_teams, 12);
        assert_eq!(cfg.limits.max_parallel_turns, 4);
        assert_eq!(cfg.limits.turn_timeout_secs, 900);
        assert_eq!(cfg.limits.escalate_after_failed_rounds, 1);
        assert_eq!(cfg.limits.fast_path_max_files, 5);
        assert_eq!(cfg.limits.fast_path_max_changed_lines, 250);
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
    fn invalid_escalation_model_fails() {
        let cfg: Config = toml::from_str(VALID).expect("parse");
        let mut bad = cfg;
        bad.roles.implementer.escalation_model = Some("broken".into());
        assert!(bad.validate().is_err());
    }

    #[test]
    fn empty_or_blank_side_fails_split() {
        let mut role = Role {
            model: "/model".into(),
            escalation_model: None,
            steps: None,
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
    fn zero_limits_fail() {
        let cfg: Config = toml::from_str(VALID).expect("parse");
        let mut bad = cfg.clone();
        bad.limits.max_rounds = 0;
        assert!(bad.validate().is_err());
        let mut bad = cfg.clone();
        bad.limits.max_teams = 0;
        assert!(bad.validate().is_err());
        let mut bad = cfg.clone();
        bad.limits.max_parallel_turns = 0;
        assert!(bad.validate().is_err());
        let mut bad = cfg.clone();
        bad.limits.turn_timeout_secs = 0;
        assert!(bad.validate().is_err());
        let mut bad = cfg;
        bad.limits.escalate_after_failed_rounds = 0;
        assert!(bad.validate().is_err());
        let mut bad = toml::from_str::<Config>(VALID).expect("parse");
        bad.limits.fast_path_max_files = 0;
        assert!(bad.validate().is_err());
        let mut bad = toml::from_str::<Config>(VALID).expect("parse");
        bad.limits.fast_path_max_changed_lines = 0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn load_reports_path_on_missing_file() {
        let err = Config::load(Path::new("/nonexistent/helm.toml")).unwrap_err();
        assert!(err.to_string().contains("helm.toml"));
    }
}
