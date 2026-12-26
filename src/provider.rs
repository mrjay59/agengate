use crate::config::{Config, ProviderConfig};
use serde_json;
pub mod combo;
pub mod http;
pub mod mappings;
use crate::provider::bridge::BridgeSession as ProviderBridgeSession;
use crate::reasoning::parser::ReasoningParser;
use crate::reasoning::{FinishReason, ReasoningKind, RunEvent};
use crate::types::ChatCompletionRequest;
use crate::types::RuntimeContext;
use anyhow::{Context, anyhow};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::OnceLock;

static PENDING_CLI_SESSIONS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
static PENDING_CLI_BUSY: OnceLock<RwLock<HashMap<String, std::time::Instant>>> = OnceLock::new();
static ACTIVE_CLI_SESSIONS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
static SESSION_WORKDIRS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();

fn pending_sessions() -> &'static RwLock<HashMap<String, String>> {
    PENDING_CLI_SESSIONS.get_or_init(|| RwLock::new(HashMap::new()))
}
fn pending_busy() -> &'static RwLock<HashMap<String, std::time::Instant>> {
    PENDING_CLI_BUSY.get_or_init(|| RwLock::new(HashMap::new()))
}
fn active_sessions() -> &'static RwLock<HashMap<String, String>> {
    ACTIVE_CLI_SESSIONS.get_or_init(|| RwLock::new(HashMap::new()))
}
fn session_workdirs() -> &'static RwLock<HashMap<String, String>> {
    SESSION_WORKDIRS.get_or_init(|| RwLock::new(HashMap::new()))
}
pub async fn remember_session_workdir(session_id: &str, workdir: &str) {
    let sid = session_id.trim();
    let wd = workdir.trim();
    if sid.is_empty() || wd.is_empty() { return; }
    session_workdirs().write().await.insert(sid.to_string(), wd.to_string());
}
pub async fn recalled_session_workdir(session_id: &str) -> Option<String> {
    let sid = session_id.trim();
    if sid.is_empty() { return None; }
    session_workdirs().read().await.get(sid).cloned()
}

struct SessionWorkdirCleanup {
    path: std::path::PathBuf,
    armed: bool,
}

impl SessionWorkdirCleanup {
    fn new(path: std::path::PathBuf) -> Self {
        Self { path, armed: true }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SessionWorkdirCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut p = self.path.clone();
        // If path is .../sessions/<id>/work, remove the whole session dir.
        if p.file_name().and_then(|n| n.to_str()) == Some("work") {
            if let Some(parent) = p.parent() {
                p = parent.to_path_buf();
            }
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::fs::remove_dir_all(&p).await;
            });
        } else {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

fn agentgate_temp_sessions_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("agentgate").join("sessions")
}

pub async fn cleanup_stale_session_workdirs(max_age_hours: u64) -> anyhow::Result<(usize, usize)> {
    let root = agentgate_temp_sessions_dir();
    if !root.exists() {
        return Ok((0, 0));
    }
    let max_age = std::time::Duration::from_secs(max_age_hours.saturating_mul(3600));
    let now = std::time::SystemTime::now();
    let mut scanned = 0usize;
    let mut removed = 0usize;
    let mut rd = tokio::fs::read_dir(&root).await?;
    while let Some(entry) = rd.next_entry().await? {
        scanned += 1;
        let path = entry.path();
        let meta = match entry.metadata().await {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_dir() {
            continue;
        }
        let modified = meta.modified().or_else(|_| meta.created()).unwrap_or(now);
        let age = now.duration_since(modified).unwrap_or_default();
        if age < max_age {
            continue;
        }
        if tokio::fs::remove_dir_all(&path).await.is_ok() {
            removed += 1;
        }
    }
    Ok((scanned, removed))
}

pub fn spawn_session_workdir_janitor(max_age_hours: u64) {
    if max_age_hours == 0 {
        tracing::info!(target: "agentgate.cleanup", "session workdir janitor disabled (max_age_hours=0)");
        return;
    }
    tokio::spawn(async move {
        match cleanup_stale_session_workdirs(max_age_hours).await {
            Ok((scanned, removed)) => {
                if removed > 0 || scanned > 0 {
                    tracing::info!(target: "agentgate.cleanup", reason = "startup", scanned, removed, max_age_hours, "session workdir cleanup");
                }
            }
            Err(e) => {
                tracing::warn!(target: "agentgate.cleanup", reason = "startup", error = %e, "session workdir cleanup failed");
            }
        }
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
        interval.tick().await; // first tick is immediate
        loop {
            interval.tick().await;
            match cleanup_stale_session_workdirs(max_age_hours).await {
                Ok((scanned, removed)) => {
                    if removed > 0 || scanned > 0 {
                        tracing::info!(target: "agentgate.cleanup", reason = "interval", scanned, removed, max_age_hours, "session workdir cleanup");
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "agentgate.cleanup", reason = "interval", error = %e, "session workdir cleanup failed");
                }
            }
        }
    });
}

pub async fn register_pending_cli_session(agentgate_session_id: &str, cli_session_id: Option<String>) {
    let mut map = pending_sessions().write().await;
    match cli_session_id {
        Some(sid) if !sid.trim().is_empty() => {
            map.insert(agentgate_session_id.to_string(), sid);
        }
        _ => {
            map.remove(agentgate_session_id);
        }
    }
}

/// Clear all stored CLI session state for an agentgate session chain.
/// Used when model reroute/quota failover makes resuming the old CLI session unsafe.
pub async fn clear_cli_session_for_chain(agentgate_session_id: &str) {
    let key = agentgate_session_id.to_string();
    pending_sessions().write().await.remove(&key);
    pending_busy().write().await.remove(&key);
    active_sessions().write().await.remove(&key);
}

pub async fn mark_bridge_cli_session_busy(agentgate_session_id: &str) {
    pending_busy().write().await.insert(agentgate_session_id.to_string(), std::time::Instant::now());
}

pub async fn mark_bridge_cli_session_active(agentgate_session_id: &str) {
    if let Some(sid) = pending_sessions().read().await.get(agentgate_session_id).cloned() {
        if !sid.trim().is_empty() {
            active_sessions().write().await.insert(agentgate_session_id.to_string(), sid);
        }
    }
    pending_busy().write().await.remove(agentgate_session_id);
}

pub async fn activate_busy_cli_session(agentgate_session_id: &str) {
    mark_bridge_cli_session_active(agentgate_session_id).await;
}

pub async fn stored_chain_cli_session_id_for_next_turn(agentgate_session_id: &str) -> Option<String> {
    if let Some(sid) = active_sessions().read().await.get(agentgate_session_id).cloned() {
        if !sid.trim().is_empty() {
            return Some(sid);
        }
    }
    if let Some(sid) = pending_sessions().read().await.get(agentgate_session_id).cloned() {
        if !sid.trim().is_empty() {
            return Some(sid);
        }
    }
    None
}

pub async fn stored_chain_cli_session_id() -> Option<String> {
    stored_chain_cli_session_id_for_next_turn("").await
}

pub(crate) fn opencode_binary_from_env() -> Option<String> {
    std::env::var("OPENCODE_BIN").ok().filter(|s| !s.trim().is_empty())
}
use std::process::Command;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command as TokioCommand;
use tokio::sync::{mpsc, RwLock};
use uuid;

/// Decide whether to include the full history when resuming a CLI session.
/// Returns true if we should perform a full-history replay, false if we only send the delta.
pub(crate) fn should_perform_full_history_replay(
    expected_cli_sid: Option<&str>,
    captured_cli_sid: Option<&str>,
) -> bool {
    // If we have no expectation or the session ID doesn't match the one we captured,
    // we cannot safely assume the CLI has the context, so we must replay full history.
    match (expected_cli_sid, captured_cli_sid) {
        (Some(expected), Some(captured)) if expected == captured => false, // Match: delta only
        _ => true, // Mismatch or missing: full replay required
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_perform_full_history_replay() {
        assert!(!should_perform_full_history_replay(Some("ses_1"), Some("ses_1")), "Matching IDs should not replay full history");
        assert!(should_perform_full_history_replay(Some("ses_1"), Some("ses_2")), "Mismatching IDs must replay full history");
        assert!(should_perform_full_history_replay(Some("ses_1"), None), "Missing captured ID must replay full history");
        assert!(should_perform_full_history_replay(None, Some("ses_1")), "Missing expected ID must replay full history");
    }
}

#[derive(Debug, Clone)]
pub enum ProviderResponse {
    Success {
        content: String,
        reasoning: Option<String>,
        tool_calls: Option<Vec<crate::types::ToolCall>>,
        session_id: Option<String>,
        /// MCP session ID for bridge providers (used for continuation lookup).
        mcp_session_id: Option<String>,
    },
    Error(String),
}

#[async_trait]
pub trait CliProvider: Send + Sync {
    fn id(&self) -> String;
    fn bin(&self) -> Option<String>;
    fn models(&self) -> Vec<String>;
    fn is_available(&self) -> bool;
    fn set_available(&mut self, available: bool);
    async fn check_available(&self) -> bool;
    async fn scan_models(&self) -> Result<Vec<String>, anyhow::Error>;
    /// Whether this provider runs through the MCP bridge adapter.
    fn is_bridge(&self) -> bool {
        false
    }
    /// Best-effort cleanup when the downstream client disconnected mid-stream.
    /// Bridge providers should close/retire the active session so a spawned CLI
    /// child (e.g. opencode -> 9router) does not keep running orphaned.
    async fn abort_session_on_disconnect(&self, _session_id: Option<&str>) {}
    async fn send_chat_completion(
        &self,
        model: &str,
        request: ChatCompletionRequest,
    ) -> Result<ProviderResponse, anyhow::Error>;

    /// Stream a chat completion as [`RunEvent`]s.
    ///
    /// Providers that can read incremental CLI/stdout output should override
    /// this. The default implementation adapts the aggregated
    /// [`send_chat_completion`](Self::send_chat_completion) result so every
    /// existing provider keeps working.
    async fn send_chat_completion_stream(
        &self,
        model: &str,
        request: ChatCompletionRequest,
        tx: mpsc::Sender<RunEvent>,
    ) -> Result<(), anyhow::Error> {
        match self.send_chat_completion(model, request).await? {
            ProviderResponse::Success { content, reasoning, tool_calls, session_id: _, .. } => {
                if let Some(reasoning) = reasoning.filter(|r| !r.trim().is_empty()) {
                    if tx
                        .send(RunEvent::ReasoningStart {
                            block: 0,
                            kind: ReasoningKind::Raw,
                        })
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                    if tx
                        .send(RunEvent::ReasoningDelta {
                            block: 0,
                            text: reasoning,
                        })
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                    if tx
                        .send(RunEvent::ReasoningEnd { block: 0 })
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                if !content.is_empty()
                    && tx.send(RunEvent::Text { text: content }).await.is_err()
                {
                    return Ok(());
                }
                if let Some(calls) = tool_calls.filter(|v| !v.is_empty()) {
                    if tx.send(RunEvent::ToolCalls { calls }).await.is_err() {
                        return Ok(());
                    }
                }
                let _ = tx
                    .send(RunEvent::Done {
                        reason: FinishReason::Stop,
                    })
                    .await;
            }
            ProviderResponse::Error(message) => {
                let _ = tx
                    .send(RunEvent::Error {
                        message,
                        code: Some("provider_error".to_string()),
                    })
                    .await;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CliProviderImpl {
    pub id: String,
    pub bin: Option<String>,
    pub models_cmd: Option<Vec<String>>,
    pub chat_cmd: Option<Vec<String>>,
    pub strip_ansi: bool,
    pub models: Vec<String>,
    pub is_available: bool,
    pub runtime_ctx: Option<RuntimeContext>,
}

#[async_trait]
impl CliProvider for CliProviderImpl {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn bin(&self) -> Option<String> {
        self.bin.clone()
    }

    fn models(&self) -> Vec<String> {
        self.models.clone()
    }

    fn is_available(&self) -> bool {
        self.is_available
    }

    fn set_available(&mut self, available: bool) {
        self.is_available = available;
    }

    async fn check_available(&self) -> bool {
        let bin = match &self.bin {
            Some(b) => b,
            None => return false,
        };

                // Verify by actually spawning the binary (the `which` crate can
        // disagree with the OS on some platforms, e.g. npm shims on Linux).
        // Resolve to a runnable path first (handles Windows PATHEXT).
        let resolved = self.resolve_binary(bin).unwrap_or_else(|| bin.to_string());
        let mut cmd = std::process::Command::new(&resolved);
        cmd.arg("--version");
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        match cmd.output() {
            Ok(out) => {
                tracing::info!(provider = %self.id, bin = %bin, resolved = %resolved, status = %out.status, "check_available: resolved");
                true
            }
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    tracing::warn!(provider = %self.id, bin = %bin, "check_available: NOT found on PATH");
                    false
                } else {
                    tracing::warn!(provider = %self.id, bin = %bin, error = %e, "check_available: spawn error, assuming present");
                    true
                }
            }
        }
    }

    async fn scan_models(&self) -> Result<Vec<String>, anyhow::Error> {
        let provider_id = self.id.clone();
        let models_cmd = self.models_cmd.clone();
        let bin = self.bin.clone();
        let config_models = self.models.clone();
        let provider_id_inner = provider_id.clone();
        let config_models_inner = config_models.clone();

        // Run the blocking command in a blocking task
        let result = tokio::task::spawn_blocking(move || -> Result<Vec<String>, anyhow::Error> {
            let start = std::time::Instant::now();
            tracing::info!(provider = %provider_id_inner, "scan_models: starting");
            
            if let Some(cmds) = &models_cmd {
                if cmds.is_empty() {
                    tracing::info!(provider = %provider_id_inner, elapsed_ms = %start.elapsed().as_millis(), "scan_models: empty models_cmd, returning config models");
                    return Ok(config_models_inner);
                }

                let bin = bin.ok_or_else(|| {
                    anyhow::anyhow!("No binary configured for provider {}", provider_id_inner)
                })?;
                tracing::debug!(provider = %provider_id_inner, bin = %bin, cmd = ?cmds, "scan_models: executing command");

                let output = execute_cmd_static(&bin, cmds)?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.is_empty() {
                    tracing::debug!(provider = %provider_id_inner, stderr = %stderr, "scan_models: command stderr");
                }
                
                // We need access to parse_models_output - use a static version
                let models = parse_models_output_static(&stdout, &provider_id_inner);
                tracing::info!(provider = %provider_id_inner, models_found = models.len(), elapsed_ms = %start.elapsed().as_millis(), "scan_models: completed");
                
                if !models.is_empty() {
                    return Ok(models);
                }

                tracing::info!(provider = %provider_id_inner, "scan_models: no models found, falling back to config");
                return Ok(config_models_inner);
            }

            Ok(config_models_inner)
        }).await;

        match result {
            Ok(Ok(models)) => Ok(models),
            Ok(Err(e)) => {
                tracing::warn!(provider = %provider_id, error = %e, "scan_models: command failed, using config models");
                Ok(config_models)
            }
            Err(e) => {
                tracing::error!(provider = %provider_id, error = %e, "scan_models: task join error, using config models");
                Ok(config_models)
            }
        }
    }

    async fn send_chat_completion(
        &self,
        model: &str,
        request: ChatCompletionRequest,
    ) -> Result<ProviderResponse, anyhow::Error> {
        // Create empty session workdir per spec §11.3
        let req_sid = request.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let (session_id, ephemeral_workdir) = if let Some(sid) = req_sid {
            let safe: String = sid.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
            (format!("req-{}", safe), false)
        } else {
            (uuid::Uuid::new_v4().to_string(), true)
        };
        let data_dir = std::env::temp_dir().join("agentgate");
        let workdir = data_dir.join("sessions").join(&session_id).join("work");
        tokio::fs::create_dir_all(&workdir).await.with_context(|| format!("Failed to create session workdir: {}", workdir.display()))?;
        if let Some(sid) = request.session_id.as_deref() {
            crate::provider::remember_session_workdir(sid, &workdir.to_string_lossy()).await;
        }
        let mut _workdir_cleanup = SessionWorkdirCleanup::new(workdir.clone());
        if !ephemeral_workdir { _workdir_cleanup.disarm(); }

        let (mut cmd, stdin_prompt) = self.build_chat_command(model, &request, Some(&workdir))?;
        cmd.kill_on_drop(true);
        // PR-S5: Ensure CLI process is in its own process group
        // so kill(0) from child cannot kill parent agentgate.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn()?;

        // Write prompt to stdin if required, then close to signal EOF
        if let Some(prompt) = stdin_prompt {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(prompt.as_bytes()).await?;
                // Explicitly close stdin to signal EOF to CLI
                drop(stdin);
            }
        }

        // Drain stderr concurrently so a chatty CLI cannot fill the pipe and
        // deadlock while we wait. Taking stdout/stderr out of `child` keeps
        // ownership of `child` with us, so we can still kill() it on timeout
        // (wait_with_output would have consumed `child`).
        let stderr_task = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let mut buf = String::new();
                let _ = stderr.read_to_string(&mut buf).await;
                buf
            })
        });
        let mut stdout_handle = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Ok(ProviderResponse::Error(
                    "stdout not captured for CLI".to_string(),
                ));
            }
        };

        // Bound the CLI so a hung process (missing auth, waiting for a TTY,
        // unreachable upstream) cannot block the request forever. On timeout we
        // kill the child and surface stderr so the failure is diagnosable
        // instead of an indefinite "gantung"/hang.
        const CLI_TIMEOUT_SECS: u64 = 300;
        let mut stdout_bytes: Vec<u8> = Vec::new();
        let read_result = tokio::time::timeout(
            std::time::Duration::from_secs(CLI_TIMEOUT_SECS),
            stdout_handle.read_to_end(&mut stdout_bytes),
        )
        .await;
        if read_result.is_err() {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let stderr_buf = match stderr_task {
                Some(t) => t.await.unwrap_or_default(),
                None => String::new(),
            };
            let msg = if stderr_buf.trim().is_empty() {
                format!(
                    "CLI timed out after {}s (no output) — cek PATH/auth/TTY opencode di mesin ini",
                    CLI_TIMEOUT_SECS
                )
            } else {
                format!(
                    "CLI timed out after {}s: {}",
                    CLI_TIMEOUT_SECS,
                    stderr_buf.trim()
                )
            };
            tracing::warn!(provider = %self.id, "{}", msg);
            return Ok(ProviderResponse::Error(msg));
        }
        if let Err(e) = read_result.unwrap_or_else(|e| Err(e.into())) {
            return Err(e.into());
        }
        let status = child.wait().await?;
        let stderr_buf = match stderr_task {
            Some(t) => t.await.unwrap_or_default(),
            None => String::new(),
        };
        // Rebuild an Output-like structure for downstream code.
        let output_stdout = stdout_bytes;
        let output_stderr = stderr_buf.into_bytes();
        let output_status = status;

        let stdout = String::from_utf8_lossy(&output_stdout);
        let stderr = String::from_utf8_lossy(&output_stderr);
        let cleaned = if self.strip_ansi {
            String::from_utf8_lossy(&strip_ansi_escapes::strip(&*stdout)).to_string()
        } else {
            stdout.to_string()
        };
        // If stdout empty and stderr has content, treat as error
        if cleaned.trim().is_empty() && !stderr.trim().is_empty() {
            // keep stderr path below via output_status? just return error
            return Ok(ProviderResponse::Error(stderr.trim().to_string()));
        }
        if !output_status.success() && cleaned.trim().is_empty() {
            // fall through to existing status check below? handle here
        }
        // Continue with existing parse; need status for the later check.
        // Store status in a variable name expected below.
        let _ = output_status;
        // NOTE: the original code below references `output.status` and `output.stderr`.
        // We have consumed them; skip by jumping to parse.
        let (content, reasoning, error) = parse_cli_output(cleaned.trim());
        if let Some(message) = error {
            return Ok(ProviderResponse::Error(message));
        }
        if !output_status.success() && content.is_empty() {
            return Ok(ProviderResponse::Error(format!(
                "CLI exited with status {}",
                output_status
            )));
        }
        return Ok(ProviderResponse::Success {
            content,
            reasoning,
            tool_calls: None,
            session_id: None,
            mcp_session_id: None,
        });
        // (handled above)
    }

    /// RS0: read CLI stdout incrementally and forward events immediately.
    async fn send_chat_completion_stream(
        &self,
        model: &str,
        request: ChatCompletionRequest,
        tx: mpsc::Sender<RunEvent>,
    ) -> Result<(), anyhow::Error> {
        // Create empty session workdir per spec §11.3
        let req_sid = request.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let (session_id, ephemeral_workdir) = if let Some(sid) = req_sid {
            let safe: String = sid.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
            (format!("req-{}", safe), false)
        } else {
            (uuid::Uuid::new_v4().to_string(), true)
        };
        let data_dir = std::env::temp_dir().join("agentgate");
        let workdir = data_dir.join("sessions").join(&session_id).join("work");
        tokio::fs::create_dir_all(&workdir).await.with_context(|| format!("Failed to create session workdir: {}", workdir.display()))?;
        if let Some(sid) = request.session_id.as_deref() {
            crate::provider::remember_session_workdir(sid, &workdir.to_string_lossy()).await;
        }
        let mut _workdir_cleanup = SessionWorkdirCleanup::new(workdir.clone());
        if !ephemeral_workdir { _workdir_cleanup.disarm(); }

        let (mut cmd, stdin_prompt) = self.build_chat_command(model, &request, Some(&workdir))?;
        cmd.kill_on_drop(true);
        // PR-S5: Ensure CLI process is in its own process group
        // so kill(0) from child cannot kill parent agentgate.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn()?;

        if let Some(prompt) = stdin_prompt {
            if let Some(mut stdin) = child.stdin.take() {
                if let Err(err) = stdin.write_all(prompt.as_bytes()).await {
                    let _ = child.kill().await;
                    return Err(err.into());
                }
                drop(stdin);
            }
        }

        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                let _ = child.kill().await;
                return Err(anyhow::anyhow!(
                    "stdout not captured for provider {}",
                    self.id
                ));
            }
        };

        // Drain stderr concurrently so a chatty CLI cannot fill the pipe and
        // deadlock while we are still reading stdout.
        let stderr_task = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let mut buf = String::new();
                let _ = stderr.read_to_string(&mut buf).await;
                buf
            })
        });

        let mut reader = tokio::io::BufReader::new(stdout);
        let mut parser = ReasoningParser::new();
        parser.with_client_tool_defs(request.tools.as_deref().unwrap_or(&[]));
        let mut saw_event = false;
        let mut line_buf: Vec<u8> = Vec::new();
        let mut stream_error: Option<String> = None;

        loop {
            line_buf.clear();
            let read = tokio::select! {
                _ = tx.closed() => {
                    // Client went away: stop the child immediately.
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Ok(());
                }
                result = tokio::time::timeout(
                    std::time::Duration::from_secs(180),
                    reader.read_until(b'\n', &mut line_buf),
                ) => {
                    match result {
                        Ok(r) => r,
                        Err(_) => {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            let msg = "CLI idle timeout after 180s (no output) — cek PATH/auth/TTY opencode di mesin ini".to_string();
                            tracing::warn!(provider = %self.id, "{}", msg);
                                        let _ = tx
                                .send(RunEvent::Error {
                                    message: msg,
                                    code: Some("timeout".to_string()),
                                })
                                .await;
                            return Ok(());
                        }
                    }
                }
            };

            match read {
                Ok(0) => break,
                Ok(_) => {
                    // Lossy conversion also covers non-UTF-8 / binary stdout.
                    let line = String::from_utf8_lossy(&line_buf);
                    for event in parser.parse_line(&line) {
                        saw_event = true;
                        if tx.send(event).await.is_err() {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return Ok(());
                        }
                    }
                }
                Err(err) => {
                    stream_error = Some(err.to_string());
                    break;
                }
            }
        }

        let stderr = match stderr_task {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        };
        let status = child.wait().await?;
        tracing::info!("CLI finished: provider={}, status={}, stderr_bytes={}", self.id, status, stderr.len());
        if !stderr.trim().is_empty() {
            tracing::debug!("CLI stderr: {}", stderr.trim());
        }

        if let Some(err) = stream_error {
            let _ = tx
                .send(RunEvent::Error {
                    message: err,
                    code: Some("stream_error".to_string()),
                })
                .await;
            return Ok(());
        }

        if !saw_event && !status.success() {
            let message = if stderr.trim().is_empty() {
                format!("CLI exited with status {}", status)
            } else {
                stderr.trim().to_string()
            };
            let _ = tx
                .send(RunEvent::Error {
                    message,
                    code: Some("provider_error".to_string()),
                })
                .await;
            return Ok(());
        }

        for event in parser.finish() {
            if tx.send(event).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Parse CLI output. Supports OpenCode `--format json` (JSONL with reasoning/text events)
/// and falls back to plain text with <think>...</think> extraction.
fn parse_cli_output(cleaned: &str) -> (String, Option<String>, Option<String>) {
    let lines: Vec<&str> = cleaned.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return (String::new(), None, None);
    }
    
    // 1. Try JSONL parsing through the shared tolerant parser so Claude,
    //    Gemini, and OpenCode event shapes all end up in the same model.
    let all_json = lines
        .iter()
        .all(|line| serde_json::from_str::<serde_json::Value>(line.trim()).is_ok());

    if all_json {
        let mut parser = ReasoningParser::new();
        let mut reasoning = String::new();
        let mut texts: Vec<String> = Vec::new();
        let mut error: Option<String> = None;
        for line in &lines {
            for event in parser.parse_line(line) {
                match event {
                    RunEvent::ReasoningDelta { text, .. } => reasoning.push_str(&text),
                    RunEvent::Text { text } => texts.push(text),
                    RunEvent::Error { message, .. } => {
                        if error.is_none() {
                            error = Some(message);
                        }
                    }
                    _ => {}
                }
            }
        }
        for event in parser.finish() {
            if let RunEvent::Text { text } = event {
                texts.push(text);
            }
        }
        let content = texts.join("\n\n");
        let reasoning = if reasoning.trim().is_empty() {
            None
        } else {
            Some(reasoning)
        };
        return (content, reasoning, error);
    }

    // 2. Fallback: Extract <think>...</think> from plain text
    let mut reasoning = None;
    let mut content = cleaned.to_string();

    if let Some(start_idx) = cleaned.find("<think>") {
        if let Some(end_idx) = cleaned.find("</think>") {
            if end_idx > start_idx {
                let think_block = &cleaned[start_idx + 7..end_idx];
                reasoning = Some(think_block.trim().to_string());
                
                let mut clean_content = String::new();
                clean_content.push_str(&cleaned[..start_idx]);
                clean_content.push_str(&cleaned[end_idx + 8..]);
                content = clean_content.trim().to_string();
            }
        }
    }

    // 3. Ollama CLI prints an inline reasoning block:
    //      Thinking...
    //      <reasoning>
    //      ...done thinking.
    //      <answer>
    // Split it so reasoning is returned separately from the answer.
    if let Some(start_idx) = cleaned.find("Thinking...") {
        if let Some(rel_end) = cleaned[start_idx..].find("done thinking") {
            let end_idx = start_idx + rel_end;
            let block = &cleaned[start_idx + "Thinking...".len()..end_idx];
            let block = block
                .trim()
                .trim_end_matches(|c: char| c == '.' || c.is_whitespace());
            if !block.is_empty() {
                reasoning = Some(block.to_string());
            }
            let mut clean_content = String::new();
            clean_content.push_str(&cleaned[..start_idx]);
            let after = &cleaned[end_idx + "done thinking".len()..];
            clean_content.push_str(after.trim_start_matches(['.', ' ', '\r', '\n']));
            content = clean_content.trim().to_string();
        }
    }

    (content, reasoning, None)
}

