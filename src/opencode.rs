use crate::config::{Config, Role};
use crate::handoff;
use anyhow::{Context, Result, bail};
use reqwest::{Client, RequestBuilder};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};
use tokio::process::{Child, Command};
use tokio::time::sleep;

pub const SUPPORTED_OPENCODE_VERSION: &str = "2.2.1";
pub const MAIN_AGENT: &str = "helm-main";
pub const PLANNER_AGENT: &str = "helm-planner";
pub const IMPLEMENTER_AGENT: &str = "helm-implementer";
pub const REVIEWER_AGENT: &str = "helm-reviewer";
pub const TRIAGE_AGENT: &str = "helm-triage";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRole {
    Main,
    Planner,
    Implementer,
    Reviewer,
    Triage,
}

impl AgentRole {
    pub fn agent_id(self) -> &'static str {
        match self {
            AgentRole::Main => MAIN_AGENT,
            AgentRole::Planner => PLANNER_AGENT,
            AgentRole::Implementer => IMPLEMENTER_AGENT,
            AgentRole::Reviewer => REVIEWER_AGENT,
            AgentRole::Triage => TRIAGE_AGENT,
        }
    }

    fn role_config(self, cfg: &Config) -> &Role {
        match self {
            AgentRole::Main => &cfg.roles.main,
            AgentRole::Planner => &cfg.roles.planner,
            AgentRole::Implementer => &cfg.roles.implementer,
            AgentRole::Reviewer => &cfg.roles.reviewer,
            AgentRole::Triage => cfg.roles.triage_role(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.cost_usd += other.cost_usd;
    }
}

pub struct Opencode {
    client: Client,
    base: String,
    password: String,
    cfg: Config,
    _child: StdMutex<Child>,
}

impl Opencode {
    /// Start a private OpenCode server for one run and wait until it is ready.
    pub async fn start(worktree: &Path, run_dir: &Path, cfg: &Config) -> Result<Self> {
        let log_dir = run_dir.join("logs");
        fs::create_dir_all(&log_dir)
            .with_context(|| format!("failed to create {}", log_dir.display()))?;
        let log_path = log_dir.join("opencode.log");
        let log = File::create(&log_path)
            .with_context(|| format!("failed to create {}", log_path.display()))?;
        let stdout = log
            .try_clone()
            .context("failed to clone OpenCode log handle")?;

        let password = random_hex(24)?;
        let config_path = run_dir.join("opencode.json");
        let generated = generated_config(cfg)?;
        let mut config_text = serde_json::to_string_pretty(&generated)?;
        config_text.push('\n');
        fs::write(&config_path, config_text)
            .with_context(|| format!("failed to write {}", config_path.display()))?;

        let bin = std::env::var("HELM_OPENCODE_BIN").unwrap_or_else(|_| "opencode".to_string());
        let mut command = Command::new(&bin);
        command
            .arg("serve")
            .arg("--hostname")
            .arg("127.0.0.1")
            .arg("--port")
            .arg("0")
            .current_dir(worktree)
            .env("OPENCODE_SERVER_PASSWORD", &password)
            .env("OPENCODE_CONFIG", &config_path)
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(log))
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .with_context(|| format!("failed to start `{bin} serve`"))?;

        let deadline = Instant::now() + Duration::from_secs(20);
        let base = loop {
            let text = read_log_text(&log_path);
            if let Some(url) = text.lines().find_map(parse_server_url_line) {
                break url;
            }
            if let Some(status) = child.try_wait()? {
                bail!(
                    "OpenCode server exited before becoming ready ({status}):\n{}",
                    tail(&text, 2000)
                );
            }
            if Instant::now() >= deadline {
                let _ = child.start_kill();
                bail!(
                    "timed out waiting for OpenCode server to start. Log:\n{}",
                    tail(&text, 2000)
                );
            }
            sleep(Duration::from_millis(50)).await;
        };

        let client = Client::builder()
            .build()
            .context("failed to build HTTP client")?;

        let oc = Opencode {
            client,
            base,
            password,
            cfg: cfg.clone(),
            _child: StdMutex::new(child),
        };

        let info_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match oc.server_info().await {
                Ok(info) => {
                    if info.version != SUPPORTED_OPENCODE_VERSION {
                        bail!(
                            "unsupported OpenCode version {} (Helm requires {}). Set HELM_OPENCODE_BIN to a {} binary.",
                            info.version,
                            SUPPORTED_OPENCODE_VERSION,
                            SUPPORTED_OPENCODE_VERSION
                        );
                    }
                    break;
                }
                Err(err) if Instant::now() < info_deadline => {
                    let _ = err;
                    sleep(Duration::from_millis(100)).await;
                }
                Err(err) => return Err(err).context("OpenCode server did not become healthy"),
            }
        }

        Ok(oc)
    }

    async fn server_info(&self) -> Result<ServerInfo> {
        let req = self.client.get(format!("{}/api/info", self.base));
        let resp = self.send(req, "GET /api/info").await?;
        resp.json()
            .await
            .context("failed to parse OpenCode /api/info response")
    }

    fn auth(&self, req: RequestBuilder) -> RequestBuilder {
        req.basic_auth("opencode", Some(self.password.as_str()))
    }

    async fn send(&self, req: RequestBuilder, what: &str) -> Result<reqwest::Response> {
        let resp = self
            .auth(req)
            .send()
            .await
            .with_context(|| format!("{what} request failed"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!(
                "OpenCode {what} failed with HTTP {status}: {}",
                excerpt(&body, 2000)
            );
        }
        Ok(resp)
    }

    pub async fn new_session(&self, role: AgentRole, directory: &Path) -> Result<String> {
        self.new_session_with_model(role, directory, None).await
    }

    pub async fn new_session_with_model(
        &self,
        role: AgentRole,
        directory: &Path,
        model_override: Option<&str>,
    ) -> Result<String> {
        let model = model_override.unwrap_or(&role.role_config(&self.cfg).model);
        let (provider_id, model_id) = split_model(model)?;
        let body = serde_json::json!({
            "agent": role.agent_id(),
            "model": {
                "providerID": provider_id,
                "id": model_id,
            },
            "location": {
                "directory": directory,
            },
        });
        let req = self
            .client
            .post(format!("{}/api/session", self.base))
            .json(&body);
        let resp = self.send(req, "POST /api/session").await?;
        let created: SessionCreateResponse = resp
            .json()
            .await
            .context("failed to parse OpenCode create-session response")?;
        Ok(created.data.id)
    }

    /// Switch the model used by subsequent turns in an existing session.
    pub async fn switch_model(&self, session: &str, model: &str) -> Result<()> {
        let (provider_id, model_id) = split_model(model)?;
        let body = serde_json::json!({
            "model": {
                "providerID": provider_id,
                "id": model_id,
            }
        });
        let req = self
            .client
            .post(format!("{}/api/session/{}/model", self.base, session))
            .json(&body);
        self.send(req, "POST /api/session/{id}/model").await?;
        Ok(())
    }

    /// Abort active execution in a session.
    pub async fn interrupt(&self, session: &str) -> Result<()> {
        let req = self
            .client
            .post(format!("{}/api/session/{}/interrupt", self.base, session));
        self.send(req, "POST /api/session/{id}/interrupt").await?;
        Ok(())
    }

    async fn list_messages(&self, session: &str) -> Result<Vec<Message>> {
        let mut messages = Vec::new();
        let mut cursor: Option<String> = None;
        let url = format!("{}/api/session/{}/message", self.base, session);

        loop {
            let mut req = self.client.get(&url);
            req = match &cursor {
                Some(cursor) => req.query(&[("limit", "200"), ("cursor", cursor.as_str())]),
                None => req.query(&[("order", "asc"), ("limit", "200")]),
            };
            let resp = self.send(req, "GET /api/session/{id}/message").await?;
            let page: MessagesResponse = resp
                .json()
                .await
                .context("failed to parse OpenCode message list")?;
            messages.extend(page.data);
            match page.cursor.and_then(|c| c.next) {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }

        Ok(messages)
    }

    /// Send one prompt to a session, wait for idle, and parse the JSON handoff from the reply.
    pub async fn turn<T: DeserializeOwned>(
        &self,
        session: &str,
        prompt: &str,
    ) -> Result<(T, Usage)> {
        let timeout_secs = self.cfg.limits.turn_timeout_secs.max(1);
        match tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            self.turn_inner::<T>(session, prompt),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                let _ = self.interrupt(session).await;
                bail!("OpenCode turn timed out for session {session} after {timeout_secs}s")
            }
        }
    }

    async fn turn_inner<T: DeserializeOwned>(
        &self,
        session: &str,
        prompt: &str,
    ) -> Result<(T, Usage)> {
        let before = self.message_ids(session).await?;
        let after = self.prompt_and_wait(session, prompt, &before).await?;
        let (text, mut usage) = collect_turn_reply(session, &before, &after)?;

        match handoff::parse_json::<T>(&text) {
            Ok(parsed) => Ok((parsed, usage)),
            Err(first_err) => {
                // One cheap repair turn, reusing the same session/system schema.
                let repair_before: HashSet<String> = after.iter().map(|m| m.id.clone()).collect();
                let repair_prompt = "Your previous reply did not contain a valid JSON object for the required handoff. Reply with ONLY the JSON object required by your instructions, with no markdown or prose.";
                let repair_after = self
                    .prompt_and_wait(session, repair_prompt, &repair_before)
                    .await?;
                let (text2, usage2) = collect_turn_reply(session, &repair_before, &repair_after)?;
                usage.add(&usage2);
                let parsed = handoff::parse_json::<T>(&text2).with_context(|| {
                    format!(
                        "failed to parse handoff JSON after one repair attempt (first error: {first_err}): {}",
                        excerpt(&text2, 1000)
                    )
                })?;
                Ok((parsed, usage))
            }
        }
    }

    async fn message_ids(&self, session: &str) -> Result<HashSet<String>> {
        Ok(self
            .list_messages(session)
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect())
    }

    async fn prompt_and_wait(
        &self,
        session: &str,
        prompt: &str,
        before: &HashSet<String>,
    ) -> Result<Vec<Message>> {
        let body = serde_json::json!({ "text": prompt });
        let req = self
            .client
            .post(format!("{}/api/session/{}/prompt", self.base, session))
            .json(&body);
        self.send(req, "POST /api/session/{id}/prompt").await?;

        let wait_req = || {
            self.client.post(format!(
                "{}/api/experimental/session/{}/wait",
                self.base, session
            ))
        };

        // Normally `wait` blocks until the turn is done. Re-check briefly in case a
        // prompt was enqueued just before the session transitioned to busy.
        let mut after = Vec::new();
        for attempt in 0..3 {
            self.send(wait_req(), "POST /api/experimental/session/{id}/wait")
                .await?;
            after = self.list_messages(session).await?;
            let has_new_assistant = after
                .iter()
                .any(|m| m.kind == "assistant" && !before.contains(&m.id));
            if has_new_assistant {
                break;
            }
            if attempt < 2 {
                sleep(Duration::from_millis(200)).await;
            }
        }
        Ok(after)
    }
}

