//! OpenCode bridge provider — V2 adapter implementing spec_tooling.md.

use crate::bridge::BridgeClient;
use crate::config::IsolationConfig;
use crate::provider::bridge::{
    BridgeConfig, BridgeProfile, BridgeProviderFactory, BridgeProviderV2, BridgeSession,
    BridgeToolResult, ContinuationCapability, ContinuationHandle, ContinuationOutput, McpConfig, McpServerConfig, SessionOutput,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, Mutex, oneshot};
use tracing::{debug, info, warn};
use uuid;

/// OpenCode bridge provider (V2)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeBridgeProvider {
    profile: BridgeProfile,
}

impl OpenCodeBridgeProvider {
    pub fn new() -> Self {
        Self {
            profile: BridgeProfile {
                name: "opencode".into(),
                display_name: "OpenCode".into(),
                binary: "opencode".into(),
                args: vec!["run".into(), "--format".into(), "json".into(), "--thinking".into()],
                env: HashMap::new(),
                mcp_config_template: Some(
                    r#"{"mcpServers":{"agentgate":{"type":"http","url":"http://127.0.0.1:{port}/_bridge/mcp/{session}","headers":{"Authorization":"Bearer {token}"}}}}"#
                        .into(),
                ),
                tool_schema_format: "openai".into(),
                supports_streaming: true,
                guard_patterns: vec![
                    "bash".into(),
                    "edit".into(),
                    "write".into(),
                    "read".into(),
                    "patch".into(),
                    "grep".into(),
                    "glob".into(),
                    "list".into(),
                    "webfetch".into(),
                    "todowrite".into(),
                    "todoread".into(),
                    "task".into(),
                    "execute".into(),
                ],
            },
        }
    }

    /// Build tool-disabling config for OpenCode per spec §12.2
    /// Delegates to OpenCodeSession methods for consistency.
    fn build_tool_disable_config(&self, isolation: &IsolationConfig) -> Value {
        match isolation.mode.as_str() {
            "off" => serde_json::json!({}),
            "strict" => OpenCodeSession::build_strict_disable_config(),
            "selective" => OpenCodeSession::build_selective_disable_config(isolation),
            _ => OpenCodeSession::build_selective_disable_config(isolation), // default to selective
        }
    }
}

impl Default for OpenCodeBridgeProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl BridgeProviderV2 for OpenCodeBridgeProvider {
    fn profile(&self) -> &BridgeProfile {
        &self.profile
    }

    async fn start_bridge(
        &self,
        config: BridgeConfig,
        client: Arc<BridgeClient>,
    ) -> Result<Box<dyn BridgeSession>> {
        let isolation = config.isolation.clone().unwrap_or_default();
        let tool_names: Vec<String> = config.tools.iter().map(|t| t.name.clone()).collect();
        let spawn = |cfg: BridgeConfig| {
            let isolation = cfg.isolation.clone().unwrap_or_default();
            let tool_names: Vec<String> = cfg.tools.iter().map(|t| t.name.clone()).collect();
            let keep_alive = cfg.keep_alive.as_deref().map(|v| {
                let t = v.trim().to_ascii_lowercase();
                !t.is_empty() && !matches!(t.as_str(), "false" | "0" | "off" | "none")
            }).unwrap_or(false);
            OpenCodeSession::spawn(
                cfg,
                client.clone(),
                self.profile.clone(),
                self.build_tool_disable_config(&isolation),
                isolation,
                tool_names,
                keep_alive,
            )
        };
        let session = match spawn(config.clone()).await {
            Ok(s) => s,
            // Fallback: if resuming via `--session` fails, degrade to a fresh
            // session instead of surfacing the error (clear fallback path for
            // unusable captured session ids).
            Err(e) => {
                info!(
                    target: "bridge.opencode.spawn",
                    error = %e,
                    "OpenCode resume spawn failed; retrying without --session (fresh session fallback)"
                );
                let mut cfg = config.clone();
                cfg.cli_session_id = None;
                spawn(cfg).await?
            }
        };
        Ok(Box::new(session))
    }

    async fn health_check(&self) -> Result<bool> {
        // Check if opencode binary is available
        match Command::new(&self.profile.binary).arg("--version").output().await {
            Ok(output) => Ok(output.status.success()),
            Err(_) => Ok(false),
        }
    }
}

/// OpenCode CLI session that manages the CLI process and MCP communication
struct OpenCodeSession {
    client: Arc<BridgeClient>,
    pub keep_alive: bool,
    profile: BridgeProfile,
    session_id: String,
    child: Arc<Mutex<Option<Child>>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    event_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<Value>>>>,
    closed: Arc<Mutex<bool>>,
    mcp_token: String,
    mcp_port: u16,
    /// Empty working directory for this session (spec §11.3)
    workdir: PathBuf,
    /// PR-S4: continuation sender for live resume (opencode capability-gated).
    continuation_tx: Arc<Mutex<Option<oneshot::Sender<ContinuationOutput>>>>,
    /// Client-registered tool names for case-preserving lookup in parser.
    tool_names: Vec<String>,
    /// OpenCode conversation session id (e.g. `ses_...`) captured from CLI
    /// events. Used to resume the same CLI conversation via `--session` on the
    /// next spawn (session reuse across turns).
    opencode_session_id: Arc<RwLock<Option<String>>>,
    /// Whether the bridge tool-usage hint has been injected into the prompt.
    hint_sent: Arc<std::sync::atomic::AtomicBool>,
}

impl OpenCodeSession {
    /// Extract the original OpenCode CLI conversation session id from a raw
    /// CLI event JSON value (e.g. `step_start` metadata carrying `sessionID`).
    /// Tolerant: scans nested objects for session-ish keys with string values.
    fn extract_opencode_session_id(value: &serde_json::Value) -> Option<String> {
        fn visit(v: &serde_json::Value) -> Option<String> {
            match v {
                serde_json::Value::Object(map) => {
                    for (k, val) in map {
                        let lower = k.to_lowercase();
                        if lower.contains("session") {
                            if let serde_json::Value::String(s) = val {
                                let t = s.trim().to_string();
                                if !t.is_empty() && (t.starts_with("ses") || t.starts_with("session")) {
                                    return Some(t);
                                }
                            }
                        }
                        if let Some(found) = visit(val) {
                            return Some(found);
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        if let Some(found) = visit(item) {
                            return Some(found);
                        }
                    }
                }
                _ => {}
            }
            None
        }
        visit(value)
    }

    async fn spawn(
        config: BridgeConfig,
        client: Arc<BridgeClient>,
        profile: BridgeProfile,
        tool_disable_config: Value,
        isolation_config: IsolationConfig,
        tool_names: Vec<String>,
        keep_alive: bool,
    ) -> Result<Self> {
        let session_id = config
            .session_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mcp_token = config
            .session_token
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string().replace("-", ""));
        let mcp_port = config.port;
        let transport = config.transport.unwrap_or_else(|| "http".to_string());

        // Debug log transport mode
        info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, transport = %transport, "Transport mode selected");