impl CliProviderImpl {
    pub fn new(config: ProviderConfig, runtime_ctx: Option<RuntimeContext>) -> Self {
        Self {
            id: config.id,
            bin: config.bin,
            models_cmd: config.models_cmd,
            chat_cmd: config.chat_cmd,
            strip_ansi: config.strip_ansi,
            models: config.models,
            is_available: false,
            runtime_ctx,
        }
    }

    /// Resolve a configured binary to a runnable path on this platform.
    fn resolve_binary(&self, bin: &str) -> Option<String> {
        if std::path::Path::new(bin).exists() {
            return Some(bin.to_string());
        }

        // Windows: try extensions (prefer .cmd over extensionless).
        if cfg!(target_os = "windows") {
            for ext in &[".cmd", ".bat", ".exe", ".ps1"] {
                if bin.to_lowercase().ends_with(ext) {
                    continue;
                }
                let candidate = format!("{}{}", bin, ext);
                if which::which(&candidate).is_ok() {
                    return Some(candidate);
                }
            }
        }

        if which::which(bin).is_ok() {
            return Some(bin.to_string());
        }

        // Fallback search in common install locations (nvm, npm global, ...).
        // The `which` crate can miss binaries that the OS can run (e.g. npm
        // shims installed via nvm), so walk a few well-known directories.
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            let nvm_root = std::path::PathBuf::from(&home).join(".nvm/versions/node");
            if let Ok(entries) = std::fs::read_dir(&nvm_root) {
                for e in entries.flatten() {
                    candidates.push(e.path().join("bin").join(bin));
                }
            }
            candidates.push(std::path::PathBuf::from(&home).join(".npm-global/bin").join(bin));
        }
        for d in ["/usr/local/bin", "/usr/bin", "/opt/homebrew/bin"] {
            candidates.push(std::path::PathBuf::from(d).join(bin));
        }
        for c in candidates {
            if c.exists() {
                return Some(c.to_string_lossy().to_string());
            }
        }

        // Last resort: assume it's on PATH; spawn will fail if not present.
        Some(bin.to_string())
    }

    /// Build the chat command and the optional prompt that must be written to
    /// stdin. Shared by the aggregated and streaming paths so both behave the
    /// same way.
    fn build_chat_command(
        &self,
        model: &str,
        request: &ChatCompletionRequest,
        workdir: Option<&std::path::Path>,
    ) -> Result<(TokioCommand, Option<String>), anyhow::Error> {
        let cmd_template = match &self.chat_cmd {
            Some(c) => c.clone(),
            None => return Err(anyhow::anyhow!("No chat_cmd defined for provider {}", self.id)),
        };

        // Ollama models may arrive as "ollama/<model>"; strip the prefix so the
        // CLI receives the bare model name (avoids "pull model manifest" errors).
        let model = if self.id == "ollama" {
            model.strip_prefix("ollama/").unwrap_or(model)
        } else if self.id == "opencode" {
            // "opencode/9router/free-forever" -> "9router/free-forever", but keep
            // "opencode/beam-free" as-is (rest has no '/').
            if let Some(rest) = model.strip_prefix("opencode/") {
                if rest.contains('/') { rest } else { model }
            } else {
                model
            }
        } else {
            model
        };

        // Build prompt from messages.
        // FIX-SYSTEM-FORWARD: forward the client (AionUI assistant) system
        // prompt, clipped to a bounded budget, instead of dropping it.
        // Dropping it made assistant config (e.g. "always reply in
        // Indonesian") silently ignored on this path.
        let system_block: String = {
            let joined = request
                .messages
                .iter()
                .filter(|msg| msg.role == crate::types::MessageRole::System)
                .filter_map(|msg| msg.content.as_deref().map(|c| c.trim()).filter(|c| !c.is_empty()))
                .map(|c| c.to_string())
                .collect::<Vec<String>>()
                .join("\n\n");
            if joined.is_empty() {
                String::new()
            } else {
                format!("[system]\n{}\n{}\n\n", clip_head_tail(&joined, 8192), TOOL_AVAILABILITY_NOTE)
            }
        };
        let prompt = request
            .messages
            .iter()
            .filter(|msg| msg.role != crate::types::MessageRole::System)
            .filter_map(|msg| msg.content.clone().map(|c| {
                // FIX-FALSE-CLAIM-SCRUB (native path): same stale-claim
                // replacement as render_conversation.
                if msg.role == crate::types::MessageRole::Assistant && is_false_tool_unavailability_claim(&c) {
                    FALSE_CLAIM_PLACEHOLDER.to_string()
                } else {
                    c
                }
            }))
            .collect::<Vec<String>>()
            .join("\n");
        // FIX-PATH-HISTORY (native): same bounded path index as the bridge
        // render, placed after the system block.
        let path_block = build_path_history_block(&extract_path_history(&request.messages));
        let prompt = match &path_block {
            Some(b) => format!("{}{}\n\n{}", system_block, b, prompt),
            None => format!("{}{}", system_block, prompt),
        };

        let mut prompt = prompt;
        if let Some(ctx) = &self.runtime_ctx {
            let ctx_block = format!("[runtime_context]\n{}\n[/runtime_context]\n\n", serde_json::to_string_pretty(ctx).unwrap_or_default());
            prompt = format!("{}{}", ctx_block, prompt);
        }
        // FIX-SESSION-HISTORY-POINTER (native): same pointer as bridge path.
        if let Some(pointer) = session_history_pointer(request.cwd.as_deref().unwrap_or("")) {
            prompt = format!("{}\n\n{}", pointer, prompt);
        }


        let use_stdin = cmd_template.contains(&"--prompt-stdin".to_string())
            || !cmd_template.iter().any(|arg| arg.contains("{prompt}"))
            || prompt.len() > 2000 // Avoid Windows CLI argument limits.
            // FIX-PROMPT-STDIN: multi-line prompts passed as a CLI argument are
            // truncated at the first newline by the Windows .cmd shim
            // (only "[system]" reached opencode). Stdin is newline-safe.
            || prompt.contains('\n');

        // Replace placeholders {model} and {prompt}; the --prompt-stdin marker
        // is a config-level directive, not an argument for the CLI.
        let cmd_args: Vec<String> = cmd_template
            .into_iter()
            .filter(|arg| arg != "--prompt-stdin")
            .map(|arg| {
                let mut a = arg.replace("{model}", model);
                if use_stdin {
                    a = a.replace("{prompt}", "");
                } else {
                    a = a.replace("{prompt}", &prompt);
                }
                a
            })
            .collect();

        let bin = self
            .bin
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No binary configured for provider {}", self.id))?;
        let resolved = self
            .resolve_binary(bin)
            .ok_or_else(|| anyhow::anyhow!("Binary not found for provider {}", self.id))?;

        let mut cmd = if resolved.contains(".cmd")
            || resolved.contains(".bat")
            || resolved.contains(".ps1")
        {
            let mut c = TokioCommand::new("cmd");
            c.arg("/C").arg(&resolved);
            c
        } else {
            TokioCommand::new(&resolved)
        };

        // Set working directory to empty session workdir (spec §11.3)
        if let Some(dir) = workdir {
            cmd.current_dir(dir);
        }

        // NOTE: opencode 2.x ignores OPENCODE_CONFIG_CONTENT and reads project
        // config from opencode.json in the working directory. However, writing a
        // disable-tools/permission config has been observed to trigger
        // provider.free-limit on some free models (e.g. opencode/iceman-free),
        // while the same run without opencode.json succeeds. To avoid breaking
        // chat-only/native runs, do not inject a config file here; isolation
        // relies on the empty session workdir. Bridge (MCP) sessions that must
        // avoid E2BIG still write opencode.json in the bridge provider.

        // Do not force --standalone: it starts a private server that lacks the
        // shared background session/auth and (on free models) returns 429, which
        // surfaces as a "gantung"/zombie turn. Rely on the default CLI path,
        // which exits cleanly after the turn.
        let final_args = cmd_args.clone();

        cmd.args(&final_args)
            .stdin(if use_stdin {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        Ok((cmd, if use_stdin { Some(prompt) } else { None }))
    }

    /// Execute command with platform-aware binary resolution
    fn execute_cmd_inner(&self, bin: &str, args: &[String]) -> Result<std::process::Output, anyhow::Error> {
        // Try direct path
        if std::path::Path::new(bin).exists() {
            tracing::debug!("Executing via direct path: {}", bin);
            return Ok(Command::new(bin)
                .args(args)
                .output()?);
        }

        // Windows: try extensions FIRST (prefer .cmd over extensionless)
        if cfg!(target_os = "windows") {
            for ext in &[".cmd", ".bat", ".exe", ".ps1"] {
                if bin.to_lowercase().ends_with(ext) {
                    continue;
                }
                let candidate = format!("{}{}", bin, ext);
                if which::which(&candidate).is_ok() {
                    tracing::debug!("Executing via PATH with ext: {}", candidate);
                    // .cmd/.bat/.ps1 files need shell execution on Windows
                    if ext == &".cmd" || ext == &".bat" || ext == &".ps1" {
                        return Ok(Command::new("cmd")
                            .args(["/C"])
                            .arg(&candidate)
                            .args(args)
                            .output()?);
                    }
                    return Ok(Command::new(&candidate)
                        .args(args)
                        .output()?);
                }
            }
        }

        // Try PATH search (for non-Windows or if no extension found)
        if which::which(bin).is_ok() {
            tracing::debug!("Executing via PATH: {}", bin);
            return Ok(Command::new(bin)
                .args(args)
                .output()?);
        }

        // Windows: try extensions again as fallback (redundant but safe)
        if cfg!(target_os = "windows") {
            for ext in &[".cmd", ".bat", ".exe", ".ps1"] {
                if bin.to_lowercase().ends_with(ext) {
                    continue;
                }
                let candidate = format!("{}{}", bin, ext);
                if which::which(&candidate).is_ok() {
                    tracing::debug!("Executing via PATH with ext (fallback): {}", candidate);
                    if ext == &".cmd" || ext == &".bat" || ext == &".ps1" {
                        return Ok(Command::new("cmd")
                            .args(["/C"])
                            .arg(&candidate)
                            .args(args)
                            .output()?);
                    }
                    return Ok(Command::new(&candidate)
                        .args(args)
                        .output()?);
                }
            }
        }

        Err(anyhow::anyhow!("Binary not found: {}", bin))
    }

    /// Parse model list from command output
    /// Handles JSON array output, JSON object output, newline-separated list, and CSV
    pub fn parse_models_output(&self, output: &str) -> Vec<String> {
        let cleaned = if self.strip_ansi {
            String::from_utf8_lossy(&strip_ansi_escapes::strip(output)).to_string()
        } else {
            output.to_string()
        };

        let trimmed = cleaned.trim();

        // Try JSON array format: ["model1", "model2"]
        if trimmed.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) {
                return parsed;
            }
            // Try JSON object format: {"models": ["model1", "model2"]}
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if let Some(arr) = parsed.get("models").and_then(|v| v.as_array()) {
                    return arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
                }
            }
        }

        // Try JSON object format: {"models": ["model1", "model2"]}
        if trimmed.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if let Some(arr) = parsed.get("models").and_then(|v| v.as_array()) {
                    return arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
                }
            }
        }

        // Provider-specific parsing
        // opencode: single-line space-separated -> all tokens are models
        // ollama: tabular (NAME ID SIZE MODIFIED) -> only first column (NAME)
        // gemini/others: fallback to first column per line
        let is_opencode = self.id == "opencode";

        // Newline-separated list
        // Table format (e.g., Ollama list) or newline-separated list
        // Skip header starting with "NAME"
        let mut lines = cleaned.lines();
        let first = lines.next();
        let has_header = if let Some(l) = first {
            l.trim_start().starts_with("NAME")
        } else {
            false
        };
        let lines_iter = if has_header { lines } else { cleaned.lines() };
        let models: Vec<String> = lines_iter
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                if is_opencode {
                    // opencode: space-separated on one line -> all tokens
                    line.split_whitespace().map(|s| s.to_string()).collect::<Vec<_>>()
                } else {
                    // ollama/gemini/others: tabular -> only first column
                    line.split_whitespace().next().map(|s| s.to_string()).into_iter().collect::<Vec<_>>()
                }
            })
            .flatten()
            .filter(|s| !s.is_empty())
            .collect();
        if !models.is_empty() {
            return models;
        }
        // Fallback: newline-separated list
        cleaned
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| line.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// Static version of execute_cmd_inner for use in blocking tasks
fn execute_cmd_static(bin: &str, args: &[String]) -> Result<std::process::Output, anyhow::Error> {
    // Try direct path
    if std::path::Path::new(bin).exists() {
        tracing::debug!("Executing via direct path: {}", bin);
        return Ok(Command::new(bin)
            .args(args)
            .output()?);
    }

    // Windows: try extensions FIRST (prefer .cmd over extensionless)
    if cfg!(target_os = "windows") {
        for ext in &[".cmd", ".bat", ".exe", ".ps1"] {
            if bin.to_lowercase().ends_with(ext) {
                continue;
            }
            let candidate = format!("{}{}", bin, ext);
            if which::which(&candidate).is_ok() {
                tracing::debug!("Executing via PATH with ext: {}", candidate);
                // .cmd/.bat/.ps1 files need shell execution on Windows
                if ext == &".cmd" || ext == &".bat" || ext == &".ps1" {
                    return Ok(Command::new("cmd")
                        .args(["/C"])
                        .arg(&candidate)
                        .args(args)
                        .output()?);
                }
                return Ok(Command::new(&candidate)
                    .args(args)
                    .output()?);
            }
        }
    }

    // Try PATH search (for non-Windows or if no extension found)
    if which::which(bin).is_ok() {
        tracing::debug!("Executing via PATH: {}", bin);
        return Ok(Command::new(bin)
            .args(args)
            .output()?);
    }

    // Windows: try extensions again as fallback (redundant but safe)
    if cfg!(target_os = "windows") {
        for ext in &[".cmd", ".bat", ".exe", ".ps1"] {
            if bin.to_lowercase().ends_with(ext) {
                continue;
            }
            let candidate = format!("{}{}", bin, ext);
            if which::which(&candidate).is_ok() {
                tracing::debug!("Executing via PATH with ext (fallback): {}", candidate);
                if ext == &".cmd" || ext == &".bat" || ext == &".ps1" {
                    return Ok(Command::new("cmd")
                        .args(["/C"])
                        .arg(&candidate)
                        .args(args)
                        .output()?);
                }
                return Ok(Command::new(&candidate)
                    .args(args)
                    .output()?);
            }
        }
    }

    Err(anyhow::anyhow!("Binary not found: {}", bin))
}