#[derive(Debug, Deserialize)]
struct ServerInfo {
    #[serde(default)]
    version: String,
}

#[derive(Debug, Deserialize)]
struct SessionCreateResponse {
    data: SessionCreateData,
}

#[derive(Debug, Deserialize)]
struct SessionCreateData {
    id: String,
}

#[derive(Debug, Deserialize)]
struct MessagesResponse {
    #[serde(default)]
    data: Vec<Message>,
    #[serde(default)]
    cursor: Option<MessagesCursor>,
}

#[derive(Debug, Deserialize)]
struct MessagesCursor {
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Message {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    content: Option<Vec<ContentPart>>,
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    tokens: Option<TokenUsage>,
    #[serde(default)]
    error: Option<SessionError>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ContentPart {
    Text {
        text: String,
    },
    Reasoning {
        #[allow(dead_code)]
        text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize, Default)]
struct TokenUsage {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    reasoning: u64,
    #[serde(default)]
    cache: CacheUsage,
}

#[derive(Debug, Deserialize, Default)]
struct CacheUsage {
    #[serde(default)]
    read: u64,
    #[serde(default)]
    write: u64,
}

#[derive(Debug, Deserialize)]
struct SessionError {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    message: String,
}

#[cfg(test)]
fn collect_turn_result<T: DeserializeOwned>(
    session: &str,
    before: &HashSet<String>,
    after: &[Message],
) -> Result<(T, Usage)> {
    let (text, usage) = collect_turn_reply(session, before, after)?;
    let parsed = handoff::parse_json::<T>(&text).with_context(|| {
        format!(
            "failed to parse handoff JSON from OpenCode reply: {}",
            excerpt(&text, 1000)
        )
    })?;
    Ok((parsed, usage))
}

fn collect_turn_reply(
    session: &str,
    before: &HashSet<String>,
    after: &[Message],
) -> Result<(String, Usage)> {
    let assistants: Vec<&Message> = after
        .iter()
        .filter(|m| m.kind == "assistant" && !before.contains(&m.id))
        .collect();

    if assistants.is_empty() {
        bail!("OpenCode turn for session {session} produced no assistant message");
    }

    let mut usage = Usage::default();
    for message in &assistants {
        if let Some(err) = &message.error {
            bail!(
                "OpenCode assistant error in session {session}: {}{}",
                err.message,
                if err.kind.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", err.kind)
                }
            );
        }
        if let Some(tokens) = &message.tokens {
            usage.input_tokens += tokens.input;
            usage.output_tokens += tokens.output;
            usage.reasoning_tokens += tokens.reasoning;
            usage.cache_read_tokens += tokens.cache.read;
            usage.cache_write_tokens += tokens.cache.write;
        }
        usage.cost_usd += message.cost.unwrap_or(0.0);
    }

    let text = assistants
        .iter()
        .rev()
        .find_map(|message| {
            let parts = message.content.as_deref().unwrap_or(&[]);
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            if texts.is_empty() {
                None
            } else {
                Some(texts.join("\n"))
            }
        })
        .with_context(|| format!("OpenCode reply in session {session} contained no text"))?;

    Ok((text, usage))
}

fn generated_config(cfg: &Config) -> Result<serde_json::Value> {
    // Validate model strings early, before OpenCode ever sees the config.
    for role in [
        &cfg.roles.main,
        &cfg.roles.planner,
        &cfg.roles.implementer,
        &cfg.roles.reviewer,
    ] {
        role.split_model()?;
        role.split_escalation_model()?;
    }
    if let Some(triage) = &cfg.roles.triage {
        triage.split_model()?;
        triage.split_escalation_model()?;
    }

    let read_only_permissions = serde_json::json!([
        {"action": "*", "resource": "*", "effect": "deny"},
        {"action": "read", "resource": "*", "effect": "allow"},
        {"action": "grep", "resource": "*", "effect": "allow"},
        {"action": "glob", "resource": "*", "effect": "allow"},
        {"action": "list", "resource": "*", "effect": "allow"},
        {"action": "read", "resource": "*.env", "effect": "deny"},
        {"action": "read", "resource": "*.env.*", "effect": "deny"},
        {"action": "read", "resource": "*.env.example", "effect": "allow"}
    ]);

    let main = serde_json::json!({
        "model": cfg.roles.main.model,
        "system": handoff::main_system_prompt()?,
        "description": "Helm main agent. Splits the user task into sub-teams and returns a JSON handoff.",
        "mode": "primary",
        "hidden": true,
        "steps": steps_for(AgentRole::Main, cfg),
        "permissions": read_only_permissions,
    });
    let planner = serde_json::json!({
        "model": cfg.roles.planner.model,
        "system": handoff::planner_system_prompt()?,
        "description": "Helm planner agent. Plans one sub-team's task and returns a JSON handoff.",
        "mode": "primary",
        "hidden": true,
        "steps": steps_for(AgentRole::Planner, cfg),
        "permissions": read_only_permissions,
    });
    let implementer = serde_json::json!({
        "model": cfg.roles.implementer.model,
        "system": handoff::implementer_system_prompt()?,
        "description": "Helm implementer agent. Makes the requested changes and returns a JSON handoff.",
        "mode": "primary",
        "hidden": true,
        "steps": steps_for(AgentRole::Implementer, cfg),
        "permissions": [
            {"action": "*", "resource": "*", "effect": "allow"},
            {"action": "question", "resource": "*", "effect": "deny"},
            {"action": "subagent", "resource": "*", "effect": "deny"},
            {"action": "browser", "resource": "*", "effect": "deny"},
            {"action": "webfetch", "resource": "*", "effect": "deny"},
            {"action": "websearch", "resource": "*", "effect": "deny"},
            {"action": "external_directory", "resource": "*", "effect": "deny"},
            {"action": "skill", "resource": "*", "effect": "deny"},
            {"action": "todowrite", "resource": "*", "effect": "deny"},
            {"action": "read", "resource": "*.env", "effect": "deny"},
            {"action": "read", "resource": "*.env.*", "effect": "deny"},
            {"action": "read", "resource": "*.env.example", "effect": "allow"}
        ]
    });
    let reviewer = serde_json::json!({
        "model": cfg.roles.reviewer.model,
        "system": handoff::reviewer_system_prompt()?,
        "description": "Helm reviewer agent. Reviews changes read-only and returns a JSON handoff.",
        "mode": "primary",
        "hidden": true,
        "steps": steps_for(AgentRole::Reviewer, cfg),
        "permissions": read_only_permissions,
    });
    let triage = serde_json::json!({
        "model": cfg.roles.triage_role().model,
        "system": handoff::triage_system_prompt()?,
        "description": "Helm triage agent. Makes one cheap rescue attempt for a frozen sub-team.",
        "mode": "primary",
        "hidden": true,
        "steps": steps_for(AgentRole::Triage, cfg),
        "permissions": [
            {"action": "*", "resource": "*", "effect": "allow"},
            {"action": "question", "resource": "*", "effect": "deny"},
            {"action": "subagent", "resource": "*", "effect": "deny"},
            {"action": "browser", "resource": "*", "effect": "deny"},
            {"action": "webfetch", "resource": "*", "effect": "deny"},
            {"action": "websearch", "resource": "*", "effect": "deny"},
            {"action": "external_directory", "resource": "*", "effect": "deny"},
            {"action": "skill", "resource": "*", "effect": "deny"},
            {"action": "todowrite", "resource": "*", "effect": "deny"},
            {"action": "read", "resource": "*.env", "effect": "deny"},
            {"action": "read", "resource": "*.env.*", "effect": "deny"},
            {"action": "read", "resource": "*.env.example", "effect": "allow"}
        ]
    });

    let mut agents = serde_json::Map::new();
    agents.insert(MAIN_AGENT.to_string(), main);
    agents.insert(PLANNER_AGENT.to_string(), planner);
    agents.insert(IMPLEMENTER_AGENT.to_string(), implementer);
    agents.insert(REVIEWER_AGENT.to_string(), reviewer);
    agents.insert(TRIAGE_AGENT.to_string(), triage);

    let generated = serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "agents": agents,
        // Keep runs lean and deterministic: no user MCP servers/plugins, and
        // truncate large tool outputs before they become model context.
        "mcp": {},
        "plugins": [],
        "tool_output": {"max_lines": 300, "max_bytes": 12000},
    });
    Ok(merge_global_providers(generated))
}