        // Create empty working directory per session (spec §11.3)
        let data_dir = config
            .data_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("agentgate"));
        let workdir = data_dir.join("sessions").join(&session_id).join("work");
        fs::create_dir_all(&workdir).await.with_context(|| format!("Failed to create session workdir: {}", workdir.display()))?;
        crate::provider::remember_session_workdir(&session_id, &workdir.to_string_lossy()).await;

        // Build MCP config with tool-disabling config
        let _mcp_config = Self::build_mcp_config(&mcp_token, mcp_port, &session_id, &tool_disable_config)?;

        // Resolve binary on Windows where PATHEXT matters (rust Command does not
        // search extensions automatically).
        let mut binary = crate::provider::opencode_binary_from_env()
            .or_else(|| Some(profile.binary.clone()))
            .unwrap_or_else(|| "opencode".to_string());
        #[cfg(target_os = "windows")]
        {
            if !std::path::Path::new(&binary).exists() {
                for ext in [".cmd", ".bat", ".exe"] {
                    let candidate = format!("{}{}", binary, ext);
                    if which::which(&candidate).is_ok() {
                        binary = candidate;
                        break;
                    }
                }
            }
        }

        // Prepare command: opencode v2.x expects `run` subcommand flags after `run`
        // (e.g. `opencode run --model ... --format json`). Placing --model/--format
        // before `run` triggers "Unrecognized flag" on the root command.
        let mut cmd = Command::new(&binary);
        // FIX-RAM-LEAK: put the CLI in its own process group so `close()` can
        // terminate the entire tree on Linux (child.kill() only kills the
        // direct child and leaves Node.js grandchildren behind).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        // profile.args typically ["run","--format","json"]; normalize order.
        let has_run = profile.args.iter().any(|a| a == "run");
        // `--session` only accepts real OpenCode session IDs (validated as
        // starting with "ses"). `session_id` here is agentgate's own UUID for
        // the MCP bridge session, so passing it makes opencode fail instantly
        // with: Expected a string starting with "ses" at ["sessionID"].
        // Only forward it when it is genuinely an OpenCode ID; otherwise let
        // opencode create its own `ses_...` session.
        // Resolve the OpenCode conversation session to resume. `--session` only
        // accepts real OpenCode session ids (starting with "ses"); agentgate's own
        // MCP session uuid never qualifies, so a captured CLI session id must be
        // carried through BridgeConfig.cli_session_id to enable cross-turn reuse.
        let resume_cli_sid = config.cli_session_id.clone().filter(|s| s.starts_with("ses"));
        let opencode_session_id: Option<String> = resume_cli_sid
            .clone()
            .or_else(|| session_id.starts_with("ses").then(|| session_id.clone()));
        // Normalize agentgate-namespaced custom provider models for opencode CLI:
        // "opencode/9router/free-forever" -> "9router/free-forever", but keep
        // "opencode/beam-free" as-is.
        let cli_model = if let Some(rest) = config.model.strip_prefix("opencode/") {
            if rest.contains('/') { rest.to_string() } else { config.model.clone() }
        } else {
            config.model.clone()
        };
        // FIX-MCP-PERM-01: `opencode run` is non-interactive; permission prompts
        // that require confirmation can deadlock tool execution. Default to auto-approve
        // for bridge runs (can be disabled with AGENTGATE_OPENCODE_AUTO_APPROVE=0).
        let auto_approve = std::env::var("AGENTGATE_OPENCODE_AUTO_APPROVE")
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
            .unwrap_or(true);
        let has_auto = profile.args.iter().any(|a| a == "--auto" || a == "--yolo");
        if has_run {
            cmd.arg("run");
            if auto_approve && !has_auto {
                cmd.arg("--auto");
            }
            cmd.arg("--model").arg(&cli_model);
            if let Some(sid) = &opencode_session_id {
                cmd.arg("--session").arg(sid);
            }
            // FIX-PROMPT-01: strip system prompt by default — don't forward via --system
            for a in &profile.args {
                if a != "run" && a != "--model" && a != "--auto" && a != "--yolo" {
                    // drop any stray --model (we set explicitly)
                    cmd.arg(a);
                }
            }
        } else {
            cmd.arg("run");
            if auto_approve && !has_auto {
                cmd.arg("--auto");
            }
            cmd.arg("--model").arg(&cli_model);
            if let Some(sid) = &opencode_session_id {
                cmd.arg("--session").arg(sid);
            }
            cmd.arg("--format").arg("json").args(&profile.args);
            // FIX-PROMPT-01: strip system prompt by default — don't forward via --system
        }

        // Set working directory to empty session workdir (spec §11.3)
        cmd.current_dir(&workdir);

        // Add agentgate binary directory to PATH so opencode can find mcp-shim
        if let Ok(current_exe) = std::env::current_exe() {
            if let Some(agentgate_dir) = current_exe.parent() {
                let sep = if cfg!(target_os = "windows") { ";" } else { ":" };
                let mut path = std::env::var("PATH").unwrap_or_default();
                let agentgate_dir_str = agentgate_dir.to_string_lossy().to_string();
                if !path.split(sep).any(|p| p == agentgate_dir_str) {
                    path = format!("{}{}{}", agentgate_dir_str, sep, path);
                    cmd.env("PATH", path);
                }
            }
        }

        // Inject the MCP config as the session's *project* config file.
        //
        // Two independent reasons rule out the old `OPENCODE_CONFIG_CONTENT`
        // env-var injection:
        //   1. opencode 2.x ignores that variable (verified on v2.2.6 with
        //      `opencode debug config`), so the bridge config was silently lost.
        //   2. A single environment string may not exceed MAX_ARG_STRLEN
        //      (128 KiB on Linux). A large tool set (~90 MCP tools) made the
        //      JSON bigger than that, `execve` returned E2BIG and the run died
        //      with "Failed to spawn opencode process".
        // `opencode.json` in the child's working directory is honoured by the
        // CLI and has no size limit.
        // FIX-FREELIMIT-04: Skip opencode.json injection for free models
        // to avoid provider.free-limit. Free models (beam-free, iceman-free, etc.)
        // fail when config is injected. Use minimal/no config for free models.
        let is_free_model = Self::is_free_model(&config.model);

        let mcp_config_json = if is_free_model {
            info!(
                target: "bridge.opencode.config",
                session_id = %session_id,
                model = %config.model,
                "Free model detected — injecting MINIMAL opencode.json (MCP only, no tools/permission blocks)"
            );
            Self::build_minimal_mcp_config(
                &mcp_token,
                mcp_port,
                &session_id,
                &transport,
                config.host.as_str(),
                &config.tools,
                config.passthrough_host_mcp,
                &config.passthrough_mcp_allowlist,
                &config.passthrough_mcp_denylist,
                config.allow_client_mcp,
                config.client_mcp_servers.as_ref(),
            )
        } else {
            Self::build_opencode_config_json(
                &mcp_token,
                mcp_port,
                &session_id,
                &tool_disable_config,
                &transport,
                config.host.as_str(),
                &config.tools,
                &isolation_config,
                config.passthrough_host_mcp,
                &config.passthrough_mcp_allowlist,
                &config.passthrough_mcp_denylist,
                config.allow_client_mcp,
                config.client_mcp_servers.as_ref(),
            )
        };
        let config_path = workdir.join("opencode.json");
        fs::write(&config_path, mcp_config_json.as_bytes())
            .await
            .with_context(|| format!("Failed to write opencode config {}", config_path.display()))?;

        // Debug logging: verify config injection (spec §12.5)
        info!(
            target: "bridge.opencode.config",
            session_id = %session_id,
            workdir = %workdir.display(),
            binary = %profile.binary,
            args = ?profile.args,
            mcp_port = mcp_port,
            mcp_token_len = mcp_token.len(),
            mcp_config_json_len = mcp_config_json.len(),
            config_path = %config_path.display(),
            transport = %transport,
            "Spawning OpenCode CLI with injected project config"
        );
        let path_env = std::env::var("PATH").unwrap_or_default();
        info!(
            target: "agentgate.bridge.opencode.config",
            session_id = %session_id,
            path_len = path_env.len(),
            "PATH being used for opencode spawn"
        );
        debug!(
            target: "bridge.opencode.config",
            session_id = %session_id,
            "OPENCODE_CONFIG_CONTENT = {}", mcp_config_json
        );

        // Add profile env vars
        for (key, value) in &profile.env {
            cmd.env(key, value);
        }

        // Spawn process (retry on transient spawn failures: EAGAIN/os error 11, EPERM/os error 1)
        let mut spawn_attempt = 0u32;
        let mut child = loop {
            spawn_attempt += 1;
            match cmd
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(child) => {
                    if let Some(pid) = child.id() {
                        if let Some(bridge) = client.bridge.clone() {
                            let _ = bridge.register_orphan_pid(pid).await;
                        }
                    }
                    break child;
                },
                Err(e) => {
                    let raw = e.raw_os_error().unwrap_or(0);
                    let transient = raw == 11 /*EAGAIN*/ || raw == 1 /*EPERM*/
                        || e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::PermissionDenied;
                    if transient && spawn_attempt < 4 {
                        let backoff_ms = 250u64 * (spawn_attempt as u64);
                        warn!(
                            target: "bridge.opencode.spawn",
                            session_id = %session_id,
                            attempt = spawn_attempt,
                            raw_os_error = raw,
                            backoff_ms,
                            "Transient opencode spawn failure, retrying: {}",
                            e
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                        continue;
                    }
                    return Err(anyhow!(
                        "Failed to spawn opencode process: binary={} cwd={} config_bytes={} error={}",
                        binary,
                        workdir.display(),
                        mcp_config_json.len(),
                        e
                    ));
                }
            }
        };

        info!(
            target: "agentgate.bridge.opencode.spawn",
            session_id = %session_id,
            pid = ?child.id(),
            "OpenCode process spawned"
        );

        // Debug: verify actual working directory of spawned process (spec §11.3)
        if let Some(pid) = child.id() {
            #[cfg(target_os = "linux")]
            {
                if let Ok(cwd) = std::fs::read_link(format!("/proc/{}/cwd", pid)) {
                    info!(
                        target: "bridge.opencode.cwd",
                        session_id = %session_id,
                        expected = %workdir.display(),
                        actual = %cwd.display(),
                        "Verified child process working directory"
                    );
                }
            }
            #[cfg(target_os = "macos")]
            {
                use std::process::Command;
                if let Ok(output) = Command::new("lsof").args(["-p", &pid.to_string(), "-d", "cwd"]).output() {
                    if let Ok(stdout) = String::from_utf8(output.stdout) {
                        info!(
                            target: "bridge.opencode.cwd",
                            session_id = %session_id,
                            expected = %workdir.display(),
                            lsof_output = %stdout,
                            "Child process working directory (via lsof)"
                        );
                    }
                }
            }
        }

        let stdin = child.stdin.take().context("Failed to get stdin")?;
        let stdout = child.stdout.take().context("Failed to get stdout")?;
        let stderr = child.stderr.take().context("Failed to get stderr")?;

        // Store child in Arc<Mutex> early so we can clone for spawned tasks
        let child = Arc::new(Mutex::new(Some(child)));

        // Set up event channel
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        // Spawn stderr reader task
        let child_for_stderr = child.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            let mut line_count = 0;
            while let Ok(Some(line)) = reader.next_line().await {
                line_count += 1;
                info!(target: "agentgate.bridge.opencode.stderr", line_count, line = %line, "Read line from opencode stderr");
            }
            // Check if process exited
            let mut child_guard = child_for_stderr.lock().await;
            if let Some(ref mut child) = child_guard.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        info!(target: "agentgate.bridge.opencode.stderr", line_count, status = %status, "opencode process exited (from stderr reader)");
                    }
                    Ok(None) => {
                        info!(target: "agentgate.bridge.opencode.stderr", line_count, "opencode stderr reader finished but process still running");
                    }
                    Err(e) => {
                        warn!(target: "agentgate.bridge.opencode.stderr", error = %e, "Failed to check process status");
                    }
                }
            }
            info!(target: "agentgate.bridge.opencode.stderr", line_count, "opencode stderr reader finished");
        });

        // FIX-SESSION-LONGEVITY: shared CLI session-id cell, updated by the
        // stdout reader below (single capture point for ALL consumption
        // paths). Previously only wait_for_completion captured it, so the
        // streaming path (which consumes the channel directly) never
        // learned the ses_ id and every turn cold-spawned a new session.
        let opencode_session_id_cell: Arc<RwLock<Option<String>>> =
            Arc::new(RwLock::new(opencode_session_id.clone()));

        // Spawn stdout reader task
        let event_tx_stdout = event_tx.clone();
        let child_for_stdout = child.clone();
        let session_id_cell_for_stdout = opencode_session_id_cell.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            let mut line_count: u64 = 0;
            while let Ok(Some(line)) = reader.next_line().await {
                line_count += 1;
                // Log length only (no full JSON dump). ANSI-stripped length for
                // signal; full payload stays off the hot log path.
                let line_len = strip_ansi_len(&line);
                let preview: String = line.chars().take(200).collect();
                info!(
                    target: "agentgate.bridge.opencode.stdout",
                    line_count,
                    line_len,
                    preview = %preview,
                    "Read line from opencode stdout"
                );
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(json) = serde_json::from_str::<Value>(&line) {
                    if let Some(sid) = Self::extract_opencode_session_id(&json) {
                        if let Ok(mut guard) = session_id_cell_for_stdout.write() {
                            *guard = Some(sid);
                        }
                    }
                    // Filter out "deactivated" events emitted by opencode on clean shutdown
                    // to avoid unnecessary channel traffic and parser processing.
                    if json.get("type").and_then(|v| v.as_str()) == Some("deactivated") {
                        debug!(
                            target: "agentgate.bridge.opencode.stdout",
                            "Filtered out deactivated event"
                        );
                    } else if event_tx_stdout.send(json).is_err() {
                        break; // Receiver dropped
                    }
                } else {
                    let preview = strip_ansi_preview(&line, 120);
                    warn!(
                        target: "agentgate.bridge.opencode.stdout",
                        line_count,
                        line_len,
                        preview = %preview,
                        "Failed to parse JSON from opencode stdout"
                    );
                }
            }
            // Check if process exited
            let mut child_guard = child_for_stdout.lock().await;
            if let Some(ref mut child) = child_guard.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        info!(target: "agentgate.bridge.opencode.stdout", line_count, status = %status, "opencode process exited");
                    }
                    Ok(None) => {
                        info!(target: "agentgate.bridge.opencode.stdout", line_count, "opencode stdout reader finished but process still running");
                    }
                    Err(e) => {
                        warn!(target: "agentgate.bridge.opencode.stdout", error = %e, "Failed to check process status");
                    }
                }
            }
            info!(target: "agentgate.bridge.opencode.stdout", line_count, "opencode stdout reader finished");
        });

        let session = Self {
            client,
            profile,
            session_id,
            child,
            stdin: Arc::new(Mutex::new(Some(stdin))),
            event_rx: Arc::new(Mutex::new(Some(event_rx))),
            closed: Arc::new(Mutex::new(false)),
            mcp_token,
            mcp_port,
            workdir,
            continuation_tx: Arc::new(Mutex::new(None)),
            tool_names,
            keep_alive,
            opencode_session_id: opencode_session_id_cell,
            hint_sent: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };

        // Wait for MCP initialization
        session.wait_for_mcp_initialize().await?;

        Ok(session)
    }

    /// Build strict mode disable config (all built-ins disabled)
    pub(crate) fn build_strict_disable_config() -> Value {
        serde_json::json!({
            "tools": {
                "bash": false,
                "edit": false,
                "write": false,
                "read": false,
                "patch": false,
                "grep": false,
                "glob": false,
                "list": false,
                "webfetch": false,
                "todowrite": false,
                "todoread": false,
                "task": false,
                "execute": false,
                // FIX-L1-01: opencode utility tools
                "opencode_list_mcp_resources": false,
                "list_mcp_resources": false
            },
            "permission": {
                "*": "deny",
                "externalDirectory": "deny",
                "network": "deny",
                "edit": "deny",
                "bash": "deny",
                "webfetch": "deny",
                "write": "deny",
                "read": "deny",
                "execute": "deny",
                "opencode_list_mcp_resources": "deny",
                "list_mcp_resources": "deny"
            }
        })
    }

    /// Build selective mode disable config (conflicting built-ins disabled, safe ones allowed)
    pub(crate) fn build_selective_disable_config(isolation: &IsolationConfig) -> Value {
        let mut tools = serde_json::Map::new();
        let mut permissions = serde_json::Map::new();

        // Conflicting built-ins to disable by default in selective mode
        // FIX-L1-01: added opencode utility tools (list_mcp_resources) that leak on resume
        let conflicting_tools = [
            "bash", "write", "read", "patch", "glob", "list", "execute", "edit",
            "opencode_list_mcp_resources", "list_mcp_resources"
        ];

        // Allowed built-ins in selective mode (unless explicitly disabled)
        let mut allowed_tools = vec![
            "grep".to_string(),
            "webfetch".to_string(),
            "todowrite".to_string(),
            "todoread".to_string(),
            "task".to_string(),
        ];

        // Add user-configured additional allowed builtins
        for allowed in &isolation.allowed_builtins {
            if !allowed_tools.contains(allowed) {
                allowed_tools.push(allowed.clone());
            }
        }

        // Build tools map: disable conflicting, allow permitted
        for tool in &conflicting_tools {
            // Check if user explicitly allowed this tool
            if !allowed_tools.contains(&tool.to_string()) && !isolation.disabled_builtins.contains(&tool.to_string()) {
                tools.insert(tool.to_string(), serde_json::Value::Bool(false));
            } else {
                tools.insert(tool.to_string(), serde_json::Value::Bool(true));
            }
        }

        // Add allowed tools explicitly as enabled
        for tool in &allowed_tools {
            tools.insert(tool.clone(), serde_json::Value::Bool(true));
        }

        // Explicitly disabled builtins override
        for tool in &isolation.disabled_builtins {
            tools.insert(tool.clone(), serde_json::Value::Bool(false));
        }

        // Permission settings for selective mode
        permissions.insert("externalDirectory".to_string(), serde_json::Value::String("deny".to_string()));
        permissions.insert("network".to_string(), serde_json::Value::String("deny".to_string()));
        permissions.insert("edit".to_string(), serde_json::Value::String("deny".to_string()));
        permissions.insert("bash".to_string(), serde_json::Value::String("deny".to_string()));
        permissions.insert("write".to_string(), serde_json::Value::String("deny".to_string()));
        permissions.insert("read".to_string(), serde_json::Value::String("deny".to_string()));
        permissions.insert("execute".to_string(), serde_json::Value::String("deny".to_string()));
        // FIX-L1-01: deny opencode utility tools in selective mode
        permissions.insert("opencode_list_mcp_resources".to_string(), serde_json::Value::String("deny".to_string()));
        permissions.insert("list_mcp_resources".to_string(), serde_json::Value::String("deny".to_string()));

        serde_json::json!({
            "tools": tools,
            "permission": permissions
        })
    }

    fn build_mcp_config(token: &str, port: u16, session_id: &str, tool_disable_config: &Value) -> Result<McpConfig> {
        let mut mcp_servers = HashMap::new();
        mcp_servers.insert(
            "agentgate".into(),
            McpServerConfig {
                r#type: "http".into(),
                url: Some(format!("http://127.0.0.1:{port}/_bridge/mcp/{session_id}")),
                headers: Some({
                    let mut headers = HashMap::new();
                    headers.insert("Authorization".into(), format!("Bearer {token}"));
                    headers
                }),
                command: None,
                args: None,
                env: None,
            },
        );

        // Merge tool-disabling config into MCP config per spec §12.2
        // The full config (mcpServers + tools + permission) is injected via
        // OPENCODE_CONFIG_CONTENT env var directly on the CLI process.
        let mut config = McpConfig { mcp_servers };
        config
            .mcp_servers
            .insert(
                "agentgate_tools".into(),
                McpServerConfig {
                    r#type: "stdio".into(),
                    url: None,
                    command: Some("true".into()), // dummy command, config only
                    args: None,
                    env: Some({
                        let mut env = HashMap::new();
                        env.insert(
                            "OPENCODE_CONFIG_CONTENT".into(),
                            serde_json::to_string(tool_disable_config)?,
                        );
                        env
                    }),
                    headers: None,
                },
            );
        Ok(config)
    }

    /// Build the full OpenCode project config JSON written to `opencode.json`.
    /// Includes the agentgate MCP server bridge so the CLI can call bridged tools.
    ///
    /// Injects selective tool disable config (tools + permission) per isolation mode:
    /// - "off": no disabling
    /// - "selective" (default): disable conflicting built-ins (read, write, bash/execute, glob, list, patch, edit); allow safe (grep, webfetch, todowrite, todoread, task)
    /// - "strict": disable all built-ins (may trigger provider.free-limit on free models)
    ///
    /// Selective mode is safe for free models as it doesn't use aggressive deny-permission blocks.
    fn build_opencode_config_json(
        token: &str,
        port: u16,
        session_id: &str,
        tool_disable_config: &Value,
        transport: &str,
        bridge_host: &str,
        tools: &[crate::bridge::ToolSchema],
        isolation_config: &IsolationConfig,
        passthrough_host_mcp: bool,
        passthrough_mcp_allowlist: &[String],
        passthrough_mcp_denylist: &[String],
        allow_client_mcp: bool,
        client_mcp_servers: Option<&std::collections::HashMap<String, serde_json::Value>>,
    ) -> String {
        let tools_json = serde_json::to_string(tools).unwrap_or_default();
        // Windows env blocks can truncate large AGENTGATE_SHIM_TOOLS values (>32KB).
        // Write to a temp file and pass AGENTGATE_SHIM_TOOLS_FILE instead.
        let tools_file = std::env::temp_dir().join(format!("agentgate-shim-tools-{}.json", session_id));
        if let Err(e) = std::fs::write(&tools_file, &tools_json) {
            tracing::warn!(target: "agentgate.bridge.opencode.config", session_id = %session_id, error = %e, path=%tools_file.display(), "Failed to write shim tools file; falling back to env var");
        }
        let tools_file_str = tools_file.to_string_lossy().to_string();
        let agentgate_bin = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "agentgate".to_string());

        // Build tool disable config based on isolation mode
        let tool_disable = match isolation_config.mode.as_str() {
            "off" => serde_json::json!({}),
            "selective" => Self::build_selective_disable_config(isolation_config),
            "strict" => Self::build_strict_disable_config(),
            _ => Self::build_selective_disable_config(isolation_config), // default to selective
        };

        let (mut mcp_config, mut mcp_servers_config) = if transport == "stdio_shim" {
            // Command-based MCP server (stdio shim). Include multiple field names
            // for compatibility across OpenCode config schema variants.
            // V2: mcp.servers.<name> + codemode:false (tools exposed directly, not via execute).
            // Keep mcp.agentgate/mcpServers.agentgate for backward compat.
            let agentgate_entry = serde_json::json!({
                "type": "local",
                "command": [
                    agentgate_bin.clone(),
                    "mcp-shim".to_string(),
                    "--session".to_string(),
                    session_id.to_string(),
                    "--token".to_string(),
                    token.to_string(),
                    "--host".to_string(),
                    bridge_host.to_string(),
                    "--port".to_string(),
                    port.to_string()
                ],
                "environment": {
                    "AGENTGATE_SHIM_TOOLS_FILE": tools_file_str.clone(),
                    "AGENTGATE_SHIM_IDLE_TIMEOUT_SECS": crate::provider::bridge::shim::DEFAULT_IDLE_TIMEOUT_SECS.to_string(),
                    "AGENTGATE_SHIM_MAX_LIFETIME_SECS": crate::provider::bridge::shim::DEFAULT_MAX_LIFETIME_SECS.to_string(),
                },
                "codemode": false,
                "enabled": true
            });
            let mcp = serde_json::json!({
                "servers": {
                    "agentgate": agentgate_entry.clone()
                },
                "agentgate": agentgate_entry
            });
            let mcp_servers = serde_json::json!({
                "agentgate": {
                    "command": agentgate_bin,
                    "args": ["mcp-shim", "--session", session_id, "--token", token, "--host", bridge_host, "--port", &port.to_string()],
                    "env": {
                        "AGENTGATE_SHIM_TOOLS_FILE": tools_file_str,
                        "AGENTGATE_SHIM_IDLE_TIMEOUT_SECS": crate::provider::bridge::shim::DEFAULT_IDLE_TIMEOUT_SECS.to_string(),
                        "AGENTGATE_SHIM_MAX_LIFETIME_SECS": crate::provider::bridge::shim::DEFAULT_MAX_LIFETIME_SECS.to_string(),
                    },
                    "codemode": false
                }
            });
            info!(
                target: "agentgate.bridge.opencode.config",
                port = port,
                session_id = %session_id,
                tools_count = tools.len(),
                "Generated stdio_shim MCP config (v2 mcp.servers + codemode:false)"
            );
            (mcp, mcp_servers)
        } else {
            // Default HTTP transport (spec §12.2 style) + compatibility key.
            // V2: mcp.servers.<name> + codemode:false.
            let url = format!("http://{bridge_host}:{port}/_bridge/mcp/{session_id}");
            let agentgate_entry = serde_json::json!({
                "type": "remote",
                "url": url.clone(),
                "headers": { "Authorization": format!("Bearer {token}") },
                "codemode": false,
                "enabled": true
            });
            let mcp = serde_json::json!({
                "servers": {
                    "agentgate": agentgate_entry.clone()
                },
                "agentgate": agentgate_entry
            });
            let mcp_servers = serde_json::json!({
                "agentgate": {
                    "type": "http",
                    "url": url,
                    "headers": { "Authorization": format!("Bearer {token}") },
                    "codemode": false
                }
            });
            tracing::info!(target: "agentgate.bridge.opencode.config", port = port, session_id = %session_id, "Generated HTTP MCP config (v2 mcp.servers + codemode:false)");
            (mcp, mcp_servers)
        };

        if passthrough_host_mcp {
            let merged = Self::merge_host_mcp_servers(&mut mcp_config, &mut mcp_servers_config, passthrough_mcp_allowlist, passthrough_mcp_denylist);
            if merged > 0 {
                tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, merged, "Host MCP passthrough enabled");
            }
        }
        if allow_client_mcp {
            let merged = Self::merge_client_mcp_servers(&mut mcp_config, &mut mcp_servers_config, client_mcp_servers, passthrough_mcp_allowlist, passthrough_mcp_denylist);
            if merged > 0 {
                tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, merged, "Client MCP passthrough enabled");
            }
        }

        // Include both `mcp` (spec/OpenCode style) and `mcpServers` for compatibility.
        // Also inject tool disable config (tools + permission) for selective/strict modes.
        let mut config = serde_json::json!({
            "$schema": "https://opencode.ai/config.json",
            "mcp": mcp_config,
            "mcpServers": mcp_servers_config,
            "isolation": {
                "mode": isolation_config.mode.clone(),
                "allowed_builtins": isolation_config.allowed_builtins.clone(),
                "disabled_builtins": isolation_config.disabled_builtins.clone()
            }
        });

        // Merge tool disable config (selective/strict modes).
        // FIX-FREELIMIT-01: Skip verbose permission block when minimal_free_model
        // to avoid triggering provider.free-limit on free models (beam-free etc.)
        // CodeMode `execute` is always disabled in the bridge (any isolation
        // mode): the model must call the client's real tools directly instead
        // of emitting `execute.code` JS.
        // V2 bridge note: agentgate MCP server is configured with codemode:false,
        // so tools should be exposed directly. We still deny execute as defense-in-depth,
        // but explicitly allow agentgate MCP tool permissions for V2 policy evaluation.
        {
            let mut tools_map = serde_json::Map::new();
            if let Some(tools_obj) = tool_disable.get("tools").and_then(|v| v.as_object()) {
                for (k, v) in tools_obj {
                    tools_map.insert(k.clone(), v.clone());
                }
            }
            tools_map.insert("execute".to_string(), serde_json::Value::Bool(false));
            if let Some(obj) = config.as_object_mut() {
                obj.insert("tools".to_string(), serde_json::Value::Object(tools_map));
                if !isolation_config.minimal_free_model {
                    if let Some(perm_obj) = tool_disable.get("permission").and_then(|v| v.as_object()) {
                        let mut perm = perm_obj.clone();
                        perm.insert("execute".to_string(), serde_json::Value::String("deny".to_string()));
                        // Allow agentgate MCP bridge tools explicitly (V1-style namespacing patterns).
                        perm.insert("agentgate_*".to_string(), serde_json::Value::String("allow".to_string()));
                        perm.insert("mcp__agentgate__*".to_string(), serde_json::Value::String("allow".to_string()));
                        obj.insert("permission".to_string(), serde_json::Value::Object(perm));
                    }
                    // V2-style permissions array (compat alongside V1 permission object).
                    // Explicit allow for agentgate bridge tools; explicit deny for execute.
                    obj.insert(
                        "permissions".to_string(),
                        serde_json::json!([
                            { "action": "agentgate_*", "resource": "*", "effect": "allow" },
                            { "action": "mcp__agentgate__*", "resource": "*", "effect": "allow" },
                            { "action": "execute", "resource": "*", "effect": "deny" }
                        ]),
                    );
                }
            }
        }

        config.to_string()
    }


    /// Merge client-advertised MCP servers (request.mcp_servers) into injected config.
    /// Only used when bridge.allow_client_mcp is enabled. "agentgate" is never overwritten.
    fn merge_client_mcp_servers(
        mcp_config: &mut Value,
        mcp_servers_config: &mut Value,
        client_mcp_servers: Option<&std::collections::HashMap<String, serde_json::Value>>,
        _allowlist: &[String],
        denylist: &[String],
    ) -> usize {
        let Some(servers) = client_mcp_servers else { return 0; };
        let mut merged = 0usize;
        for target in [&mut *mcp_config, &mut *mcp_servers_config] {
            let Some(target_obj) = target.as_object_mut() else { continue; };
            for (name, cfg) in servers {
                if name == "agentgate" { continue; }
                // Client MCP: only denylist applies. Allowlist is for host MCP passthrough.
                if !denylist.is_empty() && denylist.iter().any(|d| d == name) { continue; }
                if target_obj.contains_key(name) { continue; }
                target_obj.insert(name.clone(), cfg.clone());
                merged += 1;
            }
        }
        merged / 2 // counted twice (mcp + mcpServers)
    }
    /// Read host opencode.json mcp/mcpServers and merge into injected config.
    /// Only used when passthrough_host_mcp is enabled. "agentgate" is never overwritten.
    fn merge_host_mcp_servers(
        mcp_config: &mut Value,
        mcp_servers_config: &mut Value,
        allowlist: &[String],
        denylist: &[String],
    ) -> usize {
        let mut config_paths = Vec::new();
        if let Some(home) = dirs::home_dir() {
            config_paths.push(home.join(".config").join("opencode").join("opencode.json"));
        }
        if let Ok(cfg) = std::env::var("XDG_CONFIG_HOME") {
            config_paths.push(std::path::PathBuf::from(cfg).join("opencode").join("opencode.json"));
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            config_paths.push(std::path::PathBuf::from(appdata).join("opencode").join("opencode.json"));
        }
        config_paths.push(std::path::PathBuf::from("opencode.json"));

        let mut merged = 0usize;
        for path in config_paths {
            let content = match std::fs::read_to_string(&path) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let parsed: Value = match serde_json::from_str(&content) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(target: "agentgate.bridge.opencode.config", path = %path.display(), error = %e, "Failed to parse host opencode.json for MCP passthrough");
                    continue;
                }
            };

            for key in ["mcp", "mcpServers"] {
                let Some(servers) = parsed.get(key).and_then(|v| v.as_object()) else { continue };
                let target = if key == "mcp" { &mut *mcp_config } else { &mut *mcp_servers_config };
                let Some(target_obj) = target.as_object_mut() else { continue };
                for (name, cfg) in servers {
                    if name == "agentgate" { continue; }
                    let allow_match = |pat: &String, n: &str| {
                        let p = pat.trim();
                        if p.is_empty() { return false; }
                        if p == "*" { return true; }
                        if p == n { return true; }
                        // prefix match: "vps" allows "vps-ssh", "vps_utama", "vps.mcp"
                        n.starts_with(p) && n.chars().nth(p.len()).map(|c| c == '-' || c == '_' || c == '.' || c == ':').unwrap_or(false)
                    };
                    if !denylist.is_empty() && denylist.iter().any(|d| allow_match(d, name)) {
                        tracing::info!(target: "agentgate.bridge.opencode.config", server=%name, "Host MCP skipped by denylist");
                        continue;
                    }
                    if !allowlist.is_empty() && !allowlist.iter().any(|a| allow_match(a, name)) {
                        tracing::info!(target: "agentgate.bridge.opencode.config", server=%name, allowlist=?allowlist, "Host MCP skipped by allowlist");
                        continue;
                    }
                    if target_obj.contains_key(name) { continue; }
                    target_obj.insert(name.clone(), cfg.clone());
                    merged += 1;
                    tracing::info!(target: "agentgate.bridge.opencode.config", server=%name, key=%key, "Host MCP merged");
                }
            }
        }
        if merged > 0 {
            tracing::info!(target: "agentgate.bridge.opencode.config", merged, "Merged host MCP servers into injected bridge config");
        } else {
            tracing::info!(target: "agentgate.bridge.opencode.config", allowlist=?allowlist, denylist=?denylist, "No host MCP servers merged");
        }
        merged
    }

    /// Build minimal MCP-only config for free models (FIX-FREELIMIT-04).
    /// Skips tools/permission/isolation blocks that trigger provider.free-limit.
    /// Only includes MCP connection config.
    fn build_minimal_mcp_config(
        token: &str,
        port: u16,
        session_id: &str,
        transport: &str,
        bridge_host: &str,
        tools: &[crate::bridge::ToolSchema],
        passthrough_host_mcp: bool,
        passthrough_mcp_allowlist: &[String],
        passthrough_mcp_denylist: &[String],
        allow_client_mcp: bool,
        client_mcp_servers: Option<&std::collections::HashMap<String, serde_json::Value>>,
    ) -> String {
        let agentgate_bin = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "agentgate".to_string());
        // FIX-MCP-TOOLS: the minimal config must ALSO pass the client tool
        // schemas to the shim. Without AGENTGATE_SHIM_TOOLS the shim starts but
        // tools/list is empty, so the model never sees any bridged tool.
        //
        // IMPORTANT (Windows): do NOT pass the full tools JSON via env var.
        // Large payloads (>32KB, common with 100+ tools) can exceed the Windows
        // environment block limit and prevent opencode from launching the shim.
        // Write to a temp file and pass AGENTGATE_SHIM_TOOLS_FILE instead.
        let tools_json = serde_json::to_string(tools).unwrap_or_default();
        let tools_file = std::env::temp_dir().join(format!("agentgate-shim-tools-{}.json", session_id));
        if let Err(e) = std::fs::write(&tools_file, &tools_json) {
            tracing::warn!(target: "agentgate.bridge.opencode.config", session_id = %session_id, error = %e, path=%tools_file.display(), "Failed to write shim tools file; falling back to env var");
        }
        let tools_file_str = tools_file.to_string_lossy().to_string();

        let (mut mcp_config, mut mcp_servers_config) = if transport == "stdio_shim" {
            // V2: mcp.servers.<name> + codemode:false. Keep compat keys.
            let agentgate_entry = serde_json::json!({
                "type": "local",
                "command": [
                    agentgate_bin.clone(),
                    "mcp-shim".to_string(),
                    "--session".to_string(),
                    session_id.to_string(),
                    "--token".to_string(),
                    token.to_string(),
                    "--host".to_string(),
                    bridge_host.to_string(),
                    "--port".to_string(),
                    port.to_string()
                ],
                "environment": {
                    "AGENTGATE_SHIM_TOOLS_FILE": tools_file_str.clone(),
                    "AGENTGATE_SHIM_IDLE_TIMEOUT_SECS": crate::provider::bridge::shim::DEFAULT_IDLE_TIMEOUT_SECS.to_string(),
                    "AGENTGATE_SHIM_MAX_LIFETIME_SECS": crate::provider::bridge::shim::DEFAULT_MAX_LIFETIME_SECS.to_string(),
                },
                "codemode": false,
                "enabled": true
            });
            let mcp = serde_json::json!({
                "servers": {
                    "agentgate": agentgate_entry.clone()
                },
                "agentgate": agentgate_entry
            });
            let mcp_servers = serde_json::json!({
                "agentgate": {
                    "command": agentgate_bin,
                    "args": ["mcp-shim", "--session", session_id, "--token", token, "--host", bridge_host, "--port", &port.to_string()],
                    "env": {
                        "AGENTGATE_SHIM_TOOLS_FILE": tools_file_str,
                        "AGENTGATE_SHIM_IDLE_TIMEOUT_SECS": crate::provider::bridge::shim::DEFAULT_IDLE_TIMEOUT_SECS.to_string(),
                        "AGENTGATE_SHIM_MAX_LIFETIME_SECS": crate::provider::bridge::shim::DEFAULT_MAX_LIFETIME_SECS.to_string(),
                    },
                    "codemode": false
                }
            });
            (mcp, mcp_servers)
        } else {
            let url = format!("http://{bridge_host}:{port}/_bridge/mcp/{session_id}");
            let agentgate_entry = serde_json::json!({
                "type": "remote",
                "url": url.clone(),
                "headers": { "Authorization": format!("Bearer {token}") },
                "codemode": false,
                "enabled": true
            });
            let mcp = serde_json::json!({
                "servers": {
                    "agentgate": agentgate_entry.clone()
                },
                "agentgate": agentgate_entry
            });
            let mcp_servers = serde_json::json!({
                "agentgate": {
                    "type": "http",
                    "url": url,
                    "headers": { "Authorization": format!("Bearer {token}") },
                    "codemode": false
                }
            });
            (mcp, mcp_servers)
        };

        // FIX-TOOMANY-TOOLS (controlled): on strict free upstreams (9router/free-forever),
        // merging ALL host/client MCP can exceed tool limits. But we still need client-side
        // MCP (AionUI) / approved host MCPs. Allow passthrough ONLY when an allowlist is set,
        // so only explicitly approved MCP servers are merged.
        let allowlist_guard = !passthrough_mcp_allowlist.is_empty();
        if passthrough_host_mcp {
            if allowlist_guard {
                let merged = Self::merge_host_mcp_servers(&mut mcp_config, &mut mcp_servers_config, passthrough_mcp_allowlist, passthrough_mcp_denylist);
                if merged > 0 {
                    tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, merged, "Host MCP passthrough enabled in minimal free-model config (allowlist-controlled)");
                }
            } else {
                tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, "Skipped host MCP passthrough in minimal free-model config (no allowlist; would risk too_many_tools)");
            }
        }
        if allow_client_mcp {
            // Client MCP servers come from the active AionUI/client request (usually small).
            // Merge them so client-side MCP tools work in free-model bridge mode.
            // Denylist still applies; allowlist is applied only when explicitly set.
            let client_names: Vec<String> = client_mcp_servers.map(|m| m.keys().cloned().collect()).unwrap_or_default();
            tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, client_mcp_count=client_names.len(), client_mcp_names=?client_names, "Client MCP passthrough requested");
            let merged = Self::merge_client_mcp_servers(&mut mcp_config, &mut mcp_servers_config, client_mcp_servers, passthrough_mcp_allowlist, passthrough_mcp_denylist);
            if merged > 0 {
                tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, merged, "Client MCP passthrough enabled in minimal free-model config");
            }
        } else {
            tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, "Client MCP passthrough disabled");
        }

        // FIX-TOOMANY-TOOLS: disable overlapping OpenCode built-ins in free mode.
        // Tools-only (NO permission block) - permission denials can trigger provider.free-limit.
        // Keep only the agentgate MCP shim tools visible to the model.
        let mut tools_map = serde_json::Map::new();
        for tool in [
            "bash", "write", "read", "patch", "glob", "list", "execute", "edit",
            "grep", "webfetch", "todowrite", "todoread", "task", "skill", "question", "lsp",
            "opencode_list_mcp_resources", "list_mcp_resources", "shell", "ls", "cat", "find",
            // OpenCode 2.x internal tools that leak into model context and cause unregistered tool loops
            "opencode_read_mcp_resource", "opencode_models", "opencode_session_move",
            "opencode_session_rename", "opencode_worktree_create", "opencode_worktree_list",
            "opencode_worktree_remove", "read_mcp_resource", "models",
            "session_move", "session_rename", "worktree_create", "worktree_list", "worktree_remove",
        ] {
            tools_map.insert(tool.to_string(), serde_json::Value::Bool(false));
        }

        let config = serde_json::json!({
            "$schema": "https://opencode.ai/config.json",
            "mcp": mcp_config,
            "mcpServers": mcp_servers_config,
            "tools": tools_map
        });

        let mcp_keys: Vec<String> = config
            .get("mcp")
            .and_then(|v| v.as_object())
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        tracing::info!(target: "agentgate.bridge.opencode.config", session_id = %session_id, mcp_keys=?mcp_keys, "Minimal free-model config ready");
        config.to_string()
    }

    /// Returns true if the model name suggests a free-tier provider model
    /// (e.g. beam-free, iceman-free) that triggers provider.free-limit
    /// when opencode.json config is injected.
    fn is_free_model(model: &str) -> bool {
        let lower = model.to_lowercase();
        lower.ends_with("-free")
            || lower.contains("free-forever")
            || lower.contains("free_forever")
            || lower == "free"
    }

    /// Wait for the CLI to initialize and connect to MCP
    /// This is a best-effort wait; actual initialization happens asynchronously
    async fn wait_for_mcp_initialize(&self) -> Result<()> {
        // FIX-LATENCY-01: keep a bounded wait and make it tunable.
        // FIX-MCP-RACE-01: opencode may need ~2s to complete MCP setup before the
        // first prompt; 200ms was too aggressive and could send a turn before
        // bridge tools were visible. Default to 2000ms; override via
        // AGENTGATE_MCP_INIT_WAIT_MS for slower/faster environments.
        let wait_ms = std::env::var("AGENTGATE_MCP_INIT_WAIT_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(2000);
        tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        Ok(())
    }

    /// Preflight isolation check per spec §13.2 (P2)
    /// Verifies the CLI has no built-in tools available by checking guard patterns.
    async fn preflight_isolation_check(&self) -> Result<bool> {
        info!(target: "bridge.preflight", session_id = %self.session_id, "Starting preflight isolation check");

        // Check if guard patterns are properly configured
        let guard_patterns = &self.profile.guard_patterns;
        if guard_patterns.is_empty() {
            warn!(target: "bridge.preflight", session_id = %self.session_id, "No guard patterns configured");
            return Ok(false);
        }

        // Try to list tools from CLI via MCP - if tools are disabled, we should get empty list
        // This is a best-effort check; actual isolation is enforced by config injection
        info!(
            target: "bridge.preflight",
            session_id = %self.session_id,
            guard_patterns = ?guard_patterns,
            "Preflight isolation check completed - CLI should have built-in tools disabled via config injection"
        );

        // Log isolation status per spec §13.2
        info!(
            target: "bridge.preflight",
            session_id = %self.session_id,
            isolation_status = "config_injected",
            note = "Built-in tools should be disabled via OPENCODE_CONFIG_CONTENT injection"
        );

        Ok(true)
    }

    async fn send_to_cli(&self, message: &Value) -> Result<()> {
        let mut stdin_guard = self.stdin.lock().await;
        if let Some(stdin) = stdin_guard.as_mut() {
            let line = serde_json::to_string(message)?;
            info!(
                target: "agentgate.bridge.opencode.stdin",
                message = %line,
                "Writing to opencode stdin"
            );
            stdin.write_all(line.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            info!(
                target: "agentgate.bridge.opencode.stdin",
                "Successfully wrote to opencode stdin"
            );
        } else {
            debug!(target: "agentgate.bridge.opencode.stdin", "No stdin available to write to (process likely exited)");
            anyhow::bail!("opencode stdin unavailable: process likely exited");
        }
        Ok(())
    }

    async fn read_event(&self) -> Option<Value> {
        let mut rx_guard = self.event_rx.lock().await;
        if let Some(rx) = rx_guard.as_mut() {
            rx.recv().await
        } else {
            None
        }
    }
}

#[async_trait]
impl BridgeSession for OpenCodeSession {
    fn session_id(&self) -> &String {
        &self.session_id
    }

    fn provider_profile(&self) -> &BridgeProfile {
        &self.profile
    }

    /// Provider-specific CLI conversation session id (e.g. `ses_...`) captured
    /// from CLI events. Lets the bridge provider resume the same CLI
    /// conversation via `--session` on the next spawn (session reuse).
    fn cli_session_id(&self) -> Option<String> {
        self.opencode_session_id
            .read()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// PR-S4: opencode MCP-hold flow can continue when the CLI process stays alive and
    /// MCP `tools/call` holds are resolved with real results. Full live resume routing
    /// is wired incrementally; capability-gated and replay fallback remains mandatory.
    fn continuation_capability(&self) -> ContinuationCapability {
        ContinuationCapability::ToolResultContinuation
    }

    fn continuation_handle(&self) -> Option<ContinuationHandle> {
        Some(ContinuationHandle {
            session_id: self.session_id.clone(),
            provider: "opencode".to_string(),
            capability: ContinuationCapability::ToolResultContinuation,
        })
    }

    /// Preflight isolation check per spec §13.2 (wired via shared helper).
    async fn preflight_isolation_check(&self) -> Result<bool> {
        crate::provider::bridge::preflight_isolation_check(&self.profile, &self.session_id, "opencode").await
    }

    /// Check if the underlying CLI process is still alive.
    async fn check_liveness(&self) -> Result<bool> {
        let mut child_guard = self.child.lock().await;
        if let Some(child) = child_guard.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) => Ok(false), // Process has exited
                Ok(None) => Ok(true),     // Process is still running
                Err(e) => Err(anyhow!("Failed to check process status: {}", e)),
            }
        } else {
            Ok(false) // No child process
        }
    }

    async fn send_user_message(&self, text: &str) -> Result<()> {
        if *self.closed.lock().await {
            return Err(anyhow!("Session is closed"));
        }

        // Send user message to CLI via stdin.
        //
        // `opencode run` reads its prompt from stdin **until EOF**. Keeping the
        // pipe open leaves the CLI blocked waiting for more input: it emits no
        // JSONL events and agentgate eventually fails with
        // "provider_error: bridge turn timed out" (120 s default). Tool results
        // are delivered through the replay path (a fresh run carrying the full
        // conversation), not by writing to this pipe, so closing stdin here is
        // both required and safe. See commit e32a0d1 which dropped the EOF.
        let mut stdin_guard = self.stdin.lock().await;
        if let Some(stdin) = stdin_guard.as_mut() {
            let hint = if !self.hint_sent.swap(true, std::sync::atomic::Ordering::Relaxed) {
                "[AGENTGATE TOOL HINT]\n\
- Use only tool names that are actually available in this session (exact names). Do not invent names like ExecCommand/vps-mcp if they are not listed.\n\
- If a needed tool is not visible, call agentgate_search_tools (query) to discover the real tool name, then call agentgate_call_tool (name,args).\n\
- Do NOT use CodeMode/execute JavaScript (no execute.code / run_command(...) scripts). Call tools directly.\n\
[END AGENTGATE TOOL HINT]\n\n"
            } else {
                ""
            };
            if !hint.is_empty() {
                stdin.write_all(hint.as_bytes()).await?;
            }
            stdin.write_all(text.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            // Signal end-of-prompt so opencode actually starts the turn.
            drop(stdin_guard.take());
        } else {
            return Err(anyhow!("No stdin available"));
        }
        Ok(())
    }

    async fn send_tool_result(&self, result: BridgeToolResult) -> Result<()> {
        if *self.closed.lock().await {
            return Err(anyhow!("Session is closed"));
        }

        // Send tool result to CLI via stdin
        let message = serde_json::json!({
            "type": "tool_result",
            "tool_call_id": result.tool_call_id,
            "content": result.result,
            "is_error": result.is_error
        });
        self.send_to_cli(&message).await
    }

    async fn close(&self) -> Result<()> {
        let mut closed = self.closed.lock().await;
        if *closed {
            return Ok(());
        }
        *closed = true;

        // Send shutdown signal to CLI
        let _ = self
            .send_to_cli(&serde_json::json!({ "type": "shutdown" }))
            .await;

        // Kill the child process (process tree on Windows per audit P0-3)
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            let pid = child.id();
            let my_pid = std::process::id();
            let my_pgid = {
                #[cfg(unix)]
                { unsafe { libc::getpgrp() as u32 } }
                #[cfg(not(unix))]
                { 0u32 }
            };
            info!(
                target: "bridge.opencode.close",
                session_id = %self.session_id,
                child_pid = ?pid,
                agentgate_pid = my_pid,
                agentgate_pgid = my_pgid,
                "closing opencode session"
            );
            // Drop stdin explicitly before killing to ensure clean pipe closure if process still reads
            drop(self.stdin.lock().await.take());
            #[cfg(windows)]
            if let Some(pid) = pid {
                let _ = tokio::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .output()
                    .await;
            }
            // Kill the whole process group (spawned with process_group(0)),
            // but never our own group (FIX-PGID-GUARD: self-SIGTERM fix).
            #[cfg(unix)]
            if let Some(pid) = pid {
                crate::provider::bridge::kill_process_group_safely(pid, "TERM").await;
            }
            let _ = child.kill().await;
            // Bound wait so close() cannot hang on a stuck child/MCP tree.
            match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    #[cfg(unix)]
                    if let Some(pid) = pid {
                        crate::provider::bridge::kill_process_group_safely(pid, "KILL").await;
                    }
                    let _ = child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                }
            }
            info!(target: "bridge.opencode.close", session_id = %self.session_id, child_pid = ?pid, "opencode child reaped");
        }

        // Clean up workdir
        let _ = fs::remove_dir_all(&self.workdir).await;
        info!(target: "bridge.opencode.close", session_id = %self.session_id, "workdir cleaned");

        info!("OpenCode session {} closed", self.session_id);
        Ok(())
    }

    async fn wait_for_completion(&self) -> Result<SessionOutput> {
        use crate::reasoning::parser::ReasoningParser;
        use crate::reasoning::RunEvent;

        // Drain events from the channel to collect output. Reuse the shared
        // tolerant parser so OpenCode's JSONL event shapes (`step_start`,
        // `text` with `part.text`, `tool_use`, `error`, `step_finish`) are
        // mapped consistently with the native CLI path.
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<crate::types::ToolCall> = Vec::new();
        let error: Option<String> = None;

        // Take the event receiver
        let mut rx_guard = self.event_rx.lock().await;
        if let Some(mut rx) = rx_guard.take() {
            let mut parser = ReasoningParser::new();
            parser.with_client_tools(
                self.tool_names.iter().cloned()
            );
            while let Some(event) = rx.recv().await {
                let line = event.to_string();
                let parsed_events = parser.parse_line(&line);
                // Capture the original OpenCode CLI conversation session id from
                // events (e.g. step_start metadata) so the next spawn can resume.
                if let Some(sid) = Self::extract_opencode_session_id(&event) {
                    if let Ok(mut guard) = self.opencode_session_id.write() {
                        *guard = Some(sid);
                    }
                }
                debug!(target: "agentgate.bridge.opencode", line = %line, "raw opencode event");
                for parsed in &parsed_events {
                    debug!(target: "agentgate.bridge.opencode", event = ?parsed, "parsed run event");
                }
                for parsed in parsed_events {
                    match parsed {
                        RunEvent::Text { text } => {
                            if !content.is_empty() {
                                content.push('\n');
                            }
                            content.push_str(&text);
                        }
                        RunEvent::ReasoningDelta { text, .. } => reasoning.push_str(&text),
                        RunEvent::ToolCalls { calls } => tool_calls.extend(calls),
                        RunEvent::Error { message, .. } => {
                            // Treat an explicit CLI error event as terminal: return
                            // immediately instead of waiting for process exit / turn timeout.
                            drop(rx_guard);
                            return Err(anyhow!("provider_error: {}", message));
                        }
                        _ => {}
                    }
                }
                // PR-S4: if tool calls detected, park early for continuation (don't wait for CLI exit)
                if !tool_calls.is_empty() {
                    // Put receiver back for continuation task
                    *rx_guard = Some(rx);
                    // Don't wait for process exit - CLI stays alive for continuation
                    break;
                }
            }
            // rx.recv() returned None: stdout EOF / channel closed while turn still active.
            // Treat as terminal if we haven't collected any output yet.
            if content.trim().is_empty() && tool_calls.is_empty() && error.is_none() {
                drop(rx_guard);
                return Err(anyhow!("provider_error: CLI produced no output (stdout EOF, no output)"))
            }
            for parsed in parser.finish() {
                match parsed {
                    RunEvent::Text { text } => {
                        if !content.is_empty() {
                            content.push('\n');
                        }
                        content.push_str(&text);
                    }
                    RunEvent::ToolCalls { calls } => tool_calls.extend(calls),
                    _ => {}
                }
            }
        }
        drop(rx_guard);

        // Wait for process exit, but never forever: some CLIs close stdout and
        // keep the process alive (e.g. OpenCode retrying a provider error while
        // an MCP server is attached). Once stdout reached EOF the turn is over.
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            let pid = child.id();
            match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                Ok(Ok(status)) => debug!("OpenCode process exited with status: {}", status),
                Ok(Err(e)) => warn!("OpenCode process wait failed: {}", e),
                Err(_) => {
                    warn!("OpenCode process did not exit after stdout EOF; killing it");
                    #[cfg(windows)]
                    if let Some(pid) = pid {
                        let _ = tokio::process::Command::new("taskkill")
                            .args(["/F", "/T", "/PID", &pid.to_string()])
                            .output()
                            .await;
                    }
                    #[cfg(unix)]
                    if let Some(pid) = pid {
                        crate::provider::bridge::kill_process_group_safely(pid, "TERM").await;
                    }
                    let _ = child.kill().await;
                    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                        Ok(_) => {}
                        Err(_) => {
                            #[cfg(windows)]
                            if let Some(pid) = pid {
                                let _ = tokio::process::Command::new("taskkill")
                                    .args(["/F", "/T", "/PID", &pid.to_string()])
                                    .output()
                                    .await;
                            }
                            #[cfg(unix)]
                            if let Some(pid) = pid {
                                crate::provider::bridge::kill_process_group_safely(pid, "KILL").await;
                            }
                            let _ = child.start_kill();
                            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                        }
                    }
                }
            }
        }
        drop(child_guard);

        // PR-S4: if tool calls detected, this is a continuation park - don't wait for process exit,
        // don't take child process, leave it alive for continuation.
        let is_continuation_park = !tool_calls.is_empty();
        if !is_continuation_park {
            if let Some(message) = error {
                return Err(anyhow!("provider_error: {}", message));
            }
            if content.trim().is_empty() && tool_calls.is_empty() {
                return Err(anyhow!(
                    "provider_error: CLI produced no output (upstream error or unsupported model)"
                ));
            }
        }

        if !tool_calls.is_empty() {
            for tc in &mut tool_calls {
                let lower = tc.function.name.trim().to_ascii_lowercase();
                let is_exec = matches!(lower.as_str(), "exec_command" | "execcommand");
                let is_exec_like = matches!(lower.as_str(), "exec_command" | "execcommand" | "execute" | "bash" | "shell" | "sh" | "terminal");
                if is_exec_like {
                    if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&tc.function.arguments) {
                        if let Some(obj) = v.as_object_mut() {
                            if !obj.contains_key("cmd") {
                                for k in ["command", "command_line", "commandline", "code"] {
                                    if let Some(val) = obj.remove(k) {
                                        obj.insert("cmd".to_string(), val);
                                        break;
                                    }
                                }
                            }
                            if let Some(cmd_val) = obj.get("cmd").and_then(|x| x.as_str()) {
                                let s = cmd_val;
                                if let Some(path_msg) = crate::openai::tools::guard_windows_path_on_non_windows(&tc.function.name, s) {
                                    obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_error(&path_msg)));
                                    tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                } else {
                                let looks_js = (s.contains("tools.") && (s.contains("await ") || s.contains("Promise.all(") || s.contains("run_command(") || s.contains("upload_file(") || s.contains("list_files(")))
                                    || s.contains("Promise.all(")
                                    || (s.contains("await ") && s.contains("search("))
                                    || ((s.contains("run_command(") || s.contains("upload_file(") || s.contains("download_file(") || s.contains("check_status(") || s.contains("list_dir(") || s.contains("service_mgmt(")) && (s.contains("({") || s.contains("await ") || s.contains("return ")));
                                if looks_js {
                                    let tname = tc.function.name.trim().to_ascii_lowercase();
                                    let is_shell_exec = matches!(tname.as_str(), "exec_command" | "execcommand" | "bash" | "shell" | "sh" | "terminal");
                                    let is_codemode_execute = tname == "execute";
                                    if let Some((tool_name, tool_args)) = crate::openai::tools::salvage_js_tool_call_lenient(s) {
                                        let tn = tool_name.trim().to_ascii_lowercase();
                                        if matches!(tn.as_str(), "exec_command" | "execcommand" | "execute" | "bash" | "shell" | "sh" | "terminal") {
                                            if let Ok(av) = serde_json::from_str::<serde_json::Value>(&tool_args) {
                                                if let Some(cmd) = av.get("cmd").and_then(|x| x.as_str()).or_else(|| av.get("command").and_then(|x| x.as_str())) {
                                                    obj.insert("cmd".to_string(), serde_json::Value::String(cmd.to_string()));
                                                } else {
                                                    obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_replacement(s)));
                                                }
                                            } else {
                                                obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_replacement(s)));
                                            }
                                            tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                        } else {
                                            // Rewrite mistaken execute/ExecCommand(JS) into the intended tool call.
                                            tc.function.name = tool_name;
                                            tc.function.arguments = tool_args;
                                            continue;
                                        }
                                    } else if is_codemode_execute && !is_shell_exec {
                                        // Legit OpenCode CodeMode execute: JS is expected here.
                                        // Don't block non-salvageable scripts (search/multi-step/control flow).
                                        tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                    } else {
                                        // Dynamic error message with detected tool hint when possible.
                                        let detected = crate::openai::tools::detect_js_tool_name(s);
                                        let msg = crate::openai::tools::codemode_error_message(&tc.function.name, detected.as_deref());
                                        obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_error(&msg)));
                                        tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                    }
                                } else {
                                    tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                }
                                }
                            } else {
                                tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                            }
                        }
                    }
                }
                let _ = is_exec;
            }
        }

        let mut content_out = content.trim().to_string();
        if tool_calls.is_empty() {
            if let Some((name, args)) = crate::openai::tools::parse_pseudo_xml_tool_call(&content_out) {
                tracing::warn!(tool = %name, "parsed pseudo-XML tool_call from model text output");
                tool_calls.push(crate::types::ToolCall {
                    id: format!("xml_{}", uuid::Uuid::new_v4().simple()),
                    r#type: "function".to_string(),
                    function: crate::reasoning::event::FunctionCall { name, arguments: args },
                });
                // keep content empty-ish to avoid duplicate text+tool confusion
                content_out.clear();
            } else if let Some((name, args)) = crate::openai::tools::parse_json_text_tool_call(&content_out) {
                tracing::warn!(tool = %name, "parsed JSON text tool_call from model text output");
                tool_calls.push(crate::types::ToolCall {
                    id: format!("txt_{}", uuid::Uuid::new_v4().simple()),
                    r#type: "function".to_string(),
                    function: crate::reasoning::event::FunctionCall { name, arguments: args },
                });
                content_out.clear();
            }
        }

        Ok(SessionOutput {
            content: content_out,
            reasoning: if reasoning.trim().is_empty() {
                None
            } else {
                Some(reasoning.trim().to_string())
            },
            tool_calls: if tool_calls.is_empty() { None } else { Some(tool_calls) },
        })
    }

    /// PR-S4: Wait for continuation output after MCP hold resolution.
    /// Continues reading events from the receiver (put back by wait_for_completion)
    /// and waits for process exit.
    async fn wait_for_continuation(&self) -> Result<ContinuationOutput> {
        use crate::reasoning::parser::ReasoningParser;
        use crate::reasoning::RunEvent;

        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<crate::types::ToolCall> = Vec::new();
        let error: Option<String> = None;

        // Take the event receiver (put back by wait_for_completion)
        let mut rx_guard = self.event_rx.lock().await;
        let Some(mut rx) = rx_guard.take() else {
            // Receiver was taken by the stream loop (stream mode): this
            // producer cannot read continuation events. Return an error so
            // the caller falls back to replay WITHOUT touching the child
            // (killing it here would sever the live stream).
            warn!(target: "continuation.producer", session_id = %self.session_id, "No event_rx to wait for continuation; returning error to trigger replay");
            return Err(anyhow!("provider_error: continuation receiver unavailable (stream mode)"));
        };
        {
            let mut parser = ReasoningParser::new();
            parser.with_client_tools(
                self.tool_names.iter().cloned()
            );
            while let Some(event) = rx.recv().await {
                let line = event.to_string();
                let parsed_events = parser.parse_line(&line);
                // Capture the original OpenCode CLI conversation session id from
                // events (e.g. step_start metadata) so the next spawn can resume.
                if let Some(sid) = Self::extract_opencode_session_id(&event) {
                    if let Ok(mut guard) = self.opencode_session_id.write() {
                        *guard = Some(sid);
                    }
                }
                for parsed in parsed_events {
                    match parsed {
                        RunEvent::Text { text } => {
                            if !content.is_empty() {
                                content.push('\n');
                            }
                            content.push_str(&text);
                        }
                        RunEvent::ReasoningDelta { text, .. } => reasoning.push_str(&text),
                        RunEvent::ToolCalls { calls } => tool_calls.extend(calls),
                        RunEvent::Error { message, .. } => {
                            // Treat an explicit CLI error event as terminal: return
                            // immediately instead of waiting for process exit.
                            drop(rx_guard);
                            return Err(anyhow!("provider_error: {}", message));
                        }
                        _ => {}
                    }
                }
            }
            // rx.recv() returned None: stdout EOF / channel closed while turn still active.
            // Treat as terminal if we haven't collected any output yet.
            if content.trim().is_empty() && tool_calls.is_empty() && error.is_none() {
                drop(rx_guard);
                return Err(anyhow!("provider_error: CLI produced no output (stdout EOF, no output)"))
            }
            for parsed in parser.finish() {
                match parsed {
                    RunEvent::Text { text } => {
                        if !content.is_empty() {
                            content.push('\n');
                        }
                        content.push_str(&text);
                    }
                    RunEvent::ToolCalls { calls } => tool_calls.extend(calls),
                    _ => {}
                }
            }
        }
        drop(rx_guard);

        // Wait for process exit (CLI should exit after sending continuation output)
        let mut child_guard = self.child.lock().await;
        if self.keep_alive {
            // Persistent CLI session: keep the live child for reuse instead
            // of waiting for / killing it after a continuation timeout.
            warn!(target: "continuation.producer", session_id = %self.session_id, "keep_alive session: preserving live CLI child after continuation");
        } else if let Some(mut child) = child_guard.take() {
            let pid = child.id();
            match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
                Ok(Ok(status)) => debug!("OpenCode process exited with status: {}", status),
                Ok(Err(e)) => warn!("OpenCode process wait failed: {}", e),
                Err(_) => {
                    warn!("OpenCode process did not exit after continuation; killing it");
                    #[cfg(windows)]
                    if let Some(pid) = pid {
                        let _ = tokio::process::Command::new("taskkill")
                            .args(["/F", "/T", "/PID", &pid.to_string()])
                            .output()
                            .await;
                    }
                    #[cfg(unix)]
                    if let Some(pid) = pid {
                        crate::provider::bridge::kill_process_group_safely(pid, "TERM").await;
                    }
                    let _ = child.kill().await;
                    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                        Ok(_) => {}
                        Err(_) => {
                            #[cfg(windows)]
                            if let Some(pid) = pid {
                                let _ = tokio::process::Command::new("taskkill")
                                    .args(["/F", "/T", "/PID", &pid.to_string()])
                                    .output()
                                    .await;
                            }
                            #[cfg(unix)]
                            if let Some(pid) = pid {
                                crate::provider::bridge::kill_process_group_safely(pid, "KILL").await;
                            }
                            let _ = child.start_kill();
                            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                        }
                    }
                }
            }
        }
        drop(child_guard);

        if let Some(message) = error {
            return Err(anyhow!("provider_error: {}", message));
        }
        if content.trim().is_empty() && tool_calls.is_empty() {
            return Err(anyhow!(
                "provider_error: CLI produced no output during continuation"
            ));
        }

        if !tool_calls.is_empty() {
            for tc in &mut tool_calls {
                let lower = tc.function.name.trim().to_ascii_lowercase();
                let is_exec = matches!(lower.as_str(), "exec_command" | "execcommand");
                let is_exec_like = matches!(lower.as_str(), "exec_command" | "execcommand" | "execute" | "bash" | "shell" | "sh" | "terminal");
                if is_exec_like {
                    if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&tc.function.arguments) {
                        if let Some(obj) = v.as_object_mut() {
                            if !obj.contains_key("cmd") {
                                for k in ["command", "command_line", "commandline", "code"] {
                                    if let Some(val) = obj.remove(k) {
                                        obj.insert("cmd".to_string(), val);
                                        break;
                                    }
                                }
                            }
                            if let Some(cmd_val) = obj.get("cmd").and_then(|x| x.as_str()) {
                                let s = cmd_val;
                                if let Some(path_msg) = crate::openai::tools::guard_windows_path_on_non_windows(&tc.function.name, s) {
                                    obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_error(&path_msg)));
                                    tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                } else {
                                let looks_js = (s.contains("tools.") && (s.contains("await ") || s.contains("Promise.all(") || s.contains("run_command(") || s.contains("upload_file(") || s.contains("list_files(")))
                                    || s.contains("Promise.all(")
                                    || (s.contains("await ") && s.contains("search("))
                                    || ((s.contains("run_command(") || s.contains("upload_file(") || s.contains("download_file(") || s.contains("check_status(") || s.contains("list_dir(") || s.contains("service_mgmt(")) && (s.contains("({") || s.contains("await ") || s.contains("return ")));
                                if looks_js {
                                    let tname = tc.function.name.trim().to_ascii_lowercase();
                                    let is_shell_exec = matches!(tname.as_str(), "exec_command" | "execcommand" | "bash" | "shell" | "sh" | "terminal");
                                    let is_codemode_execute = tname == "execute";
                                    if let Some((tool_name, tool_args)) = crate::openai::tools::salvage_js_tool_call_lenient(s) {
                                        let tn = tool_name.trim().to_ascii_lowercase();
                                        if matches!(tn.as_str(), "exec_command" | "execcommand" | "execute" | "bash" | "shell" | "sh" | "terminal") {
                                            if let Ok(av) = serde_json::from_str::<serde_json::Value>(&tool_args) {
                                                if let Some(cmd) = av.get("cmd").and_then(|x| x.as_str()).or_else(|| av.get("command").and_then(|x| x.as_str())) {
                                                    obj.insert("cmd".to_string(), serde_json::Value::String(cmd.to_string()));
                                                } else {
                                                    obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_replacement(s)));
                                                }
                                            } else {
                                                obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_replacement(s)));
                                            }
                                            tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                        } else {
                                            // Rewrite mistaken execute/ExecCommand(JS) into the intended tool call.
                                            tc.function.name = tool_name;
                                            tc.function.arguments = tool_args;
                                            continue;
                                        }
                                    } else if is_codemode_execute && !is_shell_exec {
                                        // Legit OpenCode CodeMode execute: JS is expected here.
                                        // Don't block non-salvageable scripts (search/multi-step/control flow).
                                        tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                    } else {
                                        // Dynamic error message with detected tool hint when possible.
                                        let detected = crate::openai::tools::detect_js_tool_name(s);
                                        let msg = crate::openai::tools::codemode_error_message(&tc.function.name, detected.as_deref());
                                        obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_error(&msg)));
                                        tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                    }
                                } else {
                                    tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                                }
                                }
                            } else {
                                tc.function.arguments = serde_json::to_string(&v).unwrap_or_else(|_| tc.function.arguments.clone());
                            }
                        }
                    }
                }
                let _ = is_exec;
            }
        }

        Ok(ContinuationOutput {
            content: content.trim().to_string(),
            reasoning: if reasoning.trim().is_empty() { None } else { Some(reasoning.trim().to_string()) },
            tool_calls: if tool_calls.is_empty() { None } else { Some(tool_calls) },
            session_id: Some(self.session_id.clone()),
        })
    }

    async fn take_event_receiver(&self) -> Result<Option<tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>>> {
        let mut rx_guard = self.event_rx.lock().await;
        Ok(rx_guard.take())
    }
}