/// Static version of parse_models_output for use in blocking tasks
fn parse_models_output_static(output: &str, provider_id: &str) -> Vec<String> {
    let cleaned = String::from_utf8_lossy(&strip_ansi_escapes::strip(output)).to_string();
    let trimmed = cleaned.trim();

    // Try JSON array format: ["model1", "model2"]
    if trimmed.starts_with('[') {
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) {
            return parsed;
        }
        // Try JSON object format: {"models": ["model1", "model2"]}
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(arr) = parsed.get("models").and_then(|v| v.as_array()) {
                return arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
            }
        }
    }

    // Try JSON object format: {"models": ["model1", "model2"]}
    if trimmed.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(arr) = parsed.get("models").and_then(|v| v.as_array()) {
                return arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect();
            }
        }
    }

    // Provider-specific parsing
    // opencode: single-line space-separated -> all tokens are models
    // ollama: tabular (NAME ID SIZE MODIFIED) -> only first column (NAME)
    // gemini/others: fallback to first column per line
    let is_opencode = provider_id == "opencode";

    // Newline-separated list
    // Table format (e.g., Ollama list) or newline-separated list
    // Skip header starting with "NAME"
    let mut lines = cleaned.lines();
    let first = lines.next();
    let has_header = if let Some(l) = first {
        l.trim_start().starts_with("NAME")
    } else {
        false
    };
    let lines_iter = if has_header { lines } else { cleaned.lines() };
    let models: Vec<String> = lines_iter
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            if is_opencode {
                // opencode: space-separated on one line -> all tokens
                line.split_whitespace().map(|s| s.to_string()).collect::<Vec<_>>()
            } else {
                // ollama/gemini/others: tabular -> only first column
                line.split_whitespace().next().map(|s| s.to_string()).into_iter().collect::<Vec<_>>()
            }
        })
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    if !models.is_empty() {
        return models;
    }
    // Fallback: newline-separated list
    cleaned
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Strip all ANSI escape codes from text
pub fn strip_ansi_codes(text: &str) -> String {
    String::from_utf8_lossy(&strip_ansi_escapes::strip(text)).to_string()
}

pub mod ollama_native;
pub mod bridge;
pub mod ollama_cli;

use crate::provider::bridge::{BridgeConfig, create_bridge_factory_v2};
use crate::bridge::BridgeClient;

/// Maximum time to wait for a CLI turn before killing the bridge session.
/// Default: 120s (reduced from 300s to fail faster on free-tier quota issues).
/// Override with `AGENTGATE_BRIDGE_TIMEOUT_SECS`.
static BRIDGE_TURN_TIMEOUT_SECS_OVERRIDE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

pub fn set_bridge_turn_timeout_secs(secs: u64) {
    if secs > 0 {
        let _ = BRIDGE_TURN_TIMEOUT_SECS_OVERRIDE.set(secs);
    }
}

pub fn bridge_turn_timeout() -> std::time::Duration {
    let secs = std::env::var("AGENTGATE_BRIDGE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .or_else(|| BRIDGE_TURN_TIMEOUT_SECS_OVERRIDE.get().copied())
        .unwrap_or(120u64);
    std::time::Duration::from_secs(secs)
}



/// Render an OpenAI conversation into a single prompt for CLI agents.
///
/// Unlike a naive `content.join("\n")`, this keeps system instructions,
/// assistant tool calls, and `role:"tool"` results so a resumed/replayed run
/// can continue correctly (spec §7.5, §11.2).
/// FIX-TOOL-AVAILABILITY-NOTE: appended to rendered prompts (bridge + native)
/// to counter stale assistant claims in long histories ("no local exec tool,
/// run this manually in PowerShell") that make the model refuse working
/// bridged tools (ExecCommand/Read/Glob/...) turn after turn.
const TOOL_AVAILABILITY_NOTE: &str = "\n\n[runtime_note] Use only tools listed in this request, with exact schema. Call local tools for local workspace paths; do not use remote/VPS tools for local paths. ExecCommand uses cmd (shell string) only, no workdir param, cwd not persistent (use absolute paths). Do not simulate tool calls/results; only claim success after real tool result. If tool output is truncated, re-read by range/grep instead of rewriting. Keep response focused on the user's latest request.";

/// FIX-FALSE-CLAIM-SCRUB: stale assistant turns that falsely claim local
/// tools are unavailable ("Tidak ada tool execCommand lokal…", "Tak bisa
/// eksekusi lokal", "jalankan manual di PowerShell") poison every later
/// rendered prompt — the model pattern-matches its own prior refusal
/// instead of the actual tool list. Replace such rendered content with a
/// neutral placeholder (original client history is untouched).
fn is_false_tool_unavailability_claim(text: &str) -> bool {
    let l = text.to_lowercase();
    const PATTERNS: &[&str] = &[
        "tidak ada tool `execcommand`",
        "tidak ada tool execcommand",
        "no local exec tool",
        "tak bisa eksekusi lokal",
        "tidak bisa eksekusi lokal",
        "tool tersedia hanya untuk vps",
        "hanya lewat vps",
        "jalankan manual di powershell",
        "paste langsung di powershell",
        "this is a conversational ai environment",
        "bukan ide/terminal lokal",
    ];
    PATTERNS.iter().any(|p| l.contains(p))
}

const FALSE_CLAIM_PLACEHOLDER: &str = "[assistant message omitted: incorrect claim that local tools are unavailable]";

/// FIX-PATH-HISTORY: extract absolute paths mentioned anywhere in the
/// conversation (user text, assistant tool-call arguments, tool results),
/// de-duplicated in first-seen order. Session scratch dirs are excluded.
fn extract_paths_from_text(text: &str, out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>) {
    use regex::Regex;
    use std::sync::OnceLock;
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"(?:[A-Za-z]:\\[^\s"'`<>|*?]+|(?:/project-ai|/root|/home|/tmp|/srv|/opt|/var|/etc|/usr)/[^\s"'`<>|*?]*|~/[^\s"'`<>|*?]+)"#)
            .expect("valid path history regex")
    });
    for m in re.find_iter(text) {
        let p = m.as_str().trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}'));
        if p.len() < 3 {
            continue;
        }
        let low = p.to_lowercase();
        if low.contains("aionrs-temp") || low.contains("agentgate\\sessions") || low.contains("agentgate-shim-tools") {
            continue;
        }
        if seen.insert(low) {
            out.push(p.to_string());
        }
    }
}

fn extract_path_history(messages: &[crate::types::ChatMessage]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for msg in messages {
        if let Some(c) = &msg.content {
            extract_paths_from_text(c, &mut out, &mut seen);
        }
        if let Some(calls) = &msg.tool_calls {
            for call in calls {
                extract_paths_from_text(&call.function.arguments, &mut out, &mut seen);
            }
        }
    }
    out
}

/// Build the bounded `[path_history]` block (newest paths kept within cap).
fn build_path_history_block(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    const CAP: usize = 2048;
    let mut chosen: Vec<&String> = Vec::new();
    let mut used = 0usize;
    for p in paths.iter().rev() {
        let cost = p.len() + 3;
        if used + cost > CAP {
            break;
        }
        used += cost;
        chosen.push(p);
    }
    chosen.reverse();
    if chosen.is_empty() {
        return None;
    }
    Some(format!(
        "[path_history]\n{}",
        chosen.iter().map(|p| format!("- {}", p)).collect::<Vec<_>>().join("\n")
    ))
}

/// A user-role message that carries a real instruction, as opposed to an
/// AionUI compaction/continuation summary blob, which must never be pinned
/// or treated as the current task.
pub(crate) fn is_genuine_user_instruction(content: Option<&str>) -> bool {
    let c = match content {
        Some(c) => c.trim(),
        None => return false,
    };
    if c.is_empty() {
        return false;
    }
    if c.starts_with("[Conversation compacted]")
        || c.starts_with("This session is being continued from a previous conversation")
    {
        return false;
    }
    true
}

/// Build the message slice handed to the CLI renderer.
///
/// Resumed CLI sessions normally receive only the delta after the last
/// Assistant message (the CLI already holds prior context). Two failure
/// modes made the model redo older prompts instead of the newest one:
///
/// 1. **Interrupted turn**: the client aborted a turn and sent a new prompt,
///    so the delta contains two genuine user instructions with no Assistant
///    reply between them. The older (unanswered) prompt is superseded by the
///    newest one and is dropped, with an explicit system note.
/// 2. **Stale resumed session** (model switch back/forth): the CLI session
///    for this model last processed the conversation several prompts ago.
///    The delta is widened to include up to two previous answered exchanges
///    so the stale session still sees recent context.
///
/// Answered user prompts (Assistant reply between them) are always kept.
pub(crate) fn cli_render_messages(
    messages: &[crate::types::ChatMessage],
    resumed_cli: bool,
) -> Vec<crate::types::ChatMessage> {
    use crate::types::MessageRole;
    let last_assistant = messages
        .iter()
        .rposition(|m| matches!(m.role, MessageRole::Assistant));
    let mut start = 0usize;
    if resumed_cli {
        let delta_start = match last_assistant {
            Some(idx) if idx + 1 < messages.len() => idx + 1,
            _ => 0,
        };
        start = delta_start;
        // Only widen when the delta carries a new genuine user instruction;
        // a pure tool-result continuation keeps the narrow delta.
        let delta_has_new_user = messages[delta_start..].iter().any(|m| {
            matches!(m.role, MessageRole::User)
                && is_genuine_user_instruction(m.content.as_deref())
        });
        if delta_has_new_user {
            if let Some(la) = last_assistant {
                let mut cur = la;
                for _ in 0..2 {
                    match messages[..cur].iter().rposition(|m| {
                        matches!(m.role, MessageRole::User)
                            && is_genuine_user_instruction(m.content.as_deref())
                    }) {
                        Some(u) => {
                            start = u;
                            if u == 0 {
                                break;
                            }
                            cur = u;
                        }
                        None => break,
                    }
                }
                // Bound widening to at most 24 messages before the delta.
                let floor = delta_start.saturating_sub(24);
                if start < floor {
                    start = floor;
                }
            }
        }
    }
    let slice = &messages[start..];
    // Drop superseded genuine user prompts: a genuine user instruction that
    // is followed by another genuine user instruction before any Assistant
    // reply was interrupted (its turn never completed) and is superseded by
    // the newest prompt.
    let genuine_positions: Vec<usize> = slice
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            matches!(m.role, MessageRole::User)
                && is_genuine_user_instruction(m.content.as_deref())
        })
        .map(|(i, _)| i)
        .collect();
    let mut drop_idx: Vec<usize> = Vec::new();
    for w in genuine_positions.windows(2) {
        let (a, b) = (w[0], w[1]);
        let assistant_between = slice[a + 1..b]
            .iter()
            .any(|m| matches!(m.role, MessageRole::Assistant));
        if !assistant_between {
            drop_idx.push(a);
        }
    }
    let dropped_any = !drop_idx.is_empty();
    let mut out: Vec<crate::types::ChatMessage> = slice
        .iter()
        .enumerate()
        .filter(|(i, _)| !drop_idx.contains(i))
        .map(|(_, m)| m.clone())
        .collect();
    if dropped_any {
        out.insert(0, crate::types::ChatMessage::text("system", "[system] Note: one or more earlier user prompts in this conversation were interrupted before completion and are superseded by the latest user instruction. Work on the latest user instruction only; do not resume superseded prompts."));
    }
    out
}

/// Compact `[recent actions before window]` block: the last tool executions
/// from the dropped prefix (name + argument preview + short result preview),
/// so the model can see which steps are already done instead of restarting
/// the task or inventing progress. Bounded to the last 8 executions / ~2 KB.
fn build_recent_actions_block(prefix: &[crate::types::ChatMessage]) -> Option<String> {
    use crate::types::MessageRole;
    use std::collections::HashMap;

    let mut results: HashMap<String, String> = HashMap::new();
    for m in prefix.iter().filter(|m| matches!(m.role, MessageRole::Tool)) {
        if let (Some(id), Some(content)) = (m.tool_call_id.as_deref(), m.content.as_deref()) {
            let one_line = content.split_whitespace().collect::<Vec<_>>().join(" ");
            let preview = if one_line.starts_with("[Tool result cleared") {
                "(cleared by client)".to_string()
            } else {
                clip(&one_line, 160).to_string()
            };
            results.entry(id.to_string()).or_insert(preview);
        }
    }
    let mut entries: Vec<String> = Vec::new();
    for m in prefix.iter().filter(|m| matches!(m.role, MessageRole::Assistant)) {
        if let Some(calls) = m.tool_calls.as_deref() {
            for call in calls {
                let args = call.function.arguments.split_whitespace().collect::<Vec<_>>().join(" ");
                let res = match results.get(&call.id) {
                    Some(r) if !r.is_empty() => format!(" -> {}", r),
                    _ => String::new(),
                };
                entries.push(format!("- {}({}){}", call.function.name, clip(&args, 140), res));
            }
        }
    }
    if entries.is_empty() {
        return None;
    }
    let keep_from = entries.len().saturating_sub(8);
    let body = entries[keep_from..].join("\n");
    Some(format!("[recent actions before window]\n{}", clip(&body, 2048)))
}