fn steps_for(role: AgentRole, cfg: &Config) -> u32 {
    role.role_config(cfg).steps.unwrap_or(match role {
        AgentRole::Main => 8,
        AgentRole::Planner => 12,
        AgentRole::Implementer => 40,
        AgentRole::Reviewer => 12,
        AgentRole::Triage => 20,
    })
}

/// Preserve provider definitions from the user's global OpenCode JSON config,
/// since `OPENCODE_CONFIG` replaces that file for Helm's server.
fn merge_global_providers(mut config: serde_json::Value) -> serde_json::Value {
    let base_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let Some(base_dir) = base_dir else {
        return config;
    };
    let path = base_dir.join("opencode").join("opencode.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return config;
    };
    let Ok(global) = serde_json::from_str::<serde_json::Value>(&text) else {
        return config;
    };
    if let (Some(global_obj), Some(config_obj)) = (global.as_object(), config.as_object_mut()) {
        for key in ["provider", "providers"] {
            if let Some(value) = global_obj.get(key) {
                config_obj
                    .entry(key.to_string())
                    .or_insert_with(|| value.clone());
            }
        }
    }
    config
}

fn split_model(model: &str) -> Result<(String, String)> {
    let Some((provider, model_id)) = model.split_once('/') else {
        bail!("model {model:?} must be of the form \"provider/model\"");
    };
    if provider.trim().is_empty() || model_id.trim().is_empty() {
        bail!("model {model:?} has an empty provider or model id");
    }
    Ok((provider.to_string(), model_id.to_string()))
}