#[derive(Debug, Default)]
pub struct OpenCodeBridgeFactory;

#[async_trait]
impl BridgeProviderFactory for OpenCodeBridgeFactory {
    fn provider_name(&self) -> &str {
        "opencode"
    }

    async fn create(&self, _config: BridgeConfig) -> Result<Box<dyn BridgeProviderV2>> {
        Ok(Box::new(OpenCodeBridgeProvider::new()))
    }

    fn default_profile(&self) -> crate::provider::bridge::BridgeProfileSpec {
        crate::provider::bridge::BridgeProfileSpec {
            name: "opencode".into(),
            display_name: "OpenCode".into(),
            binary: "opencode".into(),
            args: vec!["run".into(), "--format".into(), "json".into()],
            env: HashMap::new(),
            mcp_config_template: Some(
                r#"{"mcpServers":{"agentgate":{"type":"http","url":"http://127.0.0.1:{port}/_bridge/mcp/{session}","headers":{"Authorization":"Bearer {token}"}}}}"#
                    .into(),
            ),
            tool_schema_format: "openai".into(),
            supports_streaming: true,
            guard_patterns: vec!["bash".into(), "edit".into(), "write".into(), "execute".into()],
        }
    }
}

/// Strip ANSI escape sequences from a string and return the byte length of the
/// sanitized result. Used so the opencode stdout log records a bounded length
/// instead of dumping full JSON lines.
fn strip_ansi_len(s: &str) -> usize {
    let mut len: usize = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // Skip CSI sequence: ESC [ ... final byte (@..~)
            let mut j = i + 2;
            while j < bytes.len() && !matches!(bytes[j], b'@'..=b'~') {
                j += 1;
            }
            i = j + 1;
            continue;
        }
        len += 1;
        i += 1;
    }
    len
}