/// FIX-SESSION-HISTORY-POINTER: derive the on-disk location of the full
/// AionUI conversation history from the client cwd hint
/// (`...\aionrs-temp-<id>`) so the model can search older messages itself
/// when they fall outside the token-saver history window. Returns None
/// when the cwd does not look like an AionUI temp conversation dir.
fn session_history_pointer(cwd_hint: &str) -> Option<String> {
    let marker = "aionrs-temp-";
    let idx = cwd_hint.find(marker)?;
    let id: String = cwd_hint[idx + marker.len()..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if id.is_empty() {
        return None;
    }
    let home = dirs::home_dir()?;
    let state = home
        .join("AppData")
        .join("Roaming")
        .join("AionUi")
        .join("aionui")
        .join("aionrs-sessions")
        .join("sessions")
        .join(&id)
        .join("state.json");
    Some(format!(
        "[session_history]\nFull conversation history for this session is stored at: {}\nIf a detail you need is not in the visible messages above, search that file with your local file tools (Read/Grep/ExecCommand) instead of asking the user to repeat it.",
        state.display()
    ))
}

pub fn render_conversation(
    messages: &[crate::types::ChatMessage],
    max_prompt_chars: Option<usize>,
    max_result_bytes: Option<usize>,
    max_history_messages: Option<usize>,
) -> String {
    use crate::types::MessageRole;

    // One cumulative budget for the WHOLE rendered prompt. Previously only
    // user/assistant *content* was charged; tool-call arguments (110 KB in the
    // field) and every tool result (up to 256 KB each) were appended verbatim,
    // so replay prompts grew without bound until the 120 s turn timeout.
    let budget = max_prompt_chars.unwrap_or(24_000);
    // A single giant result must not crowd out the rest of the conversation.
    let per_part = max_result_bytes.unwrap_or(32768).min(16_384);
    let history_window = max_history_messages.unwrap_or(0);
    // FIX-WINDOW-SNAP: a raw last-N cut often starts mid tool-exchange (an
    // orphan tool result whose Assistant call is outside the window) and can
    // drop the current user instruction entirely, leaving the model to guess
    // the next step or simulate progress. Snap the start back to a clean
    // boundary: never begin on a Tool result, and extend (bounded) to include
    // the latest genuine user instruction so it stays visible in-flow. The
    // byte budget below remains the ultimate bound.
    let mut window_start_idx = if history_window > 0 {
        messages.len().saturating_sub(history_window)
    } else {
        0
    };
    if history_window > 0 && window_start_idx > 0 {
        while window_start_idx > 0 && matches!(messages[window_start_idx].role, MessageRole::Tool) {
            window_start_idx -= 1;
        }
        let extend_cap = history_window.saturating_mul(2).max(history_window + 8);
        if let Some(rel) = messages[..window_start_idx]
            .iter()
            .rposition(|m| matches!(m.role, MessageRole::User) && is_genuine_user_instruction(m.content.as_deref()))
        {
            if window_start_idx - rel <= extend_cap {
                window_start_idx = rel;
            }
        }
    }
    let windowed_messages: &[crate::types::ChatMessage] = &messages[window_start_idx..];

    // FIX-CONTEXT-PIN: in long sessions the last-N window drops the original
    // user task, leaving only a [tool result] block as the newest context.
    // Weak free models then echo the raw tool output as their final answer
    // and the turn stops ("raw content, connection cut, nothing continues").
    // Pin the first user task (bounded clip) into the rendered prompt and
    // reserve budget for both the pin and the continuation nudge below.
    // Pin the LATEST genuine user instruction dropped by the window (not the
    // first one: in long multi-task sessions the first user message is stale
    // or an AionUI compaction summary, which actively misleads the model
    // into reviving an old task or simulating the conversation format).
    let has_genuine_user_in_window = windowed_messages
        .iter()
        .any(|m| matches!(m.role, MessageRole::User) && is_genuine_user_instruction(m.content.as_deref()));
    let pinned_task: Option<String> = if window_start_idx > 0 && !has_genuine_user_in_window {
        messages[..window_start_idx]
            .iter()
            .rev()
            .find(|m| matches!(m.role, MessageRole::User) && is_genuine_user_instruction(m.content.as_deref()))
            .and_then(|m| m.content.as_deref())
            .map(|c| format!("[user task]\n{}", clip_head_tail(c.trim(), 4096)))
    } else {
        None
    };
    // Step continuity for the dropped prefix (see build_recent_actions_block).
    let recent_actions_block = build_recent_actions_block(&messages[..window_start_idx]);
    // FIX-SYSTEM-FORWARD (bridge): forward client/AionUI assistant system
    // messages (clipped, budget-reserved, pinned like the user task) instead
    // of dropping them. Dropping made assistant config (language, rule
    // lists) silently ignored when routed through agentgate.
    let pinned_system: Option<String> = {
        let joined = messages.iter()
            .filter(|m| matches!(m.role, MessageRole::System))
            .filter_map(|m| m.content.as_deref().map(|c| c.trim()).filter(|c| !c.is_empty()))
            .map(|c| c.to_string())
            .collect::<Vec<String>>()
            .join("\n\n");
        if joined.is_empty() {
            None
        } else {
            Some(format!("[system]\n{}", clip_head_tail(&joined, 8192)))
        }
    };
    // FIX-PATH-HISTORY: bounded index of every absolute path mentioned in
    // the conversation, so the model can find paths again even when the
    // history window (token saver) has dropped the messages containing them.
    let path_history_block = build_path_history_block(&extract_path_history(messages));
    let continue_nudge: Option<&str> = match messages.last() {
        Some(m) if matches!(m.role, MessageRole::Tool) => Some(
            "\n\n[system] Continue the user's task using the tool result above. Do not repeat raw tool output as your final answer; analyze it and continue.",
        ),
        _ => None,
    };
    let reserved = pinned_task.as_ref().map(|p| p.len() + 2).unwrap_or(0)
        + pinned_system.as_ref().map(|p| p.len() + 2).unwrap_or(0)
        + recent_actions_block.as_ref().map(|p| p.len() + 2).unwrap_or(0)
        + path_history_block.as_ref().map(|p| p.len() + 2).unwrap_or(0)
        + continue_nudge.map(|n| n.len()).unwrap_or(0)
        + TOOL_AVAILABILITY_NOTE.len();

    // Blocks are built 1:1 against non-System windowed messages; track each
    // block's windowed position so the latest genuine user instruction can be
    // protected from budget eviction (below).
    let mut blocks: Vec<String> = Vec::new();
    let mut block_positions: Vec<usize> = Vec::new();
    for (pos, msg) in windowed_messages.iter().enumerate() {
        let block = match msg.role {
            // System messages are collected separately as pinned_system
            // (FIX-SYSTEM-FORWARD) and emitted once at the top, not per-block.
            MessageRole::System => continue,
            MessageRole::User => {
                let Some(content) = msg.content.as_deref().map(|c| c.trim()).filter(|c| !c.is_empty()) else {
                    continue;
                };
                format!("[user]\n{}", content)
            }
            MessageRole::Assistant => {
                let mut parts: Vec<String> = Vec::new();
                if let Some(calls) = msg.tool_calls.as_deref() {
                    for call in calls {
                        parts.push(format!(
                            "[assistant tool_call id={} name={}]\n{}",
                            call.id,
                            call.function.name,
                            clip_head_tail(&call.function.arguments, per_part)
                        ));
                    }
                }
                if let Some(content) = msg.content.as_deref().filter(|c| !c.trim().is_empty()) {
                    // FIX-FALSE-CLAIM-SCRUB: replace stale false
                    // tool-unavailability claims so they stop poisoning
                    // later turns (see is_false_tool_unavailability_claim).
                    let rendered = if is_false_tool_unavailability_claim(content) {
                        FALSE_CLAIM_PLACEHOLDER
                    } else {
                        content.trim()
                    };
                    parts.push(format!("[assistant]\n{}", rendered));
                }
                if parts.is_empty() {
                    continue;
                }
                parts.join("\n")
            }
            MessageRole::Tool => {
                let raw = msg.content.as_deref().unwrap_or("");
                // The client sometimes replaces tool results with a
                // "[Tool result cleared]" placeholder before the request
                // reaches us. Render that explicitly: a bare placeholder
                // leaves the model blind and it stalls re-investigating
                // session files instead of re-running the tool narrowly.
                let content = if raw.trim().starts_with("[Tool result cleared") {
                    "[cleared by the client before this request - the original output is unavailable here; re-run the tool with a narrower scope (limit/range/grep) if you still need it]".to_string()
                } else {
                    clip_head_tail(raw, per_part)
                };
                format!(
                    "[tool result id={} name={}]\n{}",
                    msg.tool_call_id.as_deref().unwrap_or(""),
                    msg.name.as_deref().unwrap_or(""),
                    content
                )
            }
        };
        blocks.push(block);
        block_positions.push(pos);
    }

    // FIX-PROTECT-INSTRUCTION: the latest genuine user instruction inside
    // the window must survive budget packing. Extending the window to it is
    // not enough - giant tool results packed newest-first can evict it
    // again, leaving the model with no task at all.
    let latest_user_pos = windowed_messages
        .iter()
        .rposition(|m| matches!(m.role, MessageRole::User) && is_genuine_user_instruction(m.content.as_deref()));
    let protected_block_idx = latest_user_pos
        .and_then(|pos| block_positions.iter().position(|&p| p == pos));
    let protected_cost = protected_block_idx.map(|bi| blocks[bi].len() + 1).unwrap_or(0);

    // Walk from newest to oldest so the most recent context always survives a
    // truncation (the old code broke out of a forward loop and dropped the
    // tail, i.e. exactly the messages that mattered).
    let mut start = blocks.len();
    let mut used = reserved + protected_cost;
    for (i, block) in blocks.iter().enumerate().rev() {
        if Some(i) == protected_block_idx {
            // Cost already reserved up front; always survives packing.
            start = i;
            continue;
        }
        let cost = block.len() + 1; // +1 for the joining newline
        if used + cost <= budget {
            used += cost;
            start = i;
        } else {
            break;
        }
    }

    let dropped_by_window = messages.len().saturating_sub(windowed_messages.len());
    let protected_separate_idx = protected_block_idx.filter(|&bi| bi < start);
    let dropped_total = (dropped_by_window + start)
        .saturating_sub(if protected_separate_idx.is_some() { 1 } else { 0 });
    let mut out = String::with_capacity(used + 128);
    if dropped_total > 0 {
        out.push_str(&format!(
            "[... {} earlier messages omitted (history_window={}, prompt_budget={} bytes)]\n\n",
            dropped_total, history_window, budget
        ));
    }
    if let Some(pinned) = &pinned_task {
        out.push_str(pinned);
        out.push_str("\n\n");
    }
    if let Some(pinned) = &pinned_system {
        out.push_str(pinned);
        out.push_str("\n\n");
    }
    if let Some(block) = &recent_actions_block {
        out.push_str(block);
        out.push_str("\n\n");
    }
    if let Some(block) = &path_history_block {
        out.push_str(block);
        out.push_str("\n\n");
    }
    if let Some(bi) = protected_separate_idx {
        out.push_str(&blocks[bi]);
        out.push_str("\n\n");
    }
    if start < blocks.len() {
        // A single newest block can still exceed the budget on its own.
        let mut first = blocks[start].clone();
        if first.len() > budget {
            first = format!("{}...[truncated]", clip(&first, budget.saturating_sub(16)));
        }
        out.push_str(&first);
        for block in &blocks[start + 1..] {
            out.push('\n');
            out.push_str(block);
        }
    }
    if let Some(nudge) = continue_nudge {
        out.push_str(nudge);
    }
    out.push_str(TOOL_AVAILABILITY_NOTE);
    out
}

/// Truncate `content` to at most `limit` bytes without splitting a UTF-8 char.
fn clip(content: &str, limit: usize) -> &str {
    if content.len() <= limit {
        return content;
    }
    let mut end = limit.min(content.len());
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    &content[..end]
}

/// Head+tail clip with an explicit middle-truncation marker. A plain
/// prefix cut is actively misleading for file/log contents: the model sees
/// a file ending mid-function and concludes the file is syntactically
/// broken (missing closing braces), then dumps its partial view back as
/// text instead of using tools. Keeping the tail preserves closing
/// structure, and the marker tells the model content was cut, not corrupted.
fn clip_head_tail(content: &str, limit: usize) -> String {
    if content.len() <= limit {
        return content.to_string();
    }
    let tail_len = limit / 3;
    let head_len = limit - tail_len;
    let head = clip(content, head_len);
    let mut tail_start = content.len() - tail_len;
    while tail_start < content.len() && !content.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail = &content[tail_start..];
    let missing = content.len() - head.len() - tail.len();
    format!("{head}\n...[truncated {missing} bytes in middle; re-read specific ranges if needed]...\n{tail}")
}

/// Prompt instructions for CLIs/models without native tool calling
/// (`prompt_tools_fallback = true`, spec_ollama-cli.md).
fn tool_prompt_instructions(tools: &[crate::types::ToolDefinition]) -> String {
    let mut out = String::from("\n\n[available tools]\n");
    for tool in tools {
        out.push_str(&format!(
            "- {}: {}\n  parameters: {}\n",
            tool.function.name,
            tool.function.description.clone().unwrap_or_default(),
            tool.function
                .parameters
                .clone()
                .unwrap_or_else(|| serde_json::json!({"type": "object"}))
        ));
    }
    out.push_str(
        "\nIf you need to call a tool, reply ONLY with a JSON object like:\n\
         {\"tool_calls\":[{\"name\":\"tool_name\",\"arguments\":{...}}]}\n",
    );
    out
}

/// A CLI provider that uses the bridge architecture (MCP bridge to Device A).
/// Used for OpenCode, Gemini, and Claude CLI agents per spec_tooling.md.
/// A cached provider session with its creation time, so keep_alive sessions
/// can be expired instead of accumulating live CLI child processes forever.
struct PersistentSession {
    session: Arc<dyn crate::provider::bridge::BridgeSession + Send + Sync>,
    created_at: std::time::Instant,
}

/// FIX-ORPHAN-CLI: if the streaming future is aborted (client cancel in
/// AionUI -> service calls `provider_task.abort()`), the inline cleanup after
/// the event loop never runs and the keep-alive CLI child keeps generating
/// against the upstream provider (observed as 9Router activity after the UI
/// disconnected). This guard closes the session on drop unless disarmed once
/// the normal completion-cleanup task has been spawned.
struct StreamSessionCleanupGuard {
    session: Option<Arc<dyn crate::provider::bridge::BridgeSession + Send + Sync>>,
    persistent_sessions: Option<Arc<tokio::sync::RwLock<HashMap<String, PersistentSession>>>>,
    session_id: String,
    keep_alive: bool,
    armed: bool,
}

impl Drop for StreamSessionCleanupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(session) = self.session.take() else { return };
        let persistent = self.persistent_sessions.take();
        let sid = self.session_id.clone();
        let keep_alive = self.keep_alive;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                // Always close on abort/disconnect. Preserving a keep-alive session here
                // leaks the CLI child (e.g. opencode -> 9router) when the client disconnected
                // mid-turn but the child is still generating upstream.
                if let Some(map) = persistent {
                    let mut sessions = map.write().await;
                    sessions.remove(&sid);
                }
                tracing::info!(
                    target: "bridge.cli",
                    session_id = %sid,
                    keep_alive,
                    "stream aborted/disconnected; closing CLI session (orphan guard)"
                );
                let _ = session.close().await;
            });
        }
    }
}