fn parse_server_url_line(line: &str) -> Option<String> {
    let rest = line.split_once("server listening on ")?.1;
    let url = rest.split_whitespace().next()?.trim();
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url.to_string())
    } else {
        None
    }
}

fn read_log_text(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    }
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    let mut file = File::open("/dev/urandom").context("failed to open /dev/urandom")?;
    file.read_exact(&mut buf)
        .context("failed to read /dev/urandom")?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

fn excerpt(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push_str("…[truncated]");
    }
    out
}

fn tail(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        text.chars().skip(count - max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::Implemented;

    #[test]
    fn parses_server_url() {
        assert_eq!(
            parse_server_url_line("server listening on http://127.0.0.1:39701").as_deref(),
            Some("http://127.0.0.1:39701")
        );
        assert_eq!(
            parse_server_url_line("INFO server listening on http://127.0.0.1:4099 trailing")
                .as_deref(),
            Some("http://127.0.0.1:4099")
        );
        assert_eq!(parse_server_url_line("something else"), None);
        assert_eq!(
            parse_server_url_line("server listening on file:///tmp/x"),
            None
        );
    }

    #[test]
    fn collects_turn_usage_and_final_text() {
        let messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {
                "id": "old",
                "type": "assistant",
                "content": [{"type": "text", "text": "old reply"}],
                "tokens": {"input": 100, "output": 10, "reasoning": 1, "cache": {"read": 2, "write": 3}},
                "cost": 1.0
            },
            {
                "id": "m1",
                "type": "assistant",
                "content": [
                    {"type": "reasoning", "text": "thinking"},
                    {"type": "text", "text": "{\"summary\":\"work\",\"decisions\":[\"d\"],\"unsure\":[]}"}
                ],
                "tokens": {"input": 10, "output": 5, "reasoning": 2, "cache": {"read": 1, "write": 0}},
                "cost": 0.25
            }
        ]))
        .unwrap();
        let before: HashSet<String> = ["old".to_string()].into_iter().collect();
        let (done, usage): (Implemented, Usage) =
            collect_turn_result("ses_test", &before, &messages).unwrap();
        assert_eq!(done.summary, "work");
        assert_eq!(done.decisions, vec!["d"]);
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.reasoning_tokens, 2);
        assert_eq!(usage.cache_read_tokens, 1);
        assert!((usage.cost_usd - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn errors_on_assistant_error() {
        let messages: Vec<Message> = serde_json::from_value(serde_json::json!([
            {
                "id": "m1",
                "type": "assistant",
                "content": [{"type": "text", "text": "{}"}],
                "error": {"type": "api_error", "message": "boom"}
            }
        ]))
        .unwrap();
        let err = collect_turn_result::<Implemented>("ses_test", &HashSet::new(), &messages)
            .unwrap_err()
            .to_string();
        assert!(err.contains("boom"), "{err}");
    }

    #[test]
    fn generated_config_contains_roles_and_permissions() {
        let cfg: Config = toml::from_str(
            r#"
            [limits]
            max_rounds = 2
            [roles.main]
            model = "deepseek/deepseek-v4-pro"
            [roles.planner]
            model = "deepseek/deepseek-v4-pro"
            [roles.implementer]
            model = "deepseek/deepseek-flash"
            [roles.reviewer]
            model = "deepseek/deepseek-v4-pro"
            [checks]
            commands = ["true"]
            "#,
        )
        .unwrap();
        let value = generated_config(&cfg).unwrap();
        let agents = value["agents"].as_object().unwrap();
        assert_eq!(agents[MAIN_AGENT]["model"], "deepseek/deepseek-v4-pro");
        assert_eq!(agents[PLANNER_AGENT]["model"], "deepseek/deepseek-v4-pro");
        assert_eq!(
            agents[IMPLEMENTER_AGENT]["model"],
            "deepseek/deepseek-flash"
        );
        assert_eq!(agents[REVIEWER_AGENT]["model"], "deepseek/deepseek-v4-pro");
        assert!(
            agents[MAIN_AGENT]["system"]
                .as_str()
                .unwrap()
                .contains("main agent")
        );
        assert!(
            agents[PLANNER_AGENT]["system"]
                .as_str()
                .unwrap()
                .contains("planner")
        );
        assert!(
            agents[IMPLEMENTER_AGENT]["system"]
                .as_str()
                .unwrap()
                .contains("implementer")
        );
        assert!(agents[MAIN_AGENT]["permissions"][0]["effect"] == "deny");
        assert!(agents[IMPLEMENTER_AGENT]["permissions"][0]["effect"] == "allow");
        assert!(agents[REVIEWER_AGENT]["permissions"][0]["effect"] == "deny");
        assert_eq!(agents[MAIN_AGENT]["steps"], 8);
        assert_eq!(agents[IMPLEMENTER_AGENT]["steps"], 40);
        assert_eq!(agents[REVIEWER_AGENT]["model"], "deepseek/deepseek-v4-pro");
        assert_eq!(agents[TRIAGE_AGENT]["model"], "deepseek/deepseek-v4-pro");
        assert_eq!(value["mcp"], serde_json::json!({}));
    }
}