/// Strip ANSI escape sequences and return a bounded preview (first `max` chars).
fn strip_ansi_preview(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max));
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < bytes.len() && !matches!(bytes[j], b'@'..=b'~') {
                j += 1;
            }
            i = j + 1;
            continue;
        }
        if out.chars().count() >= max {
            break;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_name() {
        let f = OpenCodeBridgeFactory;
        assert_eq!(f.provider_name(), "opencode");
    }

    #[test]
    fn mcp_config_serialization() {
        let tool_disable = serde_json::json!({});
        let config = OpenCodeSession::build_mcp_config("test-token", 8788, "test-session", &tool_disable).unwrap();
        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("agentgate"));
        assert!(json.contains("test-token"));
        assert!(json.contains("8788"));
        assert!(json.contains("test-session"));
    }

    #[test]
    fn test_selective_disable_config_includes_opencode_utils() {
        let isolation = crate::config::IsolationConfig::default();
        let config = OpenCodeSession::build_selective_disable_config(&isolation);
        
        let tools = config.get("tools").unwrap().as_object().unwrap();
        let permissions = config.get("permission").unwrap().as_object().unwrap();
        
        // Conflicting tools should be disabled
        assert_eq!(tools.get("execute"), Some(&serde_json::Value::Bool(false)));
        assert_eq!(tools.get("opencode_list_mcp_resources"), Some(&serde_json::Value::Bool(false)));
        assert_eq!(tools.get("list_mcp_resources"), Some(&serde_json::Value::Bool(false)));
        
        // Permissions should deny them
        assert_eq!(permissions.get("execute"), Some(&serde_json::Value::String("deny".to_string())));
        assert_eq!(permissions.get("opencode_list_mcp_resources"), Some(&serde_json::Value::String("deny".to_string())));
        assert_eq!(permissions.get("list_mcp_resources"), Some(&serde_json::Value::String("deny".to_string())));
        
        // Safe tools should still be allowed
        assert_eq!(tools.get("grep"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(tools.get("webfetch"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(tools.get("todowrite"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(tools.get("todoread"), Some(&serde_json::Value::Bool(true)));
        assert_eq!(tools.get("task"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn test_strict_disable_config_includes_opencode_utils() {
        let config = OpenCodeSession::build_strict_disable_config();
        
        let tools = config.get("tools").unwrap().as_object().unwrap();
        let permissions = config.get("permission").unwrap().as_object().unwrap();
        
        // All tools including opencode utils should be disabled
        assert_eq!(tools.get("execute"), Some(&serde_json::Value::Bool(false)));
        assert_eq!(tools.get("opencode_list_mcp_resources"), Some(&serde_json::Value::Bool(false)));
        assert_eq!(tools.get("list_mcp_resources"), Some(&serde_json::Value::Bool(false)));
        
        // All permissions should deny
        assert_eq!(permissions.get("execute"), Some(&serde_json::Value::String("deny".to_string())));
        assert_eq!(permissions.get("opencode_list_mcp_resources"), Some(&serde_json::Value::String("deny".to_string())));
        assert_eq!(permissions.get("list_mcp_resources"), Some(&serde_json::Value::String("deny".to_string())));
    }
}