/// Maximum number of persistent provider sessions kept alive. Beyond this,
/// the oldest sessions are closed to bound memory / child-process count.
/// Override with AGENTGATE_MAX_PERSISTENT_SESSIONS for constrained nodes.
fn max_persistent_sessions() -> usize {
    std::env::var("AGENTGATE_MAX_PERSISTENT_SESSIONS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(4)
}

/// True when the error is an OS broken pipe (a CLI child's stdin closed).
fn is_pipe_broken(err: &anyhow::Error) -> bool {
    matches!(
        crate::transport::classify_message(&err.to_string()),
        crate::transport::TransportErrorClass::BrokenPipe
    )
}

pub struct BridgeCliProvider {
    pub id: String,
    pub bin: Option<String>,
    pub models_cmd: Option<Vec<String>>,
    pub models: Vec<String>,
    pub is_available: bool,
    factory: Box<dyn crate::provider::bridge::BridgeProviderFactory + Send + Sync>,
    /// Bridge server used to register MCP sessions for each run (spec §9.2).
    bridge: Option<Arc<crate::bridge::BridgeServer>>,
    keep_alive: Option<String>,
    prompt_tools_fallback: bool,
    /// Transport type: "http" (default) or "stdio_shim"
    transport: Option<String>,
    /// Isolation config for selective tool disabling (TB-TOOL-02)
    isolation_config: crate::config::IsolationConfig,
    /// Merge host opencode.json MCP servers into injected bridge config.
    passthrough_host_mcp: bool,
    passthrough_mcp_allowlist: Vec<String>,
    passthrough_mcp_denylist: Vec<String>,
    allow_client_mcp: bool,
    /// Tool injection limits (QUOTA-01)
    limits: crate::config::LimitsConfig,
    /// Cache rendered/normalized tool schemas by request tools fingerprint.
    tool_schema_cache: std::sync::Mutex<std::collections::HashMap<u64, Vec<crate::bridge::ToolSchema>>>,
    /// Cache of persistent sessions (keyed by session_id) for keep_alive mode.
    /// When keep_alive is enabled, sessions are stored here instead of being closed.
    /// Using Arc to allow cloning and sharing sessions across requests.
    persistent_sessions: Arc<RwLock<HashMap<String, PersistentSession>>>,
    /// Parsed keep_alive duration (default 600s when config uses a boolean).
    keep_alive_ttl: std::time::Duration,
    /// Cache of OpenCode CLI conversation session ids (e.g. `ses_...`) captured
    /// from CLI events, keyed by the agentgate session id. Value is
    /// `(cli_session_id, model, stored_at)`. Used to resume the same CLI
    /// conversation via `--session` on the next spawn. Deliberately NOT tied
    /// to `keep_alive`: the `opencode run` child is one-shot and exits after
    /// each turn, so process reuse rarely applies, while `--session` resume
    /// only needs the id. Bounded by cap + TTL in `remember_opencode_session`.
    persistent_opencode_sessions: Arc<RwLock<HashMap<(String, String), (String, std::time::Instant)>>>,
    /// Limits for prompt rendering
    max_prompt_chars: usize,
    max_result_bytes: usize,
    max_history_messages: usize,
    pub runtime_ctx: Option<RuntimeContext>,
}

/// Parse a keep_alive value into a duration. Accepts "10m", "600s", "600",
/// or the legacy booleans "true"/"1" (default 10 minutes).
fn parse_keep_alive_ttl(value: Option<&str>) -> std::time::Duration {
    let default = std::time::Duration::from_secs(600);
    let Some(raw) = value else { return default };
    let v = raw.trim().to_ascii_lowercase();
    if v.is_empty() || matches!(v.as_str(), "true" | "1" | "yes" | "on") {
        return default;
    }
    let (num, unit) = if let Some(n) = v.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = v.strip_suffix('s') {
        (n, 1u64)
    } else {
        (v.as_str(), 1u64)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .map(|n| std::time::Duration::from_secs(n.saturating_mul(unit)))
        .unwrap_or(default)
}

impl BridgeCliProvider {
    /// Cache a persistent session, first evicting sessions older than
    /// `keep_alive_ttl` and then the oldest ones beyond `MAX_PERSISTENT_SESSIONS`.
    /// This bounds live CLI child processes / memory under sustained load.
    async fn store_persistent_session(
        &self,
        id: String,
        session: Arc<dyn crate::provider::bridge::BridgeSession + Send + Sync>,
    ) {
        let mut sessions = self.persistent_sessions.write().await;
        let now = std::time::Instant::now();
        let expired: Vec<String> = sessions
            .iter()
            .filter(|(_, p)| now.duration_since(p.created_at) >= self.keep_alive_ttl)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(old) = sessions.remove(&key) {
                tracing::info!(target: "bridge.session", session = %key, "evicting expired keep_alive session");
                let _ = old.session.close().await;
            }
        }
        while sessions.len() >= max_persistent_sessions() {
            let oldest = sessions
                .iter()
                .min_by_key(|(_, p)| p.created_at)
                .map(|(k, _)| k.clone());
            let Some(key) = oldest else { break };
            if let Some(old) = sessions.remove(&key) {
                tracing::info!(target: "bridge.session", session = %key, "evicting LRU keep_alive session (cap reached)");
                let _ = old.session.close().await;
            }
        }
        sessions.insert(id, PersistentSession { session, created_at: now });
    }

    /// FIX-SESSION-LONGEVITY: refresh a reused session's TTL timestamp so
    /// an actively-used conversation is not evicted mid-flight by the
    /// created_at-based TTL sweep. Count remains bounded by
    /// max_persistent_sessions()/LRU in store_persistent_session.
    async fn touch_persistent_session(&self, session_id: &str) {
        let mut sessions = self.persistent_sessions.write().await;
        if let Some(p) = sessions.get_mut(session_id) {
            p.created_at = std::time::Instant::now();
        }
    }

    /// Sweep expired keep_alive sessions. Called periodically and on store.
    async fn sweep_expired_persistent_sessions(&self) {
        let mut sessions = self.persistent_sessions.write().await;
        let now = std::time::Instant::now();
        let expired: Vec<String> = sessions
            .iter()
            .filter(|(_, p)| now.duration_since(p.created_at) >= self.keep_alive_ttl)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(old) = sessions.remove(&key) {
                tracing::info!(target: "bridge.session", session = %key, "sweeping expired keep_alive session");
                let _ = old.session.close().await;
            }
        }
    }

    fn spawn_persistent_session_sweeper(
        persistent_sessions: std::sync::Weak<RwLock<HashMap<String, PersistentSession>>>,
        keep_alive_ttl: std::time::Duration,
    ) {
        let interval_secs = std::cmp::max(30, (keep_alive_ttl.as_secs() / 2).max(30));
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
                loop {
                    ticker.tick().await;
                    let Some(sessions_arc) = persistent_sessions.upgrade() else { break; };
                    let now = std::time::Instant::now();
                    let mut sessions = sessions_arc.write().await;
                    let expired: Vec<String> = sessions
                        .iter()
                        .filter(|(_, p)| now.duration_since(p.created_at) >= keep_alive_ttl)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for key in expired {
                        if let Some(old) = sessions.remove(&key) {
                            tracing::info!(target: "bridge.session", session = %key, "sweeping expired keep_alive session (bg)");
                            let _ = old.session.close().await;
                        }
                    }
                }
            });
        }
    }

    pub fn new(
        config: crate::config::ProviderConfig,
        bridge_config: Option<&crate::config::BridgeConfig>,
        limits: Option<&crate::config::LimitsConfig>,
        runtime_ctx: Option<RuntimeContext>,
    ) -> Option<Self> {
        Self::with_bridge(config, None, bridge_config, limits, runtime_ctx)
    }

    /// Create a bridge provider bound to the shared `BridgeServer` so each run
    /// registers its MCP session (id + token) before spawning the CLI.
    pub fn with_bridge(
        config: crate::config::ProviderConfig,
        bridge: Option<Arc<crate::bridge::BridgeServer>>,
        bridge_config: Option<&crate::config::BridgeConfig>,
        limits: Option<&crate::config::LimitsConfig>,
        runtime_ctx: Option<RuntimeContext>,
    ) -> Option<Self> {
        // Determine which bridge factory to use based on provider ID
        let factory = create_bridge_factory_v2(&config.id)?;

        // Get isolation config from bridge config, defaulting to default IsolationConfig
        let isolation_config = bridge_config
            .map(|bc| bc.isolation.clone())
            .unwrap_or_default();
        let passthrough_host_mcp = bridge_config.map(|bc| bc.passthrough_host_mcp).unwrap_or(false);
        let passthrough_mcp_allowlist = bridge_config.map(|bc| bc.passthrough_mcp_allowlist.clone()).unwrap_or_default();
        let passthrough_mcp_denylist = bridge_config.map(|bc| bc.passthrough_mcp_denylist.clone()).unwrap_or_default();
        let allow_client_mcp = bridge_config.map(|bc| bc.allow_client_mcp).unwrap_or(false);

        // Get limits config, defaulting to default LimitsConfig
        let limits = limits.cloned().unwrap_or_default();
        let max_prompt_chars = limits.max_prompt_chars;
        let max_result_bytes = limits.max_result_bytes;
        let max_history_messages = limits.max_history_messages;

        let keep_alive_ttl = parse_keep_alive_ttl(config.keep_alive.as_deref());
        let persistent_sessions = Arc::new(RwLock::new(HashMap::new()));
        if config.keep_alive.is_some() {
            Self::spawn_persistent_session_sweeper(Arc::downgrade(&persistent_sessions), keep_alive_ttl);
        }
        Some(Self {
            id: config.id,
            bin: config.bin.clone(),
            models_cmd: config.models_cmd.clone(),
            models: config.models.clone(),
            is_available: false,
            factory,
            bridge,
            keep_alive: config.keep_alive.clone(),
            keep_alive_ttl,
            prompt_tools_fallback: config.prompt_tools_fallback,
            transport: config.transport.clone(),
            isolation_config,
            passthrough_host_mcp,
            passthrough_mcp_allowlist,
            passthrough_mcp_denylist,
            allow_client_mcp,
            limits,
            tool_schema_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            persistent_sessions,
            persistent_opencode_sessions: Arc::new(RwLock::new(HashMap::new())),
            max_prompt_chars,
            max_result_bytes,
            max_history_messages,
            runtime_ctx,
        })
    }

    /// Register an MCP session for the given tools. Returns `None` when no
    /// bridge server is attached (e.g. unit tests / standalone usage).
    pub async fn register_session(
        &self,
        tools: Vec<crate::bridge::ToolSchema>,
    ) -> Option<(String, String)> {
        self.register_session_with_catalog(tools.clone(), tools, None).await
    }

    pub async fn register_session_with_catalog(
        &self,
        tools: Vec<crate::bridge::ToolSchema>,
        full_catalog: Vec<crate::bridge::ToolSchema>,
        agent_session_id: Option<String>,
    ) -> Option<(String, String)> {
        match &self.bridge {
            Some(bridge) => {
                let n_tools = tools.len();
                let n_catalog = full_catalog.len();
                let (id, token) = bridge
                    .create_session_with_catalog(tools, full_catalog, None, agent_session_id)
                    .await;
                tracing::info!(
                    event = "bridge.tools_list",
                    session = %id,
                    n_tools = n_tools,
                    n_catalog = n_catalog,
                    provider = %self.id
                );
                Some((id, token))
            }
            None => None,
        }
    }

    pub async fn recent_used_for_agent_session(&self, agent_session_id: &str) -> Vec<String> {
        match &self.bridge {
            Some(bridge) => bridge.get_recent_used_for_agent_session(agent_session_id).await,
            None => Vec::new(),
        }
    }

    /// Look up a previously captured OpenCode CLI conversation session id
    /// (e.g. `ses_...`) for an agentgate session keyed under the same model.
    /// Entries are keyed per `(agentgate_session_id, model)`: alternating
    /// models no longer destroy each other's entry (the old evict-on-mismatch
    /// behavior made resume structurally impossible). Only TTL expiry evicts
    /// here; capacity eviction happens per-model in `remember_opencode_session`.
    async fn stored_opencode_session_for_model(&self, agentgate_session_id: &str, model: &str) -> Option<String> {
        const CLI_SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
        let key = (agentgate_session_id.to_string(), model.trim().to_string());
        let mut sessions = self.persistent_opencode_sessions.write().await;
        match sessions.get(&key) {
            Some((sid, stored_at)) if stored_at.elapsed() < CLI_SESSION_TTL => {
                tracing::debug!(event = "cli_session.lookup", session_id = %agentgate_session_id, model = %model, reason = "hit", "stored CLI session hit");
                Some(sid.clone())
            }
            Some((_, _)) => {
                sessions.remove(&key);
                tracing::debug!(event = "cli_session.lookup", session_id = %agentgate_session_id, model = %model, reason = "expired", "stored CLI session expired (TTL)");
                None
            }
            None => {
                tracing::debug!(event = "cli_session.lookup", session_id = %agentgate_session_id, model = %model, reason = "no_entry", "no stored CLI session for session+model");
                None
            }
        }
    }

    /// Remember (or clear) the captured OpenCode CLI conversation session id
    /// for an agentgate session key after a turn completes. Entries are keyed
    /// per `(agentgate_session_id, model)` so alternating models keep both
    /// entries instead of evicting each other. Expired entries are swept on
    /// insert and the oldest entry per model is evicted at capacity, so
    /// long-lived nodes cannot leak memory here.
    async fn remember_opencode_session(&self, agentgate_session_id: &str, opencode_session_id: Option<String>, model: &str) {
        const MAX_STORED_CLI_SESSIONS: usize = 512;
        const CLI_SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
        let model_key = model.trim().to_string();
        let mut sessions = self.persistent_opencode_sessions.write().await;
        match opencode_session_id {
            Some(sid) if !sid.trim().is_empty() => {
                // sweep expired entries across all models
                sessions.retain(|_, (_, stored_at)| stored_at.elapsed() < CLI_SESSION_TTL);
                // enforce capacity: evict oldest entry of THIS model only
                let model_count = sessions.iter().filter(|(k, _)| k.1 == model_key).count();
                if model_count >= MAX_STORED_CLI_SESSIONS {
                    let oldest = sessions
                        .iter()
                        .filter(|(k, _)| k.1 == model_key)
                        .min_by_key(|(_, (_, stored_at))| *stored_at)
                        .map(|(k, _)| k.clone());
                    if let Some(key) = oldest {
                        sessions.remove(&key);
                        tracing::debug!(event = "cli_session.capacity_evict", session_id = %agentgate_session_id, model = %model_key, "capacity evict (per-model)");
                    }
                }
                let key = (agentgate_session_id.to_string(), model_key.clone());
                sessions.insert(key, (sid, std::time::Instant::now()));
                tracing::debug!(event = "cli_session.stored", session_id = %agentgate_session_id, model = %model_key, "stored CLI session");
            }
            _ => {
                let key = (agentgate_session_id.to_string(), model_key.clone());
                sessions.remove(&key);
                tracing::debug!(event = "cli_session.cleared", session_id = %agentgate_session_id, model = %model_key, "cleared stored CLI session");
            }
        }
    }

    /// Check if keep_alive (persistent session) is enabled for this provider.
    pub fn is_keep_alive(&self) -> bool {
        // FIX-SESSION: `keep_alive` is a duration ("10m") or a boolean flag.
        // Any non-empty, non-false value means persistent sessions are enabled.
        match &self.keep_alive {
            Some(val) => {
                let v = val.trim().to_ascii_lowercase();
                !v.is_empty() && v != "false" && v != "0" && v != "off" && v != "none"
            }
            None => false,
        }
    }

    /// Build the MCP tool schemas for this request.
    /// Applies OpenAI-safe name aliasing, `$ref` inlining, and schema
    /// normalization (spec §8) before the schemas are handed to the bridge.
    fn normalize_tool_match_name(name: &str) -> String {
        let n = name.to_ascii_lowercase();
        // mcp__server__tool -> tool (also keep original for matching)
        if let Some(pos) = n.rfind("__") {
            return n[pos+2..].to_string();
        }
        n
    }

    fn prioritize_tool_schemas(
        schemas: Vec<crate::bridge::ToolSchema>,
        prefixes: &[String],
        recent_used: &[String],
        hint_text: &str,
    ) -> Vec<crate::bridge::ToolSchema> {
        if schemas.len() <= 1 {
            return schemas;
        }
        let is_core = |name: &str| {
            let n = name.to_ascii_lowercase();
            let tail = Self::normalize_tool_match_name(&n);
            matches!(n.as_str(),
                "read"|"write"|"edit"|"execcommand"|"grep"|"glob"|"bash"|"shell"|
                "skill_local"|"check_mcp_local"|"list_dir"|"list_files"
            ) || matches!(tail.as_str(),
                "read"|"write"|"edit"|"execcommand"|"grep"|"glob"|"bash"|"shell"|
                "skill_local"|"check_mcp_local"|"list_dir"|"list_files"
            )
        };
        let hint = hint_text.to_lowercase();
        let hint_tokens: Vec<String> = hint
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|t| t.len() >= 3)
            .map(|t| t.to_string())
            .collect();
        let recent_lc: Vec<String> = recent_used.iter().map(|s| s.to_lowercase()).collect();
        let mut scored: Vec<(i32, usize, crate::bridge::ToolSchema)> = Vec::with_capacity(schemas.len());
        for (idx, schema) in schemas.into_iter().enumerate() {
            let name_l = schema.name.to_lowercase();
            let tail = Self::normalize_tool_match_name(&name_l);
            let mut score = 0i32;
            if is_core(&name_l) { score += 1000; }
            // recent-used boost (strong)
            if recent_lc.iter().any(|r| r == &name_l || r == &tail) { score += 500; }
            else if recent_lc.iter().any(|r| name_l.contains(r) || r.contains(&name_l)) { score += 200; }
            // configured prefix boost (static fallback)
            for (pi, p) in prefixes.iter().enumerate() {
                let p = p.to_lowercase();
                if p.is_empty() { continue; }
                if name_l.starts_with(&p) || tail.starts_with(&p) || name_l.contains(&p) {
                    // earlier prefixes slightly stronger
                    score += 120 - (pi as i32).min(60);
                    break;
                }
            }
            // dynamic hint/context boost
            if !hint.is_empty() {
                if hint.contains(&name_l) || hint.contains(&tail) { score += 120; }
                for tok in &hint_tokens {
                    if tok == &tail || tok == &name_l { score += 60; }
                    else if tail.contains(tok) || name_l.contains(tok) { score += 20; }
                    // category hints
                    if (tok == "vps" || tok == "ssh" || tok == "node" || tok == "deploy" || tok == "service") && (name_l.contains("vps") || name_l.contains("run_command") || name_l.contains("check_status") || name_l.contains("list_nodes") || name_l.contains("system_info") || name_l.contains("service_mgmt")) { score += 40; }
                    if (tok == "team" || tok == "teammate" || tok == "agent") && (name_l.contains("team") || name_l.starts_with("mcp__aionui-team__") || name_l.starts_with("mcp__team__")) { score += 40; }
                }
            }
            // small built-in utility boost
            if name_l.contains("search_tools") || name_l.contains("call_tool") { score += 900; }
            scored.push((score, idx, schema));
        }
        // stable sort: score desc, then original index
        scored.sort_by(|a,b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_,_,s)| s).collect()
    }

    fn tool_names_preview(tools: &[crate::bridge::ToolSchema], max: usize) -> String {
        let names: Vec<&str> = tools.iter().take(max).map(|t| t.name.as_str()).collect();
        let mut s = names.join(",");
        if tools.len() > max {
            s.push_str(&format!(",...(+{} more)", tools.len() - max));
        }
        s
    }

    pub fn tool_schemas_from_request(
        &self,
        request: &crate::types::ChatCompletionRequest,
    ) -> Vec<crate::bridge::ToolSchema> {
        use crate::openai::tools::{
            inline_refs, normalize_schema, openai_name_alias, SchemaProfile,
        };
        use std::hash::{Hash, Hasher};

        let profile = match self.id.as_str() {
            "gemini" => SchemaProfile::StrictGemini,
            _ => SchemaProfile::OpenAI,
        };

        let Some(tools) = request.tools.as_ref() else {
            return Vec::new();
        };

        // Cache key: hash of tool names/descriptions/schemas + provider profile.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.id.hash(&mut hasher);
        std::mem::discriminant(&profile).hash(&mut hasher);
        if let Ok(serialized) = serde_json::to_string(tools) {
            serialized.hash(&mut hasher);
        } else {
            tools.len().hash(&mut hasher);
        }
        let key = hasher.finish();

        if let Ok(cache) = self.tool_schema_cache.lock() {
            if let Some(hit) = cache.get(&key) {
                return hit.clone();
            }
        }

        let mut rendered: Vec<crate::bridge::ToolSchema> = tools
            .iter()
            .enumerate()
            .map(|(index, t)| {
                let raw_name = openai_name_alias(&t.function.name, index);
                // Normalize client tool names to opencode canonical names
                let name = crate::openai::tools::canonical_tool_name(&raw_name);
                let description = t.function.description.clone().unwrap_or_default();
                let parameters = t
                    .function
                    .parameters
                    .clone()
                    .map(inline_refs)
                    .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
                let schema = crate::bridge::ToolSchema {
                    name,
                    description,
                    parameters,
                    provider: self.id.clone(),
                    workspace: "default".to_string(),
                };
                normalize_schema(&schema, profile)
            })
            .collect();

        // CodeMode `execute` must never be injected into a CLI bridge: it makes
        // the model emit JS (`execute.code`) instead of calling the client's
        // real tools. Drop it (plain or namespaced tail) from the catalog.
        let before_len = rendered.len();
        rendered.retain(|s| {
            let tail = s.name.rsplit("__").next().unwrap_or(&s.name);
            !tail.eq_ignore_ascii_case("execute")
        });
        if rendered.len() != before_len {
            tracing::debug!(event = "bridge.execute_tool_filtered", provider = %self.id, filtered = before_len - rendered.len(), "Filtered CodeMode execute tool from CLI bridge injection");
        }

        if let Ok(mut cache) = self.tool_schema_cache.lock() {
            if cache.len() >= 32 {
                cache.clear();
            }
            cache.insert(key, rendered.clone());
        }

        rendered
    }

    async fn release_session(&self, session_id: &Option<String>) {
        if let (Some(bridge), Some(id)) = (&self.bridge, session_id) {
            bridge.remove_session(id).await;
        }
    }

    /// Drop a cached CLI session whose child pipe has already closed. The
    /// caller's transient retry then spawns a fresh process instead of writing
    /// into a dead pipe and surfacing `Broken pipe (os error 32)` to the client.
    async fn retire_broken_session(
        &self,
        session: &Arc<dyn crate::provider::bridge::BridgeSession>,
        session_id: &str,
        mcp_session_id: &Option<String>,
    ) {
        self.persistent_sessions.write().await.remove(session_id);
        let _ = session.close().await;
        self.release_session(mcp_session_id).await;
    }
}

/// Select the CLI provider implementation for a configured provider.
/// Bridge-capable agents (`opencode`, `gemini`, `claude`) use the MCP bridge
/// adapter unless `bridge = false` is set in config (spec §6.2, §12).
pub fn build_cli_provider(
    config: &crate::config::ProviderConfig,
    bridge: Option<Arc<crate::bridge::BridgeServer>>,
    bridge_config: Option<&crate::config::BridgeConfig>,
    limits: Option<&crate::config::LimitsConfig>,
    runtime_ctx: Option<RuntimeContext>,
) -> Box<dyn CliProvider + Send + Sync> {
    // Ollama uses HTTP native by default; only `ollama_mode = "cli"` opts into
    // the bridge adapter (spec_ollama-cli.md) which uses `ollama run` via MCP bridge.
    let wants_cli = if config.id == "ollama" {
        config.ollama_mode.as_deref() == Some("cli")
    } else {
        config.bridge
    };

    if wants_cli {
        let mut cfg = config.clone();
        if cfg.id == "ollama" && cfg.bin.is_none() {
            cfg.bin = Some("ollama".to_string());
        }
        let runtime_ctx_clone = runtime_ctx.clone();
        if let Some(bp) = BridgeCliProvider::with_bridge(cfg, bridge, bridge_config, limits, runtime_ctx_clone) {
            return Box::new(bp);
        }
    }
    Box::new(CliProviderImpl::new(config.clone(), runtime_ctx))
}

#[async_trait]
impl CliProvider for BridgeCliProvider {
    fn id(&self) -> String {
        self.id.clone()
    }

    fn is_bridge(&self) -> bool {
        true
    }

    async fn abort_session_on_disconnect(&self, session_id: Option<&str>) {
        let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        // Remove persistent session (if any) and close it so the CLI child is killed.
        let session = self.persistent_sessions.write().await.remove(sid);
        if let Some(ps) = session {
            tracing::warn!(
                target: "agentgate.transport",
                provider_id = %self.id,
                session_id = %sid,
                "client disconnected; closing bridge session to stop orphaned CLI/upstream"
            );
            let _ = ps.session.close().await;
        } else {
            // No persistent session object to close here; best-effort marker for diagnostics.
            tracing::info!(
                target: "agentgate.transport",
                provider_id = %self.id,
                session_id = %sid,
                "client disconnected; no persistent bridge session found to close"
            );
        }
    }

    fn bin(&self) -> Option<String> {
        self.bin.clone()
    }

    fn models(&self) -> Vec<String> {
        self.models.clone()
    }

    fn is_available(&self) -> bool {
        self.is_available
    }

    fn set_available(&mut self, available: bool) {
        self.is_available = available;
    }

    async fn check_available(&self) -> bool {
        // For bridge providers, check if the CLI binary is available
        let bin = match &self.bin {
            Some(b) => b,
            None => return false,
        };

        // Resolve to a runnable path first (handles Windows PATHEXT).
        let mut cmd = std::process::Command::new(bin);
        cmd.arg("--version");
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        match cmd.output() {
            Ok(out) => {
                tracing::info!(provider = %self.id, bin = %bin, status = %out.status, "check_available: resolved");
                true
            }
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    tracing::warn!(provider = %self.id, bin = %bin, "check_available: NOT found on PATH");
                    false
                } else {
                    tracing::warn!(provider = %self.id, bin = %bin, error = %e, "check_available: spawn error, assuming present");
                    true
                }
            }
        }
    }

    async fn scan_models(&self) -> Result<Vec<String>, anyhow::Error> {
        let provider_id = self.id.clone();
        let models_cmd = self.models_cmd.clone();
        let bin = self.bin.clone();
        let config_models = self.models.clone();
        let provider_id_inner = provider_id.clone();
        let config_models_inner = config_models.clone();

        // Run the blocking command in a blocking task, mirroring CliProviderImpl::scan_models
        let result = tokio::task::spawn_blocking(move || -> Result<Vec<String>, anyhow::Error> {
            let start = std::time::Instant::now();
            tracing::info!(provider = %provider_id_inner, "scan_models: starting (bridge)");

            if let Some(cmds) = &models_cmd {
                if cmds.is_empty() {
                    tracing::info!(provider = %provider_id_inner, elapsed_ms = %start.elapsed().as_millis(), "scan_models: empty models_cmd, returning config models");
                    return Ok(config_models_inner);
                }

                let bin = bin.ok_or_else(|| {
                    anyhow::anyhow!("No binary configured for provider {}", provider_id_inner)
                })?;
                tracing::debug!(provider = %provider_id_inner, bin = %bin, cmd = ?cmds, "scan_models: executing command");

                let output = execute_cmd_static(&bin, cmds)?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                if !stderr.is_empty() {
                    tracing::debug!(provider = %provider_id_inner, stderr = %stderr, "scan_models: command stderr");
                }

                let models = parse_models_output_static(&stdout, &provider_id_inner);
                tracing::info!(provider = %provider_id_inner, models_found = models.len(), elapsed_ms = %start.elapsed().as_millis(), "scan_models: completed");

                if !models.is_empty() {
                    return Ok(models);
                }

                tracing::info!(provider = %provider_id_inner, "scan_models: no models found, falling back to config");
                return Ok(config_models_inner);
            }

            Ok(config_models_inner)
        }).await;

        match result {
            Ok(Ok(models)) => Ok(models),
            Ok(Err(e)) => {
                tracing::warn!(provider = %provider_id, error = %e, "scan_models: command failed, using config models");
                Ok(config_models)
            }
            Err(e) => {
                tracing::error!(provider = %provider_id, error = %e, "scan_models: task join error, using config models");
                Ok(config_models)
            }
        }
    }

    async fn send_chat_completion(
        &self,
        model: &str,
        request: crate::types::ChatCompletionRequest,
    ) -> Result<ProviderResponse, anyhow::Error> {
        use uuid::Uuid;
        // Ollama models may arrive as "ollama/<model>".
        let model = model.strip_prefix("ollama/").unwrap_or(model);

        // Extract or generate session_id from request
        let session_id = request.session_id.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
        
        // Check if we have a persistent session for this session_id
        let keep_alive = self.is_keep_alive();
        let mut existing_session = if keep_alive {
            let sessions = self.persistent_sessions.read().await;
            sessions.get(&session_id).map(|p| p.session.clone())
        } else {
            None
        };

        if let Some(ref existing) = existing_session {
            // FIX-RAM-LEAK: gate reuse on liveness. A dead child left in the
            // cache holds the Arc and its CLI process handle for the full TTL
            // (default 10m) while every retry spawns a fresh child -> leak.
            let alive = match existing.check_liveness().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(target: "bridge.cli", session_id = %session_id, error = %e, "keep_alive liveness probe failed; treating as dead");
                    false
                }
            };
            if !alive {
                tracing::warn!(target: "bridge.cli", session_id = %session_id, "keep_alive session is dead; retiring and respawning");
                self.persistent_sessions.write().await.remove(&session_id);
                let _ = existing.close().await;
                // MCP session for the old persistent session was released when
                // it was first stored; no mcp_session_id handle to release here.
                existing_session = None;
            }
        }

        let (session, should_store, mcp_session_id, resumed_cli): (
            Arc<dyn crate::provider::bridge::BridgeSession>,
            bool,
            Option<String>,
            bool,
        ) = if let Some(existing) = existing_session {
            // Reuse existing persistent session
            tracing::info!(target: "bridge.cli", session_id = %session_id, "Reusing persistent session");
            self.touch_persistent_session(&session_id).await;
            (existing, false, None, true)
        } else {
            // Register the MCP session before spawning so /_bridge/mcp/{id} is known
            // to the bridge server (spec §9.2).
            let mut tool_schemas = self.tool_schemas_from_request(&request);
            let is_free_model = {
                let l = model.to_lowercase();
                l.ends_with("-free") || l.contains("free-forever") || l.contains("free_forever") || l == "free"
            };
            // Token saver: skip non-essential built-in discovery tools in minimal
            // toolset mode or for free models to keep schema overhead low.
            let include_builtins = !self.limits.minimal_toolset && !is_free_model;
            if include_builtins {
                tool_schemas.extend(crate::bridge::agentgate_builtin_tools());
            } else {
                // Always expose cheap local discovery tools even for free/minimal mode.
                // Also expose dynamic catalog meta-tools so missing tools can still be found/called.
                for t in crate::bridge::agentgate_builtin_tools() {
                    if matches!(t.name.as_str(), "skill_local" | "check_mcp_local" | "glob" | "agentgate_search_tools" | "agentgate_call_tool") {
                        if !tool_schemas.iter().any(|x| x.name == t.name) {
                            tool_schemas.push(t);
                        }
                    }
                }
            }
            // Floor: keep room for core file tools + team tools so opencode-cli doesn't fall back to node-local builtins.
            let max_inject = if is_free_model { self.limits.max_inject.max(24) } else { self.limits.max_tools.max(64) };
            let before_names = Self::tool_names_preview(&tool_schemas, 20);
            let hint_text = request.messages.iter().rev().find(|m| m.role == crate::types::MessageRole::User).map(|m| format!("{:?}", m.content)).unwrap_or_default();
            let full_catalog_for_session = tool_schemas.clone();
            let recent_used = self.recent_used_for_agent_session(&session_id).await;
            let tool_schemas = Self::prioritize_tool_schemas(tool_schemas, &self.limits.priority_tool_prefixes, &recent_used, &hint_text);
            let after_priority_names = Self::tool_names_preview(&tool_schemas, 20);
            let tool_schemas_for_bridge: Vec<_> = if tool_schemas.len() > max_inject {
                let truncated = tool_schemas[..max_inject].to_vec();
                tracing::warn!(
                    model = %model,
                    session_id = %session_id,
                    total = tool_schemas.len(),
                    max = max_inject,
                    priority_prefixes = ?self.limits.priority_tool_prefixes,
                    before_tools = %before_names,
                    after_priority_tools = %after_priority_names,
                    injected_tools = %Self::tool_names_preview(&truncated, 20),
                    "Truncating injected tools (priority prefixes retained first)"
                );
                truncated
            } else {
                tracing::debug!(
                    model = %model,
                    session_id = %session_id,
                    total = tool_schemas.len(),
                    max = max_inject,
                    priority_prefixes = ?self.limits.priority_tool_prefixes,
                    before_tools = %before_names,
                    injected_tools = %after_priority_names,
                    "Injected tools prepared"
                );
                tool_schemas
            };
            // Register truncated list for shim exposure, but keep full catalog for
            // dynamic search/call (so tools beyond cap are still discoverable/callable).
            let (mcp_session_id, session_token) = match self
                .register_session_with_catalog(
                    tool_schemas_for_bridge.clone(),
                    full_catalog_for_session.clone(),
                    Some(session_id.clone()),
                )
                .await
            {
                Some((id, token)) => (Some(id), Some(token)),
                None => (None, None),
            };
            let local_session_id = mcp_session_id.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
            let data_dir = std::env::temp_dir().join("agentgate");
            let workdir = data_dir.join("sessions").join(&local_session_id).join("work");
            tokio::fs::create_dir_all(&workdir).await.with_context(|| format!("Failed to create session workdir: {}", workdir.display()))?;

            let bridge_port: u16 = std::env::var("AGENTGATE_BRIDGE_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(8786);
            tracing::info!(target: "bridge.cli", bridge_port = bridge_port, "Using bridge port");

            // FIX-SESSION: resume the captured OpenCode CLI conversation session
            // (e.g. `ses_...`) when one was remembered for this agentgate session
            // under the SAME model. Entries are keyed per (session_id, model):
            // rerouting to the same target model keeps resume; rerouting to a
            // different model simply misses that entry — the old model's entry
            // is preserved (never evicted on mismatch), so switching models back
            // later still resumes.
            let force_fresh_cli = request.agentgate_force_fresh_cli_session;
            let resume_cli_sid = self.stored_opencode_session_for_model(&session_id, model).await;
            if force_fresh_cli {
                clear_cli_session_for_chain(&session_id).await;
                if resume_cli_sid.is_some() {
                    tracing::info!(event="bridge.cli_session.resume_same_model", session_id=%session_id, model=%model, "Resuming CLI session despite force-fresh flag (stored under same model)");
                } else {
                    tracing::info!(event="bridge.cli_session.force_fresh", session_id=%session_id, model=%model, "Forced fresh CLI session (model reroute/quota failover)");
                }
            }

            // FIX-PROMPT-01: Client system prompt is forwarded clipped via render_conversation pin; do not add --system
            // System messages are skipped in render_conversation (see function)
            let bridge_config = BridgeConfig {
                host: "127.0.0.1".to_string(),
                port: bridge_port,
                model: model.to_string(),
                profile_name: self.factory.default_profile().name.clone(),
                data_dir: Some(data_dir.clone()),
                session_id: mcp_session_id.clone(),
                session_token,
                keep_alive: self.keep_alive.clone(),
                prompt_tools_fallback: self.prompt_tools_fallback,
                transport: self.transport.clone(),
                tools: tool_schemas_for_bridge,
                isolation: Some(self.isolation_config.clone()),
                cli_session_id: resume_cli_sid.clone(),
                passthrough_host_mcp: self.passthrough_host_mcp,
                passthrough_mcp_allowlist: self.passthrough_mcp_allowlist.clone(),
                passthrough_mcp_denylist: self.passthrough_mcp_denylist.clone(),
                allow_client_mcp: self.allow_client_mcp,
                client_mcp_servers: request.mcp_servers.clone(),
            };

            tracing::info!(target: "bridge.cli", model = %model, "Creating bridge provider");
            // Create bridge provider from factory
            let provider = self.factory.create(bridge_config.clone()).await?;

            // Create bridge client with bridge reference for PR-S4 continuation
            let bridge = self.bridge.as_ref().ok_or_else(|| anyhow!("bridge required for bridge provider"))?.clone();
            let client = Arc::new(BridgeClient::new_with_bridge(
                "127.0.0.1".to_string(),
                bridge_port,
                bridge,
            ));

            // Start bridge session (spawns CLI with MCP config)
            crate::metrics::init_metrics().record_provider_spawn(&self.id, &model);
            let session = provider.start_bridge(bridge_config, client).await?;

            // Convert Box to Arc for persistent session storage
            let session: std::sync::Arc<dyn crate::provider::bridge::BridgeSession> = std::sync::Arc::from(session);

            // Register provider session with BridgeServer for cancellation support
            if let Some(ref bridge) = self.bridge {
                if let Some(ref mcp_id) = mcp_session_id {
                    bridge.register_provider_session(mcp_id.clone(), session.clone()).await;
                }
            }

            // Effective resume: only counts if the spawned session actually
            // carries the requested CLI session id. A fresh fallback spawn
            // (resume failed in the factory) starts with no captured id, so
            // the full history must be replayed instead of a delta tail.
            let captured_at_spawn = session.cli_session_id();
            let resumed = !should_perform_full_history_replay(
                resume_cli_sid.as_deref(),
                captured_at_spawn.as_deref(),
            );
            if resume_cli_sid.is_some() && !resumed {
                tracing::info!(event = "bridge.cli_session.resume_failed_fallback", session_id = %session_id, model = %model, "CLI session resume fell back to fresh spawn; sending full history replay");
            }
            (session, keep_alive, mcp_session_id, resumed)
        };

        // Send the structured conversation to the CLI so system instructions,
        // assistant tool calls, and tool results survive (spec §11.2).
        // Token Saver: when resuming an existing CLI session (keep-alive reuse or
        // --session resume), send only the delta tail after the last assistant
        // message. The CLI already holds prior context; full replay wastes tokens.
        let render_messages = cli_render_messages(&request.messages, resumed_cli);
        let mut user_message = render_conversation(
            &render_messages,
            Some(self.max_prompt_chars),
            Some(self.max_result_bytes),
            if resumed_cli { Some(self.max_history_messages) } else { None }, // ponytail: fresh spawn replay full history for context; token cost increase on fresh spawns, but fresh spawns will be rare after 0.3.79/0.3.80 deploy
        );
        if resumed_cli && user_message.trim().is_empty() {
            let full = cli_render_messages(&request.messages, false);
            user_message = render_conversation(
                &full,
                Some(self.max_prompt_chars),
                Some(self.max_result_bytes),
                Some(self.max_history_messages),
            );
        }
        // T2: Inject RuntimeContext JSON block so CLI agent knows workspace/logs/node.
        let mut rc = self.runtime_ctx.clone().unwrap_or_else(|| Config::default().get_runtime_context());
        // Prefer dynamic client-provided path hints (AionUI/request) over static process cwd.
        if let Some(cwd) = request.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            rc.cwd = cwd.to_string();
            if rc.workspace_root.trim().is_empty() { rc.workspace_root = cwd.to_string(); }
        }
        if let Some(ws) = request.workspace_root.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            rc.workspace_root = ws.to_string();
            // AION CLI sets cwd to the temp session folder even when it sends
            // the real workspace_root. Always prefer the user workspace.
            rc.cwd = ws.to_string();
        }
        // Heuristic: extract path from messages when client didn't send explicit field.
        if request.cwd.is_none() && request.workspace_root.is_none() {
            for m in request.messages.iter().rev() {
                if let Some(text) = m.content.as_deref() {
                    for line in text.lines() {
                        let l = line.trim();
                        let v = l.strip_prefix("Working directory:")
                            .or_else(|| l.strip_prefix("cwd:"))
                            .or_else(|| l.strip_prefix("Workspace:"))
                            .or_else(|| l.strip_prefix("workspace:"));
                        if let Some(v) = v {
                            let v = v.trim().trim_matches('"').trim_matches('`');
                            if !v.is_empty() {
                                rc.cwd = v.to_string();
                                if rc.workspace_root.is_empty() { rc.workspace_root = v.to_string(); }
                                break;
                            }
                        }
                    }
                }
            }
        }
        let ctx = serde_json::to_string_pretty(&rc).unwrap_or_default();
        if !user_message.starts_with("[runtime_context]") {
            user_message = format!(
                "[runtime_context]\n{}\n[/runtime_context]\n\n[workspace_pin] Use the runtime_context above as the pinned workspace/env for this session. Do not rediscover it with repeated tool calls (pwd/ls/find/env/cat config). Use the given cwd/workspace_root directly.\n[/workspace_pin]\n\n{}",
                ctx, user_message
            );
        }
        // FIX-SESSION-HISTORY-POINTER: point the model at the full on-disk
        // conversation history so it can recover details outside the window.
        if let Some(pointer) = session_history_pointer(&rc.cwd) {
            user_message = format!("{}\n\n{}", pointer, user_message);
        }
        let prompt_bytes = user_message.len() as u64;
        crate::metrics::init_metrics().observe_prompt_bytes(&self.id, &model, prompt_bytes);
        tracing::info!(
            model = %model,
            session_id = %request.session_id.as_deref().unwrap_or(""),
            messages = request.messages.len(),
            rendered_messages = render_messages.len(),
            resumed_cli = resumed_cli,
            prompt_bytes = prompt_bytes,
            budget_bytes = self.max_prompt_chars,
            max_history_messages = self.max_history_messages,
            "rendered prompt for CLI"
        );
        if self.prompt_tools_fallback {
            if let Some(tools) = request.tools.as_deref().filter(|t| !t.is_empty()) {
                user_message.push_str(&tool_prompt_instructions(tools));
            }
        }

        // Preflight isolation check before admitting a tool-capable turn
        // (spec §13.2, fail-closed): refuse the turn when built-in tool
        // isolation could not be verified instead of running unverified tools.
        let isolation_ok = session.preflight_isolation_check().await?;
        if !isolation_ok {
            if !keep_alive {
                let _ = session.close().await;
            }
            if let Some(ref mcp_id) = mcp_session_id {
                self.release_session(&Some(mcp_id.clone())).await;
            }
            return Err(anyhow::anyhow!("tool_isolation_unavailable: isolation preflight failed"));
        }

        if !user_message.trim().is_empty() {
            if let Err(e) = session.send_user_message(&user_message).await {
                let msg = e.to_string();
                if is_pipe_broken(&e) || msg.contains("No stdin available") || msg.contains("stdin unavailable") {
                    // Reused CLI child already exited or stdin was consumed (opencode run EOF).
                    // Drop the cache entry so the caller's transient retry spawns
                    // a fresh child instead of surfacing a raw stdin error.
                    tracing::warn!(
                        target: "agentgate.provider",
                        provider_id = %self.id,
                        error = %msg,
                        "CLI session unusable (stdin closed/unavailable); dropping session for fresh respawn"
                    );
                    self.retire_broken_session(&session, &session_id, &mcp_session_id).await;
                    return Err(anyhow::anyhow!(
                        "provider_error: CLI stdin unavailable — stale session dropped; retry with fresh session"
                    ));
                }
                return Err(e);
            }
        }

        // Wait for completion (handles tool calls via bridge)
        let output = match tokio::time::timeout(bridge_turn_timeout(), session.wait_for_completion()).await {
            Ok(result) => result?,
            Err(_) => {
                if !keep_alive {
                    let _ = session.close().await;
                }
                if let Some(ref mcp_id) = mcp_session_id {
                    self.release_session(&Some(mcp_id.clone())).await;
                }
                return Err(anyhow::anyhow!("provider_error: bridge turn timed out"));
            }
        };

        // FIX-SESSION: capture the CLI conversation session id (e.g. `ses_...`)
        // reported by the adapter and remember it (with the model it was
        // captured under) for `--session` resume on the next turn. Not gated
        // on keep_alive: process persistence and CLI-session resume are
        // independent (one-shot `opencode run` children exit every turn).
        let captured_cli_sid = session.cli_session_id();
        if let Some(sid) = captured_cli_sid.as_ref() {
            self.remember_opencode_session(&session_id, Some(sid.clone()), model).await;
            tracing::info!(event = "bridge.cli_session.captured", provider_id = %self.id,
                 session_id = %session_id, cli_session_id = %sid,
                 tool_calls = output.tool_calls.as_ref().is_some_and(|c| !c.is_empty()),
                 "Captured CLI conversation session id");
        }

        // PR-S4: opencode continuation (capability-gated). If tool_calls returned and session can
        // continue after MCP hold resolve, keep session alive, register continuation, spawn producer.
        // Replay fallback remains mandatory (service/bridge handle absence/timeout/loss).
        let has_tool_calls = output.tool_calls.as_ref().is_some_and(|v| !v.is_empty());
        let continuation_capable = session.continuation_capability() != crate::provider::bridge::ContinuationCapability::Unsupported;
        let continuation_key = request.agentgate_run_id.clone().or_else(|| mcp_session_id.clone());
        let continuation_registered = if has_tool_calls && continuation_capable && continuation_key.is_some() && self.bridge.is_some() {
            if let (Some(bridge), Some(key)) = (self.bridge.clone(), continuation_key.clone()) {
                let tx = bridge.register_continuation(key.clone()).await;
                let session_for_cont = session.clone();
                let key_for_task = key.clone();
                tokio::spawn(async move {
                    match tokio::time::timeout(bridge_turn_timeout(), session_for_cont.wait_for_continuation()).await {
                        Ok(Ok(out)) => { let _ = tx.send(out); }
                        Ok(Err(e)) => {
                            tracing::warn!(event = "continuation.producer.failed", key = %key_for_task, error = %e);
                        }
                        Err(_) => {
                            tracing::warn!(event = "continuation.producer.timeout", key = %key_for_task);
                        }
                    }
                    // tx drop on all paths => resume await returns Err, service replays (fallback mandatory).
                    let _ = bridge.remove_continuation(&key_for_task).await; // best-effort if never taken
                });
                tracing::info!(event = "continuation.registered", key = %key, has_tool_calls = true);
                true
            } else { false }
        } else { false };

        if continuation_registered {
            // Keep session + MCP registration alive for live continuation; do not close/release.
            if should_store {
                self.store_persistent_session(session_id.clone(), session.clone()).await;
            }
        } else if keep_alive {
            // Store the session for reuse, don't close it
            if should_store {
                self.store_persistent_session(session_id.clone(), session.clone()).await;
            }
            // Don't release MCP session for persistent sessions
        } else {
            // Close session and release MCP session for non-persistent mode
            let _ = session.close().await;
            if let Some(ref mcp_id) = mcp_session_id {
                self.release_session(&Some(mcp_id.clone())).await;
            }
        }

        let mut tool_calls = output.tool_calls;
        if let Some(calls) = tool_calls.as_mut() {
            tracing::info!(target: "bridge.unalias", before = ?calls, tools_count = request.tools.as_deref().map(|t| t.len()).unwrap_or(0), "Before unalias_tool_calls");
            crate::openai::tools::unalias_tool_calls(
                calls,
                request.tools.as_deref().unwrap_or(&[]),
            );
            tracing::info!(target: "bridge.unalias", after = ?calls, "After unalias_tool_calls");
        }
        Ok(ProviderResponse::Success {
            content: output.content,
            reasoning: output.reasoning,
            tool_calls,
            session_id: Some(session_id),
            mcp_session_id: mcp_session_id.clone(),
        })
    }

    async fn send_chat_completion_stream(
        &self,
        model: &str,
        request: crate::types::ChatCompletionRequest,
        tx: tokio::sync::mpsc::Sender<crate::reasoning::RunEvent>,
    ) -> Result<(), anyhow::Error> {
        use uuid::Uuid;
        // Ollama models may arrive as "ollama/<model>".
        let model = model.strip_prefix("ollama/").unwrap_or(model);

        // Extract or generate session_id from request
        let session_id = request.session_id.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
        
        // Check if we have a persistent session for this session_id
        let keep_alive = self.is_keep_alive();
        let mut existing_session = if keep_alive {
            let sessions = self.persistent_sessions.read().await;
            sessions.get(&session_id).map(|p| p.session.clone())
        } else {
            None
        };

        if let Some(ref existing) = existing_session {
            let alive = match existing.check_liveness().await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(target: "bridge.cli", session_id = %session_id, error = %e, "keep_alive liveness probe failed; treating as dead");
                    false
                }
            };
            if !alive {
                tracing::warn!(target: "bridge.cli", session_id = %session_id, "keep_alive session is dead; retiring and respawning (stream)");
                self.persistent_sessions.write().await.remove(&session_id);
                let _ = existing.close().await;
                existing_session = None;
            }
        }

        let (session, should_store, mcp_session_id, resumed_cli): (
            Arc<dyn crate::provider::bridge::BridgeSession>,
            bool,
            Option<String>,
            bool,
        ) = if let Some(existing) = existing_session {
            // Reuse existing persistent session
            tracing::info!(target: "bridge.cli", session_id = %session_id, "Reusing persistent session (stream)");
            self.touch_persistent_session(&session_id).await;
            (existing, false, None, true)
        } else {
            // Register the MCP session before spawning so /_bridge/mcp/{id} is known
            // to the bridge server (spec §9.2).
            let mut tool_schemas = self.tool_schemas_from_request(&request);
            let is_free_model = {
                let l = model.to_lowercase();
                l.ends_with("-free") || l.contains("free-forever") || l.contains("free_forever") || l == "free"
            };
            // Token saver: skip non-essential built-in discovery tools in minimal
            // toolset mode or for free models to keep schema overhead low.
            let include_builtins = !self.limits.minimal_toolset && !is_free_model;
            if include_builtins {
                tool_schemas.extend(crate::bridge::agentgate_builtin_tools());
            } else {
                // Always expose cheap local discovery tools even for free/minimal mode.
                // Also expose dynamic catalog meta-tools so missing tools can still be found/called.
                for t in crate::bridge::agentgate_builtin_tools() {
                    if matches!(t.name.as_str(), "skill_local" | "check_mcp_local" | "glob" | "agentgate_search_tools" | "agentgate_call_tool") {
                        if !tool_schemas.iter().any(|x| x.name == t.name) {
                            tool_schemas.push(t);
                        }
                    }
                }
            }
            // Floor: keep room for core file tools + team tools so opencode-cli doesn't fall back to node-local builtins.
            let max_inject = if is_free_model { self.limits.max_inject.max(24) } else { self.limits.max_tools.max(64) };
            let before_names = Self::tool_names_preview(&tool_schemas, 20);
            let hint_text = request.messages.iter().rev().find(|m| m.role == crate::types::MessageRole::User).map(|m| format!("{:?}", m.content)).unwrap_or_default();
            let full_catalog_for_session = tool_schemas.clone();
            let recent_used = self.recent_used_for_agent_session(&session_id).await;
            let tool_schemas = Self::prioritize_tool_schemas(tool_schemas, &self.limits.priority_tool_prefixes, &recent_used, &hint_text);
            let after_priority_names = Self::tool_names_preview(&tool_schemas, 20);
            let tool_schemas_for_bridge: Vec<_> = if tool_schemas.len() > max_inject {
                let truncated = tool_schemas[..max_inject].to_vec();
                tracing::warn!(
                    model = %model,
                    session_id = %session_id,
                    total = tool_schemas.len(),
                    max = max_inject,
                    priority_prefixes = ?self.limits.priority_tool_prefixes,
                    before_tools = %before_names,
                    after_priority_tools = %after_priority_names,
                    injected_tools = %Self::tool_names_preview(&truncated, 20),
                    "Truncating injected tools (priority prefixes retained first)"
                );
                truncated
            } else {
                tracing::debug!(
                    model = %model,
                    session_id = %session_id,
                    total = tool_schemas.len(),
                    max = max_inject,
                    priority_prefixes = ?self.limits.priority_tool_prefixes,
                    before_tools = %before_names,
                    injected_tools = %after_priority_names,
                    "Injected tools prepared"
                );
                tool_schemas
            };
            // Register truncated list for shim exposure, but keep full catalog for
            // dynamic search/call (so tools beyond cap are still discoverable/callable).
            let (mcp_session_id, session_token) = match self
                .register_session_with_catalog(
                    tool_schemas_for_bridge.clone(),
                    full_catalog_for_session.clone(),
                    Some(session_id.clone()),
                )
                .await
            {
                Some((id, token)) => (Some(id), Some(token)),
                None => (None, None),
            };
            let local_session_id = mcp_session_id.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
            let data_dir = std::env::temp_dir().join("agentgate");
            let workdir = data_dir.join("sessions").join(&local_session_id).join("work");
            tokio::fs::create_dir_all(&workdir).await.with_context(|| format!("Failed to create session workdir: {}", workdir.display()))?;

            let bridge_port: u16 = std::env::var("AGENTGATE_BRIDGE_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(8786);
            tracing::info!(target: "bridge.cli", bridge_port = bridge_port, "Using bridge port");

            // FIX-SESSION: resume the captured OpenCode CLI conversation session
            // (e.g. `ses_...`) when one was remembered for this agentgate session
            // under the SAME model. Entries are keyed per (session_id, model):
            // rerouting to the same target model keeps resume; rerouting to a
            // different model simply misses that entry — the old model's entry
            // is preserved (never evicted on mismatch), so switching models back
            // later still resumes.
            let force_fresh_cli = request.agentgate_force_fresh_cli_session;
            let resume_cli_sid = self.stored_opencode_session_for_model(&session_id, model).await;
            if force_fresh_cli {
                clear_cli_session_for_chain(&session_id).await;
                if resume_cli_sid.is_some() {
                    tracing::info!(event="bridge.cli_session.resume_same_model", session_id=%session_id, model=%model, "Resuming CLI session despite force-fresh flag (stored under same model)");
                } else {
                    tracing::info!(event="bridge.cli_session.force_fresh", session_id=%session_id, model=%model, "Forced fresh CLI session (model reroute/quota failover)");
                }
            }

            // FIX-PROMPT-01: Client system prompt is forwarded clipped via render_conversation pin; do not add --system
            // System messages are skipped in render_conversation (see function)
            let bridge_config = BridgeConfig {
                host: "127.0.0.1".to_string(),
                port: bridge_port,
                model: model.to_string(),
                profile_name: self.factory.default_profile().name.clone(),
                data_dir: Some(data_dir.clone()),
                session_id: mcp_session_id.clone(),
                session_token,
                keep_alive: self.keep_alive.clone(),
                prompt_tools_fallback: self.prompt_tools_fallback,
                transport: self.transport.clone(),
                tools: tool_schemas_for_bridge,
                isolation: Some(self.isolation_config.clone()),
                cli_session_id: resume_cli_sid.clone(),
                passthrough_host_mcp: self.passthrough_host_mcp,
                passthrough_mcp_allowlist: self.passthrough_mcp_allowlist.clone(),
                passthrough_mcp_denylist: self.passthrough_mcp_denylist.clone(),
                allow_client_mcp: self.allow_client_mcp,
                client_mcp_servers: request.mcp_servers.clone(),
            };

            tracing::info!(target: "bridge.cli", model = %model, "Creating bridge provider (stream)");
            // Create bridge provider from factory
            let provider = self.factory.create(bridge_config.clone()).await?;

            // Create bridge client with bridge reference for PR-S4 continuation
            let bridge = self.bridge.as_ref().ok_or_else(|| anyhow!("bridge required for bridge provider"))?.clone();
            let client = Arc::new(BridgeClient::new_with_bridge(
                "127.0.0.1".to_string(),
                bridge_port,
                bridge,
            ));

            // Start bridge session
            crate::metrics::init_metrics().record_provider_spawn(&self.id, &model);
            let session = provider.start_bridge(bridge_config, client).await?;

            // Convert Box to Arc for persistent session storage
            let session: std::sync::Arc<dyn crate::provider::bridge::BridgeSession> = std::sync::Arc::from(session);

            // Register provider session with BridgeServer for cancellation support
            if let Some(ref bridge) = self.bridge {
                if let Some(ref mcp_id) = mcp_session_id {
                    bridge.register_provider_session(mcp_id.clone(), session.clone()).await;
                }
            }

            // Effective resume: only counts if the spawned session actually
            // carries the requested CLI session id. A fresh fallback spawn
            // (resume failed in the factory) starts with no captured id, so
            // the full history must be replayed instead of a delta tail.
            let captured_at_spawn = session.cli_session_id();
            let resumed = !should_perform_full_history_replay(
                resume_cli_sid.as_deref(),
                captured_at_spawn.as_deref(),
            );
            if resume_cli_sid.is_some() && !resumed {
                tracing::info!(event = "bridge.cli_session.resume_failed_fallback", session_id = %session_id, model = %model, "CLI session resume fell back to fresh spawn; sending full history replay");
            }
            (session, keep_alive, mcp_session_id, resumed)
        };

        // Send the structured conversation to the CLI so system instructions,
        // assistant tool calls, and tool results survive (spec §11.2).
        // Token Saver: when resuming an existing CLI session (keep-alive reuse or
        // --session resume), send only the delta tail after the last assistant
        // message. The CLI already holds prior context; full replay wastes tokens.
        let render_messages = cli_render_messages(&request.messages, resumed_cli);
        let mut user_message = render_conversation(
            &render_messages,
            Some(self.max_prompt_chars),
            Some(self.max_result_bytes),
            if resumed_cli { Some(self.max_history_messages) } else { None }, // ponytail: fresh spawn replay full history for context; token cost increase on fresh spawns, but fresh spawns will be rare after 0.3.79/0.3.80 deploy
        );
        if resumed_cli && user_message.trim().is_empty() {
            let full = cli_render_messages(&request.messages, false);
            user_message = render_conversation(
                &full,
                Some(self.max_prompt_chars),
                Some(self.max_result_bytes),
                Some(self.max_history_messages),
            );
        }
        // T2: Inject RuntimeContext JSON block so CLI agent knows workspace/logs/node.
        let mut rc = self.runtime_ctx.clone().unwrap_or_else(|| Config::default().get_runtime_context());
        // Prefer dynamic client-provided path hints (AionUI/request) over static process cwd.
        if let Some(cwd) = request.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            rc.cwd = cwd.to_string();
            if rc.workspace_root.trim().is_empty() { rc.workspace_root = cwd.to_string(); }
        }
        if let Some(ws) = request.workspace_root.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            rc.workspace_root = ws.to_string();
            // AION CLI sets cwd to the temp session folder even when it sends
            // the real workspace_root. Always prefer the user workspace.
            rc.cwd = ws.to_string();
        }
        // Heuristic: extract path from messages when client didn't send explicit field.
        if request.cwd.is_none() && request.workspace_root.is_none() {
            for m in request.messages.iter().rev() {
                if let Some(text) = m.content.as_deref() {
                    for line in text.lines() {
                        let l = line.trim();
                        let v = l.strip_prefix("Working directory:")
                            .or_else(|| l.strip_prefix("cwd:"))
                            .or_else(|| l.strip_prefix("Workspace:"))
                            .or_else(|| l.strip_prefix("workspace:"));
                        if let Some(v) = v {
                            let v = v.trim().trim_matches('"').trim_matches('`');
                            if !v.is_empty() {
                                rc.cwd = v.to_string();
                                if rc.workspace_root.is_empty() { rc.workspace_root = v.to_string(); }
                                break;
                            }
                        }
                    }
                }
            }
        }
        let ctx = serde_json::to_string_pretty(&rc).unwrap_or_default();
        if !user_message.starts_with("[runtime_context]") {
            user_message = format!(
                "[runtime_context]\n{}\n[/runtime_context]\n\n[workspace_pin] Use the runtime_context above as the pinned workspace/env for this session. Do not rediscover it with repeated tool calls (pwd/ls/find/env/cat config). Use the given cwd/workspace_root directly.\n[/workspace_pin]\n\n{}",
                ctx, user_message
            );
        }
        // FIX-SESSION-HISTORY-POINTER: point the model at the full on-disk
        // conversation history so it can recover details outside the window.
        if let Some(pointer) = session_history_pointer(&rc.cwd) {
            user_message = format!("{}\n\n{}", pointer, user_message);
        }
        let prompt_bytes = user_message.len() as u64;
        crate::metrics::init_metrics().observe_prompt_bytes(&self.id, &model, prompt_bytes);
        tracing::info!(
            model = %model,
            session_id = %request.session_id.as_deref().unwrap_or(""),
            messages = request.messages.len(),
            rendered_messages = render_messages.len(),
            resumed_cli = resumed_cli,
            prompt_bytes = prompt_bytes,
            budget_bytes = self.max_prompt_chars,
            max_history_messages = self.max_history_messages,
            "rendered prompt for CLI"
        );
        if self.prompt_tools_fallback {
            if let Some(tools) = request.tools.as_deref().filter(|t| !t.is_empty()) {
                user_message.push_str(&tool_prompt_instructions(tools));
            }
        }

        // Preflight isolation check before admitting a tool-capable turn
        // (spec §13.2, fail-closed): refuse the turn when built-in tool
        // isolation could not be verified instead of running unverified tools.
        let isolation_ok = session.preflight_isolation_check().await?;
        if !isolation_ok {
            if !keep_alive {
                let _ = session.close().await;
            }
            if let Some(ref mcp_id) = mcp_session_id {
                self.release_session(&Some(mcp_id.clone())).await;
            }
            return Err(anyhow::anyhow!("tool_isolation_unavailable: isolation preflight failed"));
        }

        if !user_message.trim().is_empty() {
            if let Err(e) = session.send_user_message(&user_message).await {
                let msg = e.to_string();
                if is_pipe_broken(&e) || msg.contains("No stdin available") || msg.contains("stdin unavailable") {
                    // Reused CLI child already exited or stdin was consumed (opencode run EOF).
                    // Drop the cache entry so the caller's transient retry spawns
                    // a fresh child instead of surfacing a raw stdin error.
                    tracing::warn!(
                        target: "agentgate.provider",
                        provider_id = %self.id,
                        error = %msg,
                        "CLI session unusable (stdin closed/unavailable); dropping session for fresh respawn"
                    );
                    self.retire_broken_session(&session, &session_id, &mcp_session_id).await;
                    return Err(anyhow::anyhow!(
                        "provider_error: CLI stdin unavailable — stale session dropped; retry with fresh session"
                    ));
                }
                return Err(e);
            }
        }

        // Take event receiver for true streaming
        let mut event_rx = session.take_event_receiver().await?.unwrap_or_else(|| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            tx.send(serde_json::json!({"type": "warning", "message": "no event receiver available"})).ok();
            rx
        });

        // FIX-TOOL-ROUNDTRIP: merge held MCP tool calls into the CLI event
        // stream. The bridge `tools/call` handler broadcasts tool_calls events
        // for this session; without this merge the client never sees them and
        // cannot answer with a tool result.
        if let Some(ref bridge) = self.bridge {
            let session_key = mcp_session_id.clone().unwrap_or_default();
            let mut tool_rx = bridge.subscribe_tool_events();
            let cli_rx = event_rx;
            let (merged_tx, merged_rx) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                let mut cli_rx = cli_rx;
                loop {
                    tokio::select! {
                        ev = cli_rx.recv() => match ev {
                            Some(value) => { if merged_tx.send(value).is_err() { break; } }
                            None => break,
                        },
                        ev = tool_rx.recv() => match ev {
                            Ok((sid, value)) if sid == session_key => {
                                if merged_tx.send(value).is_err() { break; }
                            }
                            Ok(_) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                tracing::warn!(target: "bridge.stream", skipped = n, "tool event broadcast lagged");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        },
                    }
                }
            });
            event_rx = merged_rx;
        }


        // Spawn a task to wait for completion in background (for session cleanup)
        let session_for_completion = session.clone();
        let keep_alive_flag = keep_alive;
        let should_store_flag = should_store;
        let session_id_for_cleanup = session_id.clone();
        let session_id_for_timeout_outer = session_id_for_cleanup.clone();
        let mcp_session_id_for_cleanup = mcp_session_id.clone();
        let persistent_sessions_clone = self.persistent_sessions.clone();
        let keep_alive_ttl_for_cleanup = self.keep_alive_ttl;
        let bridge_turn_timeout_secs = bridge_turn_timeout();

        let session_for_cont_reg = session.clone();
        let mcp_session_id_for_cont_reg = mcp_session_id.clone();
        let bridge_for_cont_reg = self.bridge.clone();
        let continuation_capable_for_cont_reg = session_for_cont_reg.continuation_capability() != crate::provider::bridge::ContinuationCapability::Unsupported;
        let request_agentgate_run_id_for_cont_reg = request.agentgate_run_id.clone();
        // FIX-ORPHAN-CLI: armed until the normal completion-cleanup task is
        // spawned below; if this future is aborted (client cancel), Drop
        // closes the CLI session instead of leaving the child running.
        let mut cleanup_guard = StreamSessionCleanupGuard {
            session: Some(session_for_completion.clone()),
            persistent_sessions: Some(persistent_sessions_clone.clone()),
            session_id: session_id_for_cleanup.clone(),
            keep_alive: keep_alive_flag,
            armed: true,
        };

        // Collect streaming output
        let mut collected_content = String::new();
        let mut collected_reasoning = String::new();
        let mut collected_tool_calls: Vec<crate::reasoning::event::ToolCall> = Vec::new();
        let mut done_sent = false;
        let mut stream_error: Option<anyhow::Error> = None;

        // Stream events in real-time. Use ReasoningParser so we handle the same
        // CLI event shapes as the non-stream path (OpenCode JSONL, errors, etc.)
        // and don't silently drop important events.
        let tx_stream = tx.clone();
        let request_tools = request.tools.as_deref().unwrap_or(&[]).to_vec();
        let streaming_result: Result<(), anyhow::Error> = async {
            use crate::reasoning::parser::ReasoningParser;
            use crate::reasoning::RunEvent;

            let mut timeout_timer = tokio::time::interval(bridge_turn_timeout_secs);
            timeout_timer.tick().await; // First tick after timeout
            let mut parser = ReasoningParser::new();
            parser.with_client_tool_defs(request_tools.as_slice());

            let mut should_continue = true;
            while should_continue {
                tokio::select! {
                    event_opt = event_rx.recv() => {
                        match event_opt {
                            Some(event) => {
                                // Reset timeout on each event
                                timeout_timer.reset();

                                let line = event.to_string();
                                for parsed in parser.parse_line(&line) {
                                    match parsed {
                                        RunEvent::Text { text } => {
                                            if !text.is_empty() {
                                                collected_content.push_str(&text);
                                                if tx_stream.send(RunEvent::Text { text }).await.is_err() {
                                                    should_continue = false;
                                                    break;
                                                }
                                            }
                                        }
                                        RunEvent::ReasoningStart { block, kind } => {
                                            if tx_stream.send(RunEvent::ReasoningStart { block, kind }).await.is_err() {
                                                should_continue = false;
                                                break;
                                            }
                                        }
                                        RunEvent::ReasoningDelta { block, text } => {
                                            if !text.is_empty() {
                                                collected_reasoning.push_str(&text);
                                                if tx_stream.send(RunEvent::ReasoningDelta { block, text }).await.is_err() {
                                                    should_continue = false;
                                                    break;
                                                }
                                            }
                                        }
                                        RunEvent::ReasoningEnd { block } => {
                                            if tx_stream.send(RunEvent::ReasoningEnd { block }).await.is_err() {
                                                should_continue = false;
                                                break;
                                            }
                                        }
                                        RunEvent::Activity { kind, label } => {
                                            if tx_stream.send(RunEvent::Activity { kind, label }).await.is_err() {
                                                should_continue = false;
                                                break;
                                            }
                                        }
                                        RunEvent::Usage { prompt_tokens, completion_tokens, total_tokens } => {
                                            if tx_stream
                                                .send(RunEvent::Usage { prompt_tokens, completion_tokens, total_tokens })
                                                .await
                                                .is_err()
                                            {
                                                should_continue = false;
                                                break;
                                            }
                                        }
                                        RunEvent::ToolCalls { mut calls } => {
                                            crate::openai::tools::unalias_tool_calls(
                                                &mut calls,
                                                request_tools.as_slice(),
                                            );
                                            collected_tool_calls.extend(calls.clone());
                                            // Register continuation for stream path (PR-S4): stream parked runs previously had no waiter -> take_continuation always None -> replay.
                                            // Root cause (stream continuation ~0/h vs parked ~25/h): the stream loop already took event_rx at provider.rs:3125 (take_event_receiver), so session.wait_for_continuation() (opencode.rs:1609) finds None and, at opencode.rs:1665-1706, KILLS the live persistent CLI on timeout -> continuation.producer.timeout -> channel closed -> resume replays. See reports/STREAM_CONTINUATION_ANALYSIS.md.
                                            // ponytail: minimal safe fix - do NOT spawn the wait_for_continuation producer on the stream path. Register the waiter only (resume then falls back to replay without killing the live SSE CLI). Upgrade path: make the main loop the producer (send collected ContinuationOutput on RunEvent::Done) once the merged-stream ownership handoff is validated E2E against a running CLI.
                                            if continuation_capable_for_cont_reg && bridge_for_cont_reg.is_some() && !calls.is_empty() {
                                                if let (Some(bridge), Some(key)) = (bridge_for_cont_reg.clone(), mcp_session_id_for_cont_reg.clone()) {
                                                    let continuation_key = request_agentgate_run_id_for_cont_reg.clone().or_else(|| Some(key.clone()));
                                                    if let Some(cont_key) = continuation_key {
                                                        let _tx_cont = bridge.register_continuation(cont_key.clone()).await;
                                                        tracing::info!(event = "continuation.registered.from_stream", key = %cont_key, calls = calls.len());
                                                    }
                                                }
                                            }

                                            if tx_stream.send(RunEvent::ToolCalls { calls }).await.is_err() {
                                                should_continue = false;
                                                break;
                                            }
                                        }
                                        RunEvent::Error { message, code } => {
                                            let msg = format!("provider_error: {}", message);
                                            let _ = tx_stream.send(RunEvent::Error { message: msg.clone(), code }).await;
                                            stream_error = Some(anyhow::anyhow!(msg));
                                            should_continue = false;
                                            break;
                                        }
                                        RunEvent::Done { reason } => {
                                            done_sent = true;
                                            let _ = tx_stream.send(RunEvent::Done { reason }).await;
                                            should_continue = false;
                                            break;
                                        }
                                    }
                                }
                            }
                            None => {
                                // Channel closed (stdout EOF)
                                break;
                            }
                        }
                    }
                    _ = timeout_timer.tick() => {
                        tracing::warn!(target: "bridge.stream", session_id = %session_id, "Streaming timeout reached");
                        let msg = "provider_error: bridge turn timed out";
                        let _ = tx_stream.send(RunEvent::Error { message: msg.to_string(), code: Some("timeout".to_string()) }).await;
                        stream_error = Some(anyhow::anyhow!(msg));
                        break;
                    }
                }
            }

            // Flush any buffered parser state
            if !done_sent && stream_error.is_none() {
                for parsed in parser.finish() {
                    match parsed {
                        RunEvent::Text { text } => {
                            if !text.is_empty() {
                                collected_content.push_str(&text);
                                let _ = tx_stream.send(RunEvent::Text { text }).await;
                            }
                        }
                        RunEvent::ToolCalls { mut calls } => {
                            crate::openai::tools::unalias_tool_calls(&mut calls, request_tools.as_slice());
                            collected_tool_calls.extend(calls.clone());
                            let _ = tx_stream.send(RunEvent::ToolCalls { calls }).await;
                        }
                        RunEvent::Done { reason } => {
                            done_sent = true;
                            let _ = tx_stream.send(RunEvent::Done { reason }).await;
                        }
                        RunEvent::Error { message, code } => {
                            let msg = format!("provider_error: {}", message);
                            let _ = tx_stream.send(RunEvent::Error { message: msg.clone(), code }).await;
                            stream_error = Some(anyhow::anyhow!(msg));
                        }
                        other => {
                            let _ = tx_stream.send(other).await;
                        }
                    }
                }
            }

            if !done_sent && stream_error.is_none() {
                if collected_content.trim().is_empty() && collected_tool_calls.is_empty() {
                    let msg = "provider_error: CLI produced no output (upstream error or unsupported model/config)";
                    let _ = tx_stream.send(RunEvent::Error { message: msg.to_string(), code: Some("empty_output".to_string()) }).await;
                    stream_error = Some(anyhow::anyhow!(msg));
                    done_sent = true;
                } else {
                    let _ = tx_stream.send(RunEvent::Done { reason: crate::reasoning::FinishReason::Stop }).await;
                    done_sent = true;
                }
            }

            if let Some(err) = stream_error.take() {
                return Err(err);
            }
            Ok(())
        }.await;

        // FIX-SESSION-LONGEVITY: capture the CLI session id AFTER the
        // stream consumed events (the stdout reader updates the shared cell
        // before forwarding each event, so it is populated by now) and
        // remember it under the current model for `--session` resume on the
        // next turn. Not gated on keep_alive (one-shot CLI children exit
        // every turn; resume only needs the id) and not gated on stream
        // success: a quota-error turn still yields a valid CLI session id,
        // and entries are keyed per (session_id, model) so alternating models
        // no longer destroy each other's entry.
        if let Some(sid) = session_for_completion.cli_session_id() {
            self.remember_opencode_session(&session_id, Some(sid.clone()), model).await;
            tracing::info!(event = "bridge.cli_session.captured", provider_id = %self.id,
                 session_id = %session_id, cli_session_id = %sid,
                 "Captured CLI conversation session id (stream)");
        }
        let done_sent_final = done_sent;
        let collected_content_final = collected_content.clone();
        let request_tools_for_cleanup = request_tools.clone();

        // Wait for completion in background for session cleanup. If the client
        // disconnects mid-turn the provider channel closes: drop the wait future
        // (it owns the CLI child and spawn sites set `kill_on_drop`) and close the
        // session so `ollama run` / `opencode` is not left running after the
        // client is gone.
        let session_for_cleanup_task = session_for_completion.clone();
        let completion_task = tokio::spawn(async move {
            let mut client_disconnected = false;
            {
                let wait = tokio::time::timeout(
                    bridge_turn_timeout_secs,
                    session_for_cleanup_task.wait_for_completion(),
                );
                tokio::pin!(wait);
                let outcome = tokio::select! {
                    _ = tx.closed() => {
                        client_disconnected = true;
                        None
                    }
                    result = &mut wait => Some(result),
                };

                if let Some(result) = outcome {
                    match result {
                        Ok(Ok(output)) => {
                            tracing::debug!(target: "bridge.cli", session_id = %session_id_for_cleanup, "CLI completed");
                            // Streaming path already handled event delivery in most cases.
                            // Only attempt fallback if nothing was sent and session produced output.
                            if !done_sent_final {
                                if let Some(reasoning) = output.reasoning.filter(|r| !r.trim().is_empty()) {
                                    let _ = tx.send(crate::reasoning::RunEvent::ReasoningStart { block: 0, kind: crate::reasoning::ReasoningKind::Raw }).await;
                                    let _ = tx.send(crate::reasoning::RunEvent::ReasoningDelta { block: 0, text: reasoning }).await;
                                    let _ = tx.send(crate::reasoning::RunEvent::ReasoningEnd { block: 0 }).await;
                                }
                                if !output.content.is_empty() && output.content != collected_content_final {
                                    let _ = tx.send(crate::reasoning::RunEvent::Text { text: output.content }).await;
                                }
                                if let Some(mut calls) = output.tool_calls.filter(|v| !v.is_empty()) {
                                    crate::openai::tools::unalias_tool_calls(&mut calls, request_tools_for_cleanup.as_slice());
                                    let _ = tx.send(crate::reasoning::RunEvent::ToolCalls { calls }).await;
                                }
                                let _ = tx.send(crate::reasoning::RunEvent::Done { reason: crate::reasoning::FinishReason::Stop }).await;
                            }
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(target: "bridge.cli", session_id = %session_id_for_cleanup, error = %e, "CLI completion error after streaming");
                        }
                        Err(_) => {
                            tracing::warn!(target: "bridge.cli", session_id = %session_id_for_cleanup, "CLI completion timed out after streaming");
                        }
                    }
                }
            }
            if client_disconnected {
                tracing::info!(
                    target: "bridge.cli",
                    session_id = %session_id_for_cleanup,
                    keep_alive = keep_alive_flag,
                    should_store = should_store_flag,
                    "client disconnected during CLI stream"
                );
            }

            // Cleanup session
            if client_disconnected && !(keep_alive_flag && should_store_flag) {
                // Client gone and session is not resumable: do not keep an abandoned mid-turn session alive.
                // Remove from persistent cache if present, then close.
                let mut sessions = persistent_sessions_clone.write().await;
                if let Some(old) = sessions.remove(&session_id_for_cleanup) {
                    drop(sessions);
                    let _ = old.session.close().await;
                } else {
                    drop(sessions);
                    let _ = session_for_cleanup_task.close().await;
                }
            } else if !keep_alive_flag {
                let _ = session_for_cleanup_task.close().await;
            } else if should_store_flag {
                // Store session for reuse (including resumable sessions after client disconnect,
                // so the next turn can resume instead of forcing a cold restart).
                // Bound the persistent-session cache the same way as the
                // non-stream path (TTL + cap) so CLI child processes don't pile up.
                let mut sessions = persistent_sessions_clone.write().await;
                let now = std::time::Instant::now();
                let expired: Vec<String> = sessions
                    .iter()
                    .filter(|(_, p)| now.duration_since(p.created_at) >= keep_alive_ttl_for_cleanup)
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in expired {
                    if let Some(old) = sessions.remove(&key) {
                        let _ = old.session.close().await;
                    }
                }
                while sessions.len() >= max_persistent_sessions() {
                    let oldest = sessions
                        .iter()
                        .min_by_key(|(_, p)| p.created_at)
                        .map(|(k, _)| k.clone());
                    let Some(key) = oldest else { break };
                    if let Some(old) = sessions.remove(&key) {
                        let _ = old.session.close().await;
                    }
                }
                sessions.insert(
                    session_id_for_cleanup.clone(),
                    PersistentSession { session: session_for_cleanup_task, created_at: now },
                );
            }
            let _ = session_id_for_cleanup;
            let _ = mcp_session_id_for_cleanup;
        });

        // Bound the completion task so it cannot hold a dead CLI session
        // forever. The bridge/CLI close path is already time-bounded, but a
        // stuck wait_for_completion or cleanup lock must not leak the session
        // Arc (and its child handle) indefinitely.
        tokio::spawn(async move {
            let max_wait = bridge_turn_timeout_secs + std::time::Duration::from_secs(30);
            match tokio::time::timeout(max_wait, completion_task).await {
                Ok(_) => {}
                Err(_) => {
                    tracing::warn!(
                        target: "bridge.cli",
                        session_id = %session_id_for_timeout_outer,
                        "stream completion cleanup timed out; forcing session close"
                    );
                    let _ = session_for_completion.close().await;
                }
            }
        });
        // Normal cleanup tasks are spawned; the drop guard must not also close.
        cleanup_guard.armed = false;

        streaming_result
    }
}








// Token-saver unit tests for per-(session,model) stored CLI sessions.
#[cfg(test)]
mod token_saver_tests {
    use super::*;
    use crate::config::ProviderConfig;

    fn test_provider() -> BridgeCliProvider {
        let config = ProviderConfig {
            id: "opencode".to_string(),
            ..Default::default()
        };
        BridgeCliProvider::new(config, None, None, None).expect("test provider")
    }

    #[tokio::test]
    async fn mismatch_does_not_evict_other_model() {
        let p = test_provider();
        p.remember_opencode_session("sess1", Some("ses_abc".into()), "opencode/model-a").await;
        p.remember_opencode_session("sess1", Some("ses_xyz".into()), "opencode/model-b").await;
        assert_eq!(
            p.stored_opencode_session_for_model("sess1", "opencode/model-a").await,
            Some("ses_abc".into())
        );
        assert_eq!(
            p.stored_opencode_session_for_model("sess1", "opencode/model-b").await,
            Some("ses_xyz".into())
        );
        // model-a entry still present after model-b lookup (no cross-model eviction)
        assert_eq!(
            p.stored_opencode_session_for_model("sess1", "opencode/model-a").await,
            Some("ses_abc".into())
        );
    }

    #[tokio::test]
    async fn no_entry_returns_none_without_side_effects() {
        let p = test_provider();
        assert_eq!(
            p.stored_opencode_session_for_model("sess_missing", "opencode/model-a").await,
            None
        );
        // nothing was inserted
        assert_eq!(
            p.stored_opencode_session_for_model("sess_missing", "opencode/model-a").await,
            None
        );
    }

    #[tokio::test]
    async fn capacity_evicts_oldest_per_model_only() {
        let p = test_provider();
        const N: usize = 513;
        for i in 0..N {
            p.remember_opencode_session(
                &format!("sess_cap_{}", i),
                Some(format!("ses_{}", i).into()),
                "model-a",
            )
            .await;
        }
        // oldest (sess_cap_0) evicted at capacity for model-a
        assert_eq!(
            p.stored_opencode_session_for_model("sess_cap_0", "model-a").await,
            None
        );
        // newest retained
        assert_eq!(
            p.stored_opencode_session_for_model(&format!("sess_cap_{}", N - 1), "model-a").await,
            Some(format!("ses_{}", N - 1).into())
        );
        // model-b on the same sessions is untouched (separate key space)
        p.remember_opencode_session("sess_cap_0", Some("ses_b".into()), "model-b").await;
        assert_eq!(
            p.stored_opencode_session_for_model("sess_cap_0", "model-b").await,
            Some("ses_b".into())
        );
    }
}

#[cfg(test)]
mod tool_priority_tests {
    use super::*;
    use crate::bridge::ToolSchema;

    fn ts(name: &str) -> ToolSchema {
        ToolSchema { name: name.to_string(), description: name.to_string(), parameters: serde_json::json!({"type":"object"}), provider: "p".into(), workspace: "w".into() }
    }

    #[test]
    fn prioritizes_namespaced_vps_and_team_tools() {
        let schemas = vec![
            ts("mcp__browser__click"),
            ts("mcp__vps-mcp__run_command"),
            ts("mcp__aionui-team__team_members"),
            ts("random_tool"),
            ts("Read"),
        ];
        let prefixes = vec!["team_".into(), "vps-mcp".into(), "run_command".into()];
        let out = BridgeCliProvider::prioritize_tool_schemas(schemas, &prefixes, &[], "tolong cek node vps");
        let names: Vec<String> = out.iter().map(|t| t.name.clone()).collect();
        // core first
        assert_eq!(names[0], "Read");
        // vps/team namespaced should be ahead of unrelated
        let pos_vps = names.iter().position(|n| n == "mcp__vps-mcp__run_command").unwrap();
        let pos_team = names.iter().position(|n| n == "mcp__aionui-team__team_members").unwrap();
        let pos_rand = names.iter().position(|n| n == "random_tool").unwrap();
        assert!(pos_vps < pos_rand);
        assert!(pos_team < pos_rand);
    }

    #[test]
    fn recent_used_boosts_tool() {
        let schemas = vec![
            ts("alpha"),
            ts("beta"),
            ts("gamma"),
        ];
        let out = BridgeCliProvider::prioritize_tool_schemas(schemas, &[], &["gamma".to_string()], "");
        let names: Vec<String> = out.iter().map(|t| t.name.clone()).collect();
        assert_eq!(names[0], "gamma");
    }

    fn msg(role: &str, text: &str) -> crate::types::ChatMessage {
        crate::types::ChatMessage::text(role, text)
    }

    fn texts(msgs: &[crate::types::ChatMessage]) -> Vec<String> {
        msgs.iter()
            .filter_map(|m| m.content.clone())
            .collect()
    }

    #[test]
    fn cli_render_drops_superseded_unanswered_user_prompt() {
        // Interrupted turn: P2 never got an Assistant reply before P3 arrived.
        let msgs = vec![
            msg("user", "P1"),
            msg("assistant", "A1"),
            msg("user", "P2-interrupted"),
            msg("user", "P3-latest"),
        ];
        let out = cli_render_messages(&msgs, false);
        let joined = texts(&out).join("\n");
        assert!(joined.contains("P3-latest"), "latest kept: {joined}");
        assert!(!joined.contains("P2-interrupted"), "superseded dropped: {joined}");
        assert!(joined.contains("superseded"), "marker present: {joined}");
        // Answered P1 kept.
        assert!(joined.contains("P1"));
    }

    #[test]
    fn cli_render_resumed_widens_to_previous_exchanges() {
        // Model switch-back: resumed CLI session last saw P1; client history
        // has moved on. Delta widening must re-include answered exchanges.
        let msgs = vec![
            msg("user", "P1"),
            msg("assistant", "A1"),
            msg("user", "P2"),
            msg("assistant", "A2"),
            msg("user", "P3-latest"),
        ];
        let out = cli_render_messages(&msgs, true);
        let joined = texts(&out).join("\n");
        assert!(joined.contains("P1"), "widened P1: {joined}");
        assert!(joined.contains("P2"), "widened P2: {joined}");
        assert!(joined.contains("A2"), "widened A2: {joined}");
        assert!(joined.contains("P3-latest"), "delta P3: {joined}");
        // Answered prompts are not superseded: no marker.
        assert!(!joined.contains("superseded"));
    }

    #[test]
    fn cli_render_resumed_tool_continuation_keeps_narrow_delta() {
        // Pure tool continuation: no new genuine user in delta -> no widening.
        let msgs = vec![
            msg("user", "P1"),
            msg("assistant", "A1"),
            msg("tool", "{\"ok\":true}"),
        ];
        let out = cli_render_messages(&msgs, true);
        let joined = texts(&out).join("\n");
        assert!(joined.contains("\"ok\":true"), "tool result kept: {joined}");
        assert!(!joined.contains("P1"), "no widening on tool continuation: {joined}");
    }
}
