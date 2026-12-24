use crate::permission::{ClientToolsPolicy, NoToolsPolicy};
use crate::types::RuntimeContext;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::fs;
use dirs;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub defaults: DefaultsConfig,
    #[serde(default)]
    pub routing: RoutingConfig,
    #[serde(default)]
    pub bridge: BridgeConfig,
    #[serde(default)]
    pub reasoning: ReasoningConfig,
    #[serde(default)]
    pub provider: Vec<ProviderConfig>,
    /// `[workspace.<name>]` sections (spec §14).
    #[serde(default)]
    pub workspace: std::collections::HashMap<String, WorkspaceConfig>,
    /// Tool injection limits.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// FIX-KEYSTORE: API key lifecycle / authentication settings.
    #[serde(default)]
    pub auth: AuthConfig,
    /// FIX-QUOTA-ACCOUNTING: per-key/provider/model usage limits.
    #[serde(default)]
    pub quota: QuotaConfig,
    /// Master/node cluster mode (standalone default).
    #[serde(default)]
    pub cluster: ClusterConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RoutingConfig {
    #[serde(default)]
    pub no_tools_policy: NoToolsPolicy,
    #[serde(default)]
    pub on_client_tools: ClientToolsPolicy,
    #[serde(default = "default_workspace")]
    pub default_workspace: String,
    /// Model alias mapping: Copilot/OpenAI model names → AgentGate model IDs
    #[serde(default)]
    pub model_aliases: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct WorkspaceConfig {
    /// Only used in passthrough mode (spec §14).
    #[serde(default = "default_dot")]
    pub path: String,
    #[serde(default = "default_workspace_permission_mode")]
    pub permission_mode: String,
}

fn default_dot() -> String { ".".to_string() }
fn default_workspace_permission_mode() -> String { "read-only".to_string() }

#[derive(Debug, Clone, Deserialize)]
pub struct BatchConfig {
    /// Window to wait for parallel tool calls before issuing a batch.
    #[serde(default = "default_150")]
    pub window_ms: u64,
    /// Maximum tool calls per batch.
    #[serde(default = "default_16")]
    pub max_calls: usize,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self { window_ms: default_150(), max_calls: default_16() }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResumeConfig {
    /// On unknown tool_call_id, replay with a fresh bridge session.
    #[serde(default = "default_true")]
    pub replay: bool,
    /// Wait for missing batch results (ms). 0 = don't wait.
    #[serde(default)]
    pub partial_grace_ms: u64,
    /// Allow replaying the same request idempotently after a broken response.
    #[serde(default)]
    pub allow_retry: bool,
}

impl Default for ResumeConfig {
    fn default() -> Self {
        Self { replay: true, partial_grace_ms: 0, allow_retry: false }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LimitsConfig {
    /// Maximum client tools per request.
    #[serde(default = "default_max_tools")]
    pub max_tools: usize,
      /// Maximum tools to inject for free models (beam-free, etc.).
      #[serde(default = "default_max_inject")]
      pub max_inject: usize,
      /// Maximum serialized bytes per tool schema.
    #[serde(default = "default_65536")]
    pub max_schema_bytes: usize,
    /// Maximum bytes for a tool result.
    #[serde(default = "default_max_result_bytes")]
    pub max_result_bytes: usize,
    /// Maximum bytes of *rendered* conversation sent to a CLI on each turn.
    /// Kept small on purpose: replay re-sends the whole transcript, so a large
    /// budget turns into multi-MB prompts and 120 s+ latency on free models.
    #[serde(default = "default_max_prompt_chars")]
    pub max_prompt_chars: usize,
    /// Maximum number of recent messages to include in rendered conversation.
    /// Older messages are dropped before budget packing; 0 means unlimited.
    #[serde(default = "default_max_history_messages")]
    pub max_history_messages: usize,
    /// Maximum bytes for the total HTTP payload (JSON serialized messages).
    /// Prevents 120s+ timeouts on 9router for huge prompts. 0 = disabled.
    #[serde(default = "default_max_http_payload_bytes")]
    pub max_http_payload_bytes: usize,
    /// Minimal toolset mode: skip non-essential built-in tools and prefer
    /// client-registered tools to reduce per-turn schema/token overhead.
    #[serde(default)]
    pub minimal_toolset: bool,
    /// Tool name prefixes to prioritize before injection truncation. Matching
    /// tools are retained first (deterministic, original relative order kept),
    /// then remaining tools fill the budget. Empty = no priority reordering.
    #[serde(default)]
    pub priority_tool_prefixes: Vec<String>,
    /// Remove stale agentgate temp session workdirs older than this many hours.
    /// 0 disables automatic cleanup.
    #[serde(default = "default_session_workdir_max_age_hours")]
    pub session_workdir_max_age_hours: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_tools: default_max_tools(),
              max_inject: default_max_inject(),
              max_schema_bytes: default_65536(),
            max_result_bytes: default_max_result_bytes(),
            max_prompt_chars: default_max_prompt_chars(),
            max_history_messages: default_max_history_messages(),
            max_http_payload_bytes: default_max_http_payload_bytes(),
            minimal_toolset: false,
            priority_tool_prefixes: Vec::new(),
            session_workdir_max_age_hours: default_session_workdir_max_age_hours(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GuardConfig {
    /// Kill the run when a non-bridge tool is observed.
    #[serde(default = "default_true")]
    pub enforce: bool,
    /// Run the isolation preflight probe before admitting a bridge provider.
    #[serde(default = "default_true")]
    pub preflight_probe: bool,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self { enforce: true, preflight_probe: true }
    }
}

impl Config {
    /// Apply environment overrides (highest priority after CLI flags).
    /// Supported: AGENTGATE_BRIDGE_PORT, AGENTGATE_BRIDGE_CALL_TTL_SECS,
    /// AGENTGATE_BRIDGE_PARK_TTL_SECS, AGENTGATE_BRIDGE_MAX_PARKED_RUNS,
    /// AGENTGATE_BRIDGE_SESSION_TTL_SECS, AGENTGATE_BRIDGE_TRANSPORT.
    pub fn apply_env_overrides(mut self) -> Self {
        if let Ok(v) = std::env::var("AGENTGATE_BRIDGE_PORT") {
            if let Ok(p) = v.parse::<u16>() {
                self.bridge.port = p;
            }
        }
        if let Ok(v) = std::env::var("AGENTGATE_BRIDGE_CALL_TTL_SECS") {
            if let Ok(p) = v.parse() {
                self.bridge.call_ttl_secs = p;
            }
        }
        if let Ok(v) = std::env::var("AGENTGATE_BRIDGE_PARK_TTL_SECS") {
            if let Ok(p) = v.parse() {
                self.bridge.park_ttl_secs = p;
            }
        }
        if let Ok(v) = std::env::var("AGENTGATE_BRIDGE_SESSION_TTL_SECS") {
            if let Ok(p) = v.parse() {
                self.bridge.session_ttl_secs = p;
            }
        }
        if let Ok(v) = std::env::var("AGENTGATE_BRIDGE_MAX_PARKED_RUNS") {
            if let Ok(p) = v.parse() {
                self.bridge.max_parked_runs = p;
            }
        }
        if let Ok(v) = std::env::var("AGENTGATE_BRIDGE_TRANSPORT") {
            self.bridge.transport = Some(v);
        }
        // Token saver knobs (env overrides for live tuning without rebuild).
        if let Ok(v) = std::env::var("AGENTGATE_MAX_HISTORY_MESSAGES") {
            if let Ok(n) = v.parse() { self.limits.max_history_messages = n; }
        }
        if let Ok(v) = std::env::var("AGENTGATE_MAX_PROMPT_CHARS") {
            if let Ok(n) = v.parse() { self.limits.max_prompt_chars = n; }
        }
        if let Ok(v) = std::env::var("AGENTGATE_MAX_RESULT_BYTES") {
            if let Ok(n) = v.parse() { self.limits.max_result_bytes = n; }
        }
        if let Ok(v) = std::env::var("AGENTGATE_MAX_INJECT") {
            if let Ok(n) = v.parse() { self.limits.max_inject = n; }
        }
        if let Ok(v) = std::env::var("AGENTGATE_MAX_TOOLS") {
            if let Ok(n) = v.parse() { self.limits.max_tools = n; }
        }
        self
    }

    /// Build platform-aware runtime context for bridge/prompt/errors/logs.
    pub fn get_runtime_context(&self) -> RuntimeContext {
        let host_os = std::env::consts::OS.to_string();
        let cwd = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .to_string_lossy()
            .to_string();
        let workspace_root = find_workspace_root(&cwd).unwrap_or_else(|| cwd.clone());
        let node_id = self.cluster.node_id.clone();
        let mode = self.cluster.mode.clone();

        let log_hint = if host_os == "windows" {
            format!("{}\\agentgate-local.err.log", workspace_root)
        } else {
            "journalctl -u agentgate.service --since '1 hour ago' -f".to_string()
        };

        RuntimeContext {
            host_os,
            workspace_root,
            cwd,
            session_workdir: None,
            node_id,
            mode,
            log_hint,
        }
    }
}

fn find_workspace_root(start_dir: &str) -> Option<String> {
    let mut current_dir = PathBuf::from(start_dir);
    loop {
        if current_dir.join(".git").is_dir() {
            return Some(current_dir.to_string_lossy().to_string());
        }
        if current_dir.join("Cargo.toml").is_file() {
            return Some(current_dir.to_string_lossy().to_string());
        }
        if !current_dir.pop() {
            return None;
        }
    }
}

fn default_150() -> u64 { 150 }
fn default_16() -> usize { 16 }
// Current-release proven tool budgets (v0.3.45 deployments): 256 client tools
// accepted, 64 injected for free models. Smaller defaults silently hide
// bridged client tools (team_*/vps-*) from the model.
fn default_max_tools() -> usize { 256 }
fn default_max_inject() -> usize { 64 }
fn default_65536() -> usize { 65536 }
fn default_max_result_bytes() -> usize { 32768 }
fn default_max_prompt_chars() -> usize { 24000 }
fn default_max_history_messages() -> usize { 12 }
fn default_max_http_payload_bytes() -> usize { 262144 }
fn default_session_workdir_max_age_hours() -> u64 { 24 }

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            no_tools_policy: NoToolsPolicy::default(),
            on_client_tools: ClientToolsPolicy::default(),
            default_workspace: default_workspace(),
            model_aliases: std::collections::HashMap::new(),
        }
    }
}

fn default_workspace() -> String { "default".to_string() }

#[derive(Debug, Clone, Deserialize)]
pub struct BridgeConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_bridge_host")]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default = "default_600")]
    pub park_ttl_secs: u64,
    /// Background sweeper TTL: stale runs/sessions are reaped after this
    /// idle window (`session_ttl_secs`).
    #[serde(default = "default_1800")]
    pub session_ttl_secs: u64,
    #[serde(default = "default_600")]
    pub call_ttl_secs: u64,
    #[serde(default = "default_15")]
    pub keepalive_interval_secs: u64,
    #[serde(default = "default_8")]
    pub max_parked_runs: usize,
    #[serde(default = "default_4")]
    pub max_runs_per_key: usize,
    #[serde(default = "default_3600")]
    pub max_run_lifetime_secs: u64,
    #[serde(default = "default_64")]
    pub max_steps: usize,
    #[serde(default = "default_true")]
    pub parked_holds_permit: bool,
    #[serde(default = "default_server_name")]
    pub server_name: String,
    /// `[bridge.batch]` (spec §14).
    #[serde(default)]
    pub batch: BatchConfig,
    /// `[bridge.resume]` (spec §14).
    #[serde(default)]
    pub resume: ResumeConfig,
    /// `[bridge.limits]` (spec §14).
    #[serde(default)]
    pub limits: LimitsConfig,
    /// `[bridge.guard]` (spec §14).
    #[serde(default)]
    pub guard: GuardConfig,
    /// MCP transport: `"http"` (loopback MCP over HTTP) or `"stdio_shim"`
    /// (stdlib MCP shim for CLI agents without native MCP support).
    /// Spec §9.7 / §12.2.
    #[serde(default)]
    pub transport: Option<String>,
    /// `[bridge.isolation]` (spec §13.2 / TB-TOOL-02).
    /// Controls selective disabling of built-in OpenCode tools.
    /// Modes:
    ///   - "selective" (default): disable conflicting built-ins (read, write, bash/execute, glob, list, patch), allow grep, webfetch, todo*, task
    ///   - "strict": disable all built-in tools
    ///   - "off": no tool disabling
    #[serde(default)]
    pub isolation: IsolationConfig,
    /// Merge host opencode.json MCP servers into injected bridge config.
    /// Default false for isolation/safety. Enable only when child CLI needs host MCP tools (e.g. AionUI/team MCP).
    #[serde(default)]
    pub passthrough_host_mcp: bool,
    /// If non-empty, only these host MCP server names are merged.
    #[serde(default)]
    pub passthrough_mcp_allowlist: Vec<String>,
    /// Host MCP server names to never merge.
    #[serde(default)]
    pub passthrough_mcp_denylist: Vec<String>,
    /// Allow client-advertised MCP servers (request.mcp_servers / mcpServers) to be merged
    /// into the bridge-injected opencode config. Default false for safety.
    #[serde(default)]
    pub allow_client_mcp: bool,
    /// Emit tool calls whose names are not registered by the client nor known in
    /// the bridge session. Default false (fail-closed): a raw builtin or a stacked
    /// `agentgate_` prefix must never reach a client that cannot execute it.
    /// Only enable when the client is known to expose those tools itself.
    #[serde(default)]
    pub emit_unregistered_tools: bool,
    /// Preemptively reroute opencode free-tier models (*-free, except 9router/free-forever)
    /// to opencode/9router/free-forever to avoid provider.free-limit churn.
    #[serde(default = "default_true")]
    pub reroute_free_models: bool,
    /// Model to use as post-error quota/unavailable failover target.
    /// Empty string disables failover. Default keeps legacy 9router/free-forever fallback.
    #[serde(default = "default_bridge_quota_failover_model")]
    pub quota_failover_model: String,
    /// Allow post-error failover on `model unavailable` / no-route errors.
    /// Default false: unavailable/no-route often means the fallback target is also unavailable.
    #[serde(default)]
    pub quota_failover_on_unavailable: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct IsolationConfig {
    #[serde(default = "default_isolation_mode")]
    pub mode: String,
    /// Additional built-in tools to allow beyond the mode defaults.
    #[serde(default)]
    pub allowed_builtins: Vec<String>,
    /// Override: explicitly disable these built-in tools.
    #[serde(default)]
    pub disabled_builtins: Vec<String>,
    /// When true (default), skip verbose `permission` block in opencode.json for free models
    /// to avoid provider.free-limit errors (beam-free etc.). Keep `tools` block for safety.
    #[serde(default = "default_true")]
    pub minimal_free_model: bool,
}

impl Default for IsolationConfig {
    fn default() -> Self {
        Self {
            mode: default_isolation_mode(),
            allowed_builtins: Vec::new(),
            disabled_builtins: Vec::new(),
            minimal_free_model: true,
        }
    }
}

fn default_isolation_mode() -> String { "selective".to_string() }

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            host: default_bridge_host(),
            port: 0,
            park_ttl_secs: default_600(),
            session_ttl_secs: default_1800(),
            call_ttl_secs: default_600(),
            keepalive_interval_secs: default_15(),
            max_parked_runs: default_2(),
            max_runs_per_key: default_4(),
            max_run_lifetime_secs: default_3600(),
            max_steps: default_64(),
            parked_holds_permit: default_true(),
            server_name: default_server_name(),
            transport: None,
            batch: BatchConfig::default(),
            resume: ResumeConfig::default(),
            limits: LimitsConfig::default(),
            guard: GuardConfig::default(),
            isolation: IsolationConfig::default(),
            passthrough_host_mcp: false,
            passthrough_mcp_allowlist: Vec::new(),
            passthrough_mcp_denylist: Vec::new(),
            allow_client_mcp: false,
            emit_unregistered_tools: false,
            reroute_free_models: false,
            quota_failover_model: default_bridge_quota_failover_model(),
            quota_failover_on_unavailable: false,
        }
    }
}

fn default_true() -> bool { true }
fn default_bridge_quota_failover_model() -> String { "opencode/9router/free-forever".to_string() }
fn default_bridge_host() -> String { "127.0.0.1".to_string() }
fn default_600() -> u64 { 600 }
fn default_1800() -> u64 { 1800 }
fn default_15() -> u64 { 15 }
fn default_8() -> usize { 8 }
fn default_4() -> usize { 4 }
fn default_2() -> usize { 2 }
fn default_1() -> usize { 1 }
fn default_3600() -> u64 { 3600 }
fn default_64() -> usize { 64 }
fn default_server_name() -> String { "agentgate".to_string() }

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub api_keys: Vec<String>,
    #[serde(default = "default_timeout")]
    pub request_timeout_secs: u64,
    #[serde(default)]
    pub cors: bool,
}

/// FIX-KEYSTORE: `[server.auth]` — lifecycle-backed API key authentication.
///
/// Backward compatible: when `enabled = false` (the default), the legacy
/// `server.api_keys` static list keeps working exactly as before. When enabled,
/// requests are authenticated against the SQLite key store, and `/admin/*`
/// additionally requires the `admin` scope.
#[derive(Debug, Clone, Deserialize)]
pub struct AuthConfig {
    /// Enable lifecycle-backed auth. Default: false (legacy static keys).
    #[serde(default)]
    pub enabled: bool,
    /// SQLite file for keys + usage. Default: `<config dir>/agentgate/keys.sqlite3`.
    #[serde(default)]
    pub key_store_path: Option<PathBuf>,
    /// Static keys that always have `admin` scope (bootstrap / break-glass).
    #[serde(default)]
    pub admin_keys: Vec<String>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self { enabled: false, key_store_path: None, admin_keys: Vec::new() }
    }
}

/// FIX-QUOTA-ACCOUNTING: a quota rule overlay for a provider/model pair.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct QuotaRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub limits: QuotaLimits,
}

/// FIX-QUOTA-ACCOUNTING: limit set. `None` means "no limit for this dimension".
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
pub struct QuotaLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_minute: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_per_day: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens_per_day: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_per_day: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens_per_day: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_body_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses_per_day: Option<u64>,
}

impl QuotaLimits {
    /// Overlay `Some` values of `other` on top of `self`.
    pub fn overlay(&self, other: &QuotaLimits) -> QuotaLimits {
        QuotaLimits {
            requests_per_minute: other.requests_per_minute.or(self.requests_per_minute),
            requests_per_day: other.requests_per_day.or(self.requests_per_day),
            input_tokens_per_day: other.input_tokens_per_day.or(self.input_tokens_per_day),
            output_tokens_per_day: other.output_tokens_per_day.or(self.output_tokens_per_day),
            total_tokens_per_day: other.total_tokens_per_day.or(self.total_tokens_per_day),
            max_concurrent_requests: other.max_concurrent_requests.or(self.max_concurrent_requests),
            max_body_bytes: other.max_body_bytes.or(self.max_body_bytes),
            max_uses_total: other.max_uses_total.or(self.max_uses_total),
            max_uses_per_day: other.max_uses_per_day.or(self.max_uses_per_day),
        }
    }
}

/// FIX-QUOTA-ACCOUNTING: `[quota]` defaults + overlays.
#[derive(Debug, Clone, Deserialize)]
pub struct QuotaConfig {
    #[serde(default = "default_quota_limits")]
    pub defaults: QuotaLimits,
    #[serde(default)]
    pub rules: Vec<QuotaRule>,
    /// How often the watcher re-checks quota-disabled models (default 12h).
    #[serde(default = "default_43200")]
    pub watcher_interval_secs: u64,
    /// Cooldown from the FIRST free-limit notification before re-enable.
    /// Upstream free limits reset within minutes, so the default is short
    /// (600s); a 12h hold only starves the pool of healthy models.
    #[serde(default = "default_cooldown_secs")]
    pub cooldown_secs: u64,
    /// Opt-in lightweight probe before re-enabling (default false: schedule only).
    #[serde(default)]
    pub probe_on_recheck: bool,
    /// Apply limit enforcement even to requests without a lifecycle key
    /// (legacy static-key / no-auth deployments). Default false: accounting is
    /// always on, but limits are only enforced for real keys unless opted in.
    #[serde(default)]
    pub enforce_anonymous: bool,
}

fn default_43200() -> u64 { 43_200 }
fn default_cooldown_secs() -> u64 { 600 }

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            defaults: default_quota_limits(),
            rules: Vec::new(),
            watcher_interval_secs: default_43200(),
            cooldown_secs: default_cooldown_secs(),
            probe_on_recheck: false,
            enforce_anonymous: false,
        }
    }
}

fn default_quota_limits() -> QuotaLimits {
    // Spec SAFE defaults (docs/AGENTGATE_HTTP_CHAT_COMPLETIONS_SPEC.md §7.4/§10).
    QuotaLimits {
        requests_per_minute: Some(60),
        requests_per_day: Some(2000),
        input_tokens_per_day: Some(1_000_000),
        output_tokens_per_day: Some(1_000_000),
        total_tokens_per_day: None,
        max_concurrent_requests: Some(10),
        max_body_bytes: Some(4 * 1024 * 1024),
        max_uses_total: None,
        max_uses_per_day: None,
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct DefaultsConfig {
    #[serde(default = "default_cwd")]
    pub workdir: PathBuf,
    #[serde(default = "default_concurrency")]
    pub max_concurrency_per_provider: usize,
    #[serde(default = "default_cache_ttl")]
    pub model_cache_ttl_secs: u64,
    #[serde(default = "default_first_token_timeout")]
    pub first_token_timeout_secs: u64,
    /// Max silence between SSE events before the gateway emits an idle-timeout
    /// warning and ends the stream. Env `AGENTGATE_STREAM_IDLE_TIMEOUT_SECS`
    /// overrides this value when set.
    #[serde(default = "default_stream_idle_timeout")]
    pub stream_idle_timeout_secs: u64,
    /// Bridge turn timeout for opencode CLI turns. Env `AGENTGATE_BRIDGE_TIMEOUT_SECS`
    /// overrides this value when set.
    #[serde(default = "default_bridge_turn_timeout")]
    pub bridge_turn_timeout_secs: u64,
}

fn default_first_token_timeout() -> u64 { 300 }
fn default_stream_idle_timeout() -> u64 { 300 }
fn default_bridge_turn_timeout() -> u64 { 300 }

#[derive(Debug, Clone, Deserialize)]
pub struct ReasoningConfig {
    #[serde(default = "default_reasoning_format")]
    pub format: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_40")]
    pub flush_ms: u64,
    #[serde(default = "default_256")]
    pub flush_bytes: usize,
    /// Send `"content": null` while reasoning deltas are being streamed.
    #[serde(default = "default_true")]
    pub null_content: bool,
    /// Emit the assistant role chunk before the CLI produces output.
    #[serde(default = "default_true")]
    pub early_role_chunk: bool,
    /// Hard cap on reasoning characters forwarded for a single turn.
    #[serde(default = "default_max_reasoning_chars")]
    pub max_chars_per_turn: usize,
    /// Hard cap on reasoning blocks per turn.
    #[serde(default = "default_max_reasoning_blocks")]
    pub max_blocks_per_turn: u32,

    /// Fallback behaviour when the CLI/model exposes no reasoning: `activity` | `none` | `induce`.
    #[serde(default = "default_activity")]
    pub fallback: String,
    #[serde(default = "default_true")]
    pub activity_via_reasoning: bool,
    #[serde(default)]
    pub activity_args: bool,
    #[serde(default = "default_activity_interval")]
    pub activity_min_interval_ms: u64,
    #[serde(default = "default_activity_lang")]
    pub activity_lang: String,
    #[serde(default = "default_activity_prefix")]
    pub activity_prefix: String,
    /// Marker for omitted thinking blocks: `activity` | `none`.
    #[serde(default = "default_activity")]
    pub omitted_marker: String,

    /// Best-effort redaction patterns applied to reasoning/activity text before it reaches clients.
    #[serde(default = "default_redact_patterns")]
    pub redact_patterns: Vec<String>,

    // Provider-specific knobs (spec_reasoning §12).
    #[serde(default = "default_true")]
    pub partial_messages: bool,
    #[serde(default = "default_reasoning_source")]
    pub source: String,
    #[serde(default = "default_true")]
    pub lenient_events: bool,
    #[serde(default = "default_true")]
    pub use_native_api: bool,
    #[serde(default)]
    pub replay_thinking: bool,
}

impl Default for ReasoningConfig {
    fn default() -> Self {
        Self {
            format: default_reasoning_format(),
            enabled: true,
            flush_ms: default_40(),
            flush_bytes: default_256(),
            null_content: true,
            early_role_chunk: true,
            max_chars_per_turn: default_max_reasoning_chars(),
            max_blocks_per_turn: default_max_reasoning_blocks(),
            fallback: default_activity(),
            activity_via_reasoning: true,
            activity_args: false,
            activity_min_interval_ms: default_activity_interval(),
            activity_lang: default_activity_lang(),
            activity_prefix: default_activity_prefix(),
            omitted_marker: default_activity(),
            redact_patterns: default_redact_patterns(),
            partial_messages: true,
            source: default_reasoning_source(),
            lenient_events: true,
            use_native_api: true,
            replay_thinking: false,
        }
    }
}

fn default_reasoning_format() -> String { "reasoning_content".to_string() }
fn default_40() -> u64 { 40 }
fn default_256() -> usize { 256 }
fn default_max_reasoning_chars() -> usize { 200_000 }
fn default_max_reasoning_blocks() -> u32 { 64 }
fn default_activity() -> String { "activity".to_string() }
fn default_activity_interval() -> u64 { 1500 }
fn default_activity_lang() -> String { "id".to_string() }
fn default_activity_prefix() -> String { "⏳ ".to_string() }
fn default_reasoning_source() -> String { "run".to_string() }
fn default_redact_patterns() -> Vec<String> {
    vec![
        r"(?i)api[_-]?key\s*[:=]\s*\S+".to_string(),
        r"sk-[A-Za-z0-9_-]{16,}".to_string(),
    ]
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ProviderConfig {
    pub id: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bin: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub models_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub chat_cmd: Option<Vec<String>>,
    #[serde(default)]
    pub strip_ansi: bool,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub num_ctx: Option<usize>,
    #[serde(default = "default_true")]
    pub bridge: bool,
    #[serde(default)]
    pub transport: Option<String>,
    /// Models that don't support tool calling (for model_no_tool_support check)
    #[serde(default)]
    pub model_no_tool_support: Vec<String>,
    /// Reasoning configuration for this provider
    #[serde(default)]
    pub reasoning: ReasoningConfig,
    /// Reasoning effort: "low" | "medium" | "high"
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Budget tokens for thinking/reasoning
    #[serde(default)]
    pub thinking_budget_tokens: Option<usize>,
    /// Ollama mode: "native" | "cli"
    #[serde(default)]
    pub ollama_mode: Option<String>,
    /// Ollama keep-alive duration for CLI mode (e.g. "10m").
    #[serde(default)]
    pub keep_alive: Option<String>,
    /// Ollama stream timeout in seconds.
    #[serde(default)]
    pub ollama_stream_timeout: Option<u64>,
    /// When true, expose tools to a CLI/model that lacks native tool calling by
    /// prompting for JSON tool calls and parsing them from the output.
    #[serde(default)]
    pub prompt_tools_fallback: bool,

    // ---- HTTP upstream provider fields (OpenAI-compatible) ----
    // These are optional and backwards compatible: existing CLI providers keep
    // their behavior because `mode`/`type` default to `cli`.
    /// Execution mode: `cli` (default, preserves legacy behavior), `http`, `auto`.
    #[serde(default = "default_cli_mode")]
    pub mode: String,
    /// Provider type: `cli` (default) or `http_openai_compatible`.
    /// `type` is a Rust keyword, so the field is renamed at the serde boundary.
    #[serde(rename = "type", default = "default_cli_provider_type")]
    pub provider_type: String,
    /// Upstream adapter. `openai_compatible_chat` is the default for HTTP providers.
    #[serde(default = "default_adapter")]
    pub adapter: String,
    /// Chat completions path, relative to `base_url`.
    #[serde(default = "default_chat_completions_path")]
    pub chat_completions_path: String,
    /// Model catalog path, relative to `base_url` (used by `/v1/models` sync).
    #[serde(default = "default_models_path")]
    pub models_path: String,
    /// Upstream auth scheme: `bearer` | `header` | `none`.
    #[serde(default = "default_auth_type")]
    pub auth_type: String,
    /// Environment variable holding the upstream API key (preferred over `api_key`).
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Inline upstream API key. Discouraged; prefer `api_key_env`.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Expected key prefix, e.g. `nvapi-` for NVIDIA NIM. Used to validate env keys.
    #[serde(default)]
    pub api_key_prefix: Option<String>,
    /// Endpoint mapping verification status: `verified` | `unverified`.
    #[serde(default = "default_unverified")]
    pub mapping_status: String,
    /// Per-request upstream timeout in seconds.
    #[serde(default = "default_http_timeout")]
    pub timeout_secs: u64,
    /// Retry attempts after the first request (0 = no retries).
    #[serde(default)]
    pub max_retries: u32,
    /// Backoff delays in milliseconds, one entry per retry attempt.
    #[serde(default)]
    pub retry_backoff_ms: Vec<u64>,
    /// Forward client `tools` to the upstream.
    #[serde(default = "default_true")]
    pub forward_tools: bool,
    /// Forward `tool_choice`. Some NIM models reject this field (422).
    #[serde(default = "default_true")]
    pub forward_tool_choice: bool,
    /// Forward `response_format`. Some NIM models reject this field (422).
    #[serde(default = "default_true")]
    pub forward_response_format: bool,
    /// Forward `stream` / accept SSE upstream.
    #[serde(default = "default_true")]
    pub forward_stream: bool,
    /// Max idle wait between SSE events before failing over.
    #[serde(default = "default_http_timeout")]
    pub stream_idle_timeout_secs: u64,
    /// Verify upstream TLS certificates.
    #[serde(default = "default_true")]
    pub verify_tls: bool,
    /// Upstream model to use when the client omits/aliases the model.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Upstream HTTP status codes classified as quota/rate-limit (failover trigger).
    #[serde(default)]
    pub quota_exhausted_statuses: Vec<u16>,
}

fn default_cli_mode() -> String { "cli".to_string() }
fn default_cli_provider_type() -> String { "cli".to_string() }
fn default_adapter() -> String { "openai_compatible_chat".to_string() }
fn default_chat_completions_path() -> String { "/chat/completions".to_string() }
fn default_models_path() -> String { "/models".to_string() }
fn default_auth_type() -> String { "bearer".to_string() }
fn default_unverified() -> String { "unverified".to_string() }
fn default_http_timeout() -> u64 { 120 }

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8787
}

fn default_timeout() -> u64 {
    600
}

fn default_cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn default_concurrency() -> usize {
    5
}

fn default_cache_ttl() -> u64 {
    // Raised from 300s: fewer provider model-list re-probes means fewer
    // latency spikes when the cache expires (see docs/spec_latensi.md).
    900
}


#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClusterConfig {
    /// standalone | master | node
    #[serde(default = "default_cluster_mode")]
    pub mode: String,
    #[serde(default = "default_node_id")]
    pub node_id: String,
    #[serde(default)]
    pub master_url: Option<String>,
    /// Public/tailscale URL of this node (advertised to master in node mode).
    #[serde(default)]
    pub node_url: Option<String>,
    #[serde(default)]
    pub join_token: Option<String>,
    #[serde(default)]
    pub node_auth_token: Option<String>,
    #[serde(default)]
    pub tailscale_only: bool,
    /// Max concurrent active requests/sessions this node will execute locally.
    #[serde(default = "default_node_max_active_sessions")]
    pub max_active_sessions: u32,
    /// Allow master-pushed binary updates on this node
    /// (`POST /internal/cluster/update-binary`, orchestrated by
    /// `POST /internal/cluster/nodes/:id/update-binary` on the master).
    /// `None` (default): allowed only when a cluster token
    /// (`join_token` / `node_auth_token`) is configured. `Some(false)` always
    /// denies. `Some(true)` explicitly opts in.
    #[serde(default)]
    pub allow_binary_update: Option<bool>,
    /// Directory containing version descriptor files for the portal update menu.
    /// Each file named `<version>` (e.g. `0.3.80.md`) represents an available
    /// version. `None` disables version listing. Set to e.g.
    /// `/project-ai/agentgate/versi-update` on node-ai. Binaries for one-click
    /// update-all live here too (`<version>` linux, `<version>.exe` windows;
    /// see `release_dir`), a bare `.md` marker is list-only.
    #[serde(default)]
    pub version_dir: Option<String>,
    #[serde(default)]
    pub release_dir: Option<String>,
    #[serde(default)]
    pub master: MasterConfig,
}

fn default_cluster_mode() -> String { "standalone".to_string() }
fn default_node_id() -> String {
    std::env::var("HOSTNAME").unwrap_or_else(|_| "agentgate-node".to_string())
}
fn default_node_max_active_sessions() -> u32 { 3 }

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            mode: default_cluster_mode(),
            node_id: default_node_id(),
            master_url: None,
            node_url: None,
            join_token: None,
            node_auth_token: None,
            tailscale_only: false,
            max_active_sessions: default_node_max_active_sessions(),
            allow_binary_update: None,
            version_dir: None,
            release_dir: None,
            master: MasterConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MasterConfig {
    /// Master can also execute requests as a node.
    #[serde(default = "default_true")]
    pub can_execute: bool,
    #[serde(default = "default_master_self_node_id")]
    pub self_node_id: String,
    #[serde(default = "default_scheduler")]
    pub scheduler: String,
    #[serde(default = "default_true")]
    pub sticky_session: bool,
    #[serde(default)]
    pub nodes: Vec<SeedNodeConfig>,
    /// FIX-MASTER-HTTP-FAILOVER: how the master answers when every worker
    /// surfaced a quota/no-route error for the original model.
    /// `""`/`"node"` (default) = legacy behaviour: retry
    /// `opencode/9router/free-forever` on workers, then one final
    /// allow-local-failover attempt on the first node (CLI degrade).
    /// `"http"` = workers only ever serve healthy models; the master
    /// executes the failover itself against an HTTP OpenAI-compatible
    /// 9router provider (see `[[provider]]` `type = "http_openai_compatible"`,
    /// or the `provider.9router` entry in `opencode.json` as fallback).
    #[serde(default)]
    pub quota_failover_mode: String,
    /// HTTP provider id for master failover. Default resolution: this
    /// value, then `"9router"`, then the same id in `opencode.json`.
    #[serde(default)]
    pub quota_failover_provider: Option<String>,
    /// Gateway model id used for master HTTP failover. The upstream model
    /// is the part after the provider prefix (`9router/free-forever` →
    /// upstream `free-forever`).
    #[serde(default = "default_quota_failover_model")]
    pub quota_failover_model: String,
}

fn default_master_self_node_id() -> String { "node-master".to_string() }
fn default_scheduler() -> String { "least_inflight_weighted".to_string() }
fn default_quota_failover_model() -> String { "9router/free-forever".to_string() }

impl Default for MasterConfig {
    fn default() -> Self {
        Self {
            can_execute: true,
            self_node_id: default_master_self_node_id(),
            scheduler: default_scheduler(),
            sticky_session: true,
            nodes: Vec::new(),
            quota_failover_mode: String::new(),
            quota_failover_provider: None,
            quota_failover_model: default_quota_failover_model(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SeedNodeConfig {
    pub id: String,
    pub url: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default = "default_max_inflight")]
    pub max_inflight: u32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub platform: Option<String>,
}

fn default_weight() -> u32 { 1 }
fn default_max_inflight() -> u32 { 8 }
impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            defaults: DefaultsConfig::default(),
            routing: RoutingConfig::default(),
            bridge: BridgeConfig::default(),
            reasoning: ReasoningConfig::default(),
            provider: Vec::new(),
            workspace: std::collections::HashMap::new(),
            limits: LimitsConfig::default(),
            auth: AuthConfig::default(),
            quota: QuotaConfig::default(),
            cluster: ClusterConfig::default(),
        }
    }
}

/// Load config from TOML file
pub async fn load_config() -> anyhow::Result<Config> {
    // Try to find config file
    let config_path = find_config_path()?;
    
    if config_path.exists() {
        let content = fs::read_to_string(&config_path).await?;
        let config: Config = toml::from_str(&content)?;
        Ok(config)
    } else {
        Ok(Config::default())
    }
}

/// Find config file in order: CLI flag / ENV var (handled by caller), cwd,
/// legacy `%APPDATA%\agentgate.toml`, XDG `~/.config/agentgate/agentgate.toml`,
/// per-app `%APPDATA%\agentgate\agentgate.toml`, then cwd for creation.
fn find_config_path() -> anyhow::Result<PathBuf> {
    // 1. Check current directory first
    let cwd_path = std::env::current_dir()?.join("agentgate.toml");
    if cwd_path.exists() {
        return Ok(cwd_path);
    }

    // 2. Legacy Windows path. Existing deployments keep their live config here
    //    (host 0.0.0.0 + api_keys). Must win over the XDG path below, otherwise a
    //    rebuilt binary silently falls back to localhost defaults -> ECONNREFUSED.
    if let Some(config_dir) = dirs::config_dir() {
        let legacy = config_dir.join("agentgate.toml");
        if legacy.exists() {
            return Ok(legacy);
        }
    }

    // 3. XDG config dir (Linux, macOS, often Windows as well)
    //    Using XDG_CONFIG_HOME or ~/.config
    if let Some(mut config_dir) = dirs::home_dir() {
        config_dir.push(".config");
        config_dir.push("agentgate");
        config_dir.push("agentgate.toml");
        if config_dir.exists() {
            return Ok(config_dir);
        }
    }

    // 4. Per-app config dir: AppData\Roaming\agentgate\agentgate.toml
    if let Some(config_dir) = dirs::config_dir() {
        let path = config_dir.join("agentgate").join("agentgate.toml");
        if path.exists() {
            return Ok(path);
        }
    }

    // 5. Fallback to current directory for creation if none exist
    Ok(std::env::current_dir()?.join("agentgate.toml"))
}

/// Default config template used by `agentgate init`.
/// Kept as a function so tests can assert the generated file is valid TOML.
pub fn default_config_content() -> &'static str {
    r#"# AgentGate Configuration
# Generated by 'agentgate init' — defaults match the current release (see CHANGELOG.md).
# For cluster master/node installs, see INSTALL.md and docs/agentgate-cluster.md.
# SECURITY NOTICE: This file controls network exposure. Read comments carefully.

[server]
# Bind address: "127.0.0.1" (localhost only, SAFE) or "0.0.0.0" (all interfaces, REQUIRES api_keys)
# DEFAULT: "127.0.0.1" — only accepts local connections.
# WARNING: If you change to "0.0.0.0", you MUST set api_keys below, otherwise
# the server will be open to the entire network with NO AUTHENTICATION.
host = "127.0.0.1"
port = 8787

# API keys for Bearer token authentication.
# DEFAULT: [] (empty) — authentication DISABLED.
# If empty AND host is "0.0.0.0" or "::", the server is PUBLICLY ACCESSIBLE.
# For production or any non-localhost bind, set at least one strong random key:
# api_keys = ["your-secure-random-key-here"]
api_keys = []
request_timeout_secs = 300

# Cross-Origin Resource Sharing (CORS).
# DEFAULT: false — blocks browser requests from other origins.
# Set to true ONLY if you have a specific frontend origin and understand the risks.
# When true, allows ALL origins (*), ALL methods, ALL headers — not suitable for production.
# For production, use a reverse proxy (nginx, Caddy) with explicit CORS policy instead.
cors = false

[defaults]
workdir = "."
max_concurrency_per_provider = 2
model_cache_ttl_secs = 900
first_token_timeout_secs = 300

[bridge]
# FIX-QUOTA-03: Reduce concurrent runs for free tier to prevent quota exhaustion.
# These keys belong to [bridge]; under [bridge.limits] they were silently ignored.
max_runs_per_key = 2
max_parked_runs = 2
# FIX-QUOTA-STEP: lower from 50 to bound free-tier provider calls per tool loop.
max_steps = 20
call_ttl_secs = 600
park_ttl_secs = 120

# Merge host opencode.json MCP servers into the injected bridge config.
# Default false in code for isolation/safety; the proven deployment enables it
# so client/host MCP tools (e.g. vps-*, team_*) reach the model.
passthrough_host_mcp = true
emit_unregistered_tools = true
passthrough_mcp_allowlist = ["*"]
passthrough_mcp_denylist = []
# Allow client-advertised MCP servers (request.mcp_servers / mcpServers) to be merged into bridge config.
allow_client_mcp = true
# Preemptively reroute opencode free-tier models (*-free, except 9router/free-forever)
# to opencode/9router/free-forever to avoid provider.free-limit churn.
reroute_free_models = false
# Post-error failover target model. Empty string disables quota/unavailable failover.
quota_failover_model = "opencode/9router/free-forever"
# Allow failover on "model unavailable/no-route" errors (default false: avoids failing over to a target that is also unavailable).
quota_failover_on_unavailable = false

[bridge.isolation]
# mode = "selective" | "strict" | "off"
# selective: disable conflicting built-ins (read, write, bash/execute, glob, list, patch), allow grep, webfetch, todo*, task
# strict: disable all built-in tools
# off: no tool disabling
mode = "selective"
# Additional built-in tools to allow beyond the mode defaults.
# FIX-TOOL-EXEC: do NOT allow opencode built-in `execute` here — it competes
# with the bridged MCP tool and emits a raw `execute` tool_call that AionUI
# cannot resolve ("unknown tool"). The bridged tool is canonicalized to `bash`
# and mapped back to the client-registered name (execCommand/execute).
allowed_builtins = []
# Override: explicitly disable these built-in tools
disabled_builtins = []
# FIX-FREELIMIT-01: When true (default), skip verbose permission block in opencode.json
# to avoid triggering provider.free-limit on free models (beam-free etc.)
minimal_free_model = true

# MCP tool-hold truncation (bridge.rs execute_tool path).
[bridge.limits]
max_inject = 64
max_tools = 256
max_prompt_chars = 24000
max_result_bytes = 32768
max_history_messages = 12
priority_tool_prefixes = ["team_", "aionui-team", "vps-mcp", "vps_", "list_nodes", "run_command", "check_status", "list_dir", "system_info", "service_mgmt", "mcp__aionui-browser_", "glob", "skill_local", "check_mcp_local"]

# Rendered-conversation limits actually used by the CLI/bridge provider.
# A replay re-sends the whole transcript, so this budget must stay small.
# The history window snaps to a clean tool-exchange boundary (never starts
# on an orphan tool result) and extends to the latest user instruction; the
# latest dropped instruction and recent tool actions are pinned above it.
[limits]
max_inject = 64
max_tools = 256
max_prompt_chars = 24000
max_result_bytes = 32768
max_history_messages = 12
session_workdir_max_age_hours = 24
priority_tool_prefixes = ["team_", "aionui-team", "vps-mcp", "vps_", "list_nodes", "run_command", "check_status", "list_dir", "system_info", "service_mgmt", "mcp__aionui-browser_", "glob", "skill_local", "check_mcp_local"]

# Quota state for free models. Defaults: cooldown 600s after the first
# free-limit notice, watcher re-check every 12h. Re-enable manually with:
#   agentgate --config <cfg> modelfree enable
# [quota]
# cooldown_secs = 600
# watcher_interval_secs = 43200

# Cluster mode. standalone = single gateway (default). For master/node
# installs see INSTALL.md and docs/agentgate-cluster.md.
[cluster]
mode = "standalone"   # standalone | master | node
# node_id = "my-node"
# master_url = "http://<master-tailnet-ip>:8780"     # node mode only
# node_url = "http://<this-node-tailnet-ip>:8780"     # node mode only
# tailscale_only = false    # true requires 100.* / *.ts.net / loopback URLs
# max_active_sessions = 3   # default 3 concurrent sessions per node
# join_token = ""           # optional; same value on master + all nodes
# node_auth_token = ""      # optional; same value on master + all nodes
# allow_binary_update = true  # master-push binary updates; default: only when a cluster token is set
#
# Master example (adapt in master mode):
# [cluster.master]
# can_execute = false       # false = router-only master (proven deployment)
# self_node_id = "my-master"
# scheduler = "least_inflight_weighted"
# sticky_session = true
# quota_failover_mode = "http"   # http = master executes quota failover itself
#                                # via HTTP 9router; "" / "node" = legacy worker degrade
# quota_failover_provider = "9router"
# quota_failover_model = "9router/free-forever"  # upstream model: "free-forever"

[routing]
no_tools_policy = "chat_only"
on_client_tools = "bridge"
default_workspace = "default"
# Model alias mapping handled in code defaults (service.rs resolve_model_alias)
# FIX-TEST-MODEL: 9router is an upstream aggregator, not a local provider, so
# map its model names to a locally registered free model for testing.
model_aliases = { "9router/free_forever" = "opencode/9router/free-forever", "agg/9router/free_forever" = "opencode/9router/free-forever", "free_forever" = "opencode/9router/free-forever" }

# Provider configurations
[[provider]]
id = "opencode"
bin = "opencode"
keep_alive = "10m"
models_cmd = ["models"]
chat_cmd = ["run", "--model", "{model}", "--thinking", "--format", "json", "{prompt}"]
strip_ansi = true
enabled = true
models = ["opencode/big-pickle", "opencode/deepseek-v4.1-flash-free", "opencode/hy4-flash-free", "opencode/iceman-free", "opencode/mimo-v2.6-flash-free", "opencode/nemotron-3.5-lightning-free", "opencode/nemotron-3.5-super-vl-free", "opencode/seaglass-alpha-free", "opencode/subq-savant-1.4-free", "opencode/tidepool-alpha-free", "opencode/muse-ember-1.1-free"]
transport = "stdio_shim"

[[provider]]
id = "gemini"
bin = "gemini"
models_cmd = ["list", "--format", "json"]
chat_cmd = ["generate", "--model", "{model}", "--prompt-stdin"]
strip_ansi = true
enabled = true
models = ["gemini-2.5-pro", "gemini-2.5-flash"]

[[provider]]
id = "ollama"
bin = "ollama"
ollama_mode = "cli"
ollama_stream_timeout = 300
models_cmd = ["list"]
chat_cmd = ["run", "{model}"]
strip_ansi = true
enabled = true
models = ["llama3", "deepseek-r1", "phi3"]

# -----------------------------------------------------------------------------
# NVIDIA NIM (OpenAI-compatible HTTP provider)
# Verified mapping: https://docs.api.nvidia.com/nim/reference/llm-apis
# Requires NVIDIA_API_KEY (`nvapi-*`). Kept disabled until a key is configured
# and `enabled = true` is explicitly chosen. No CLI process is spawned.
# -----------------------------------------------------------------------------
[[provider]]
id = "nvidia"
type = "http_openai_compatible"
mode = "http"
adapter = "openai_compatible_chat"
base_url = "https://integrate.api.nvidia.com/v1"
chat_completions_path = "/chat/completions"
models_path = "/models"
auth_type = "bearer"
api_key_env = "NVIDIA_API_KEY"
api_key_prefix = "nvapi-"
mapping_status = "verified"
enabled = false
bridge = false
default_model = "meta/llama-3.3-70b-instruct"
# Seed catalog; `/v1/models` sync refreshes this from GET /models when enabled.
models = [
  "meta/llama-3.3-70b-instruct",
  "meta/llama-3.1-8b-instruct",
  "meta/llama-3.1-70b-instruct",
  "qwen/qwen3-next-80b-a3b-instruct",
  "deepseek-ai/deepseek-v4-flash",
]
timeout_secs = 120
max_retries = 2
retry_backoff_ms = [250, 1000]
forward_tools = true
# NIM ChatRequest has additionalProperties=false and does not declare
# tool_choice / response_format / seed; forwarding them can return 422.
forward_tool_choice = false
forward_response_format = false
forward_stream = true
stream_idle_timeout_secs = 300
verify_tls = true
quota_exhausted_statuses = [429]

# -----------------------------------------------------------------------------
# 9router (OpenAI-compatible HTTP provider) — master quota failover target
# FIX-MASTER-HTTP-FAILOVER: when every worker surfaced quota/no-route for
# the original model, the master in "http" mode executes the failover
# against this provider directly over HTTP — workers never CLI-degrade.
# base_url may be a local endpoint (e.g. Docker 9router on the master:
# "http://127.0.0.1:20128/v1") or a public one. If this provider is not
# enabled, the master falls back to provider.9router (baseURL + apiKey)
# from opencode.json. API key: set env NINEROUTER_API_KEY via a systemd
# EnvironmentFile (mode 600) — never commit an inline key to the repo.
# -----------------------------------------------------------------------------
[[provider]]
id = "9router"
type = "http_openai_compatible"
mode = "http"
adapter = "openai_compatible_chat"
base_url = "http://127.0.0.1:20128/v1"
chat_completions_path = "/chat/completions"
models_path = "/models"
auth_type = "bearer"
api_key_env = "NINEROUTER_API_KEY"
mapping_status = "verified"
enabled = false
bridge = false
models = ["9router/free-forever"]
timeout_secs = 120
forward_tools = true
forward_stream = true

# =============================================================================
# SECURITY HARDENING GUIDE
# =============================================================================
# 1. DEFAULT CONFIG IS SAFE:
#    - host = "127.0.0.1" (localhost only)
#    - api_keys = [] (auth disabled, but only local access)
#    - cors = false (no cross-origin requests)
#
# 2. TO EXPOSE TO NETWORK (e.g., LAN, VPN, public IP):
#    a) Change host to "0.0.0.0" (IPv4) or "::" (IPv6)
#    b) SET api_keys = ["your-secure-random-key"] (at least one key)
#    c) Consider setting cors = false and using a reverse proxy for CORS
#    d) Enable TLS via reverse proxy (nginx/Caddy with Let's Encrypt)
#
# 3. API KEY GENERATION:
#    Use a cryptographically secure random string:
#    - openssl rand -hex 32
#    - or: python3 -c 'import secrets; print(secrets.token_urlsafe(32))'
#
# 4. CORS WARNING:
#    cors = true allows ANY website to make requests to your agentgate.
#    This enables CSRF and data exfiltration if api_keys are known/guessable.
#    Only enable if you have a specific trusted frontend origin.
#    For production, configure CORS at the reverse proxy level instead.
#
# 5. BRIDGE ENDPOINTS (/ _bridge/*):
#    These use per-session tokens, not api_keys. They are always accessible
#    if the session token is known. Ensure session tokens are not leaked.
# =============================================================================
"#
}

/// Create default config file. Writes to `path` when the caller passed an
/// explicit `--config`, otherwise to `~/.config/agentgate/agentgate.toml`.
/// Returns the path actually written.
pub async fn write_default_config(path: Option<&std::path::Path>, force: bool) -> anyhow::Result<PathBuf> {
    let config_content = default_config_content();

    let path = match path {
        Some(p) => p.to_path_buf(),
        None => {
            let mut p = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?;
            p.push(".config");
            p.push("agentgate");
            p.push("agentgate.toml");
            p
        }
    };

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).await?;
        }
    }

    if path.exists() && !force {
        anyhow::bail!("Config file already exists at {}. Use --force to overwrite.", path.display());
    }

    tokio::fs::write(&path, config_content).await?;
    tracing::info!("Config written to {}", path.display());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_nvidia_mapping(cfg: &Config, source: &str) {
        let p = cfg
            .provider
            .iter()
            .find(|p| p.id == "nvidia")
            .unwrap_or_else(|| panic!("nvidia provider missing in {}", source));
        assert_eq!(p.provider_type, "http_openai_compatible", "{}", source);
        assert_eq!(p.mode, "http", "{}", source);
        assert_eq!(p.base_url.as_deref(), Some("https://integrate.api.nvidia.com/v1"));
        assert_eq!(p.chat_completions_path, "/chat/completions");
        assert_eq!(p.api_key_env.as_deref(), Some("NVIDIA_API_KEY"));
        assert_eq!(p.mapping_status, "verified");
        assert!(!p.enabled, "nvidia must stay disabled until a key is configured");
        assert!(!p.bridge, "HTTP providers must not spawn a CLI bridge");
    }

    #[test]
    fn repository_configs_parse_with_nvidia_provider() {
        let repo: Config = toml::from_str(include_str!("../agentgate.toml"))
            .expect("agentgate.toml must parse");
        assert_nvidia_mapping(&repo, "agentgate.toml");

        let example: Config = toml::from_str(include_str!("../agentgate.example.toml"))
            .expect("agentgate.example.toml must parse");
        assert_nvidia_mapping(&example, "agentgate.example.toml");

        let generated: Config = toml::from_str(default_config_content())
            .expect("generated default config must be valid TOML");
        assert_nvidia_mapping(&generated, "default_config_content()");
    }

    #[test]
    fn master_quota_failover_http_config_parses_and_defaults() {
        // Defaults: legacy worker degrade, default gateway model.
        let legacy: Config = toml::from_str(
            "[cluster]\nmode = \"master\"\n[cluster.master]\ncan_execute = false\n",
        )
        .expect("legacy master config must parse");
        assert_eq!(legacy.cluster.master.quota_failover_mode, "");
        assert_eq!(legacy.cluster.master.quota_failover_provider, None);
        assert_eq!(legacy.cluster.master.quota_failover_model, "9router/free-forever");

        // Explicit http mode (FIX-MASTER-HTTP-FAILOVER).
        let http: Config = toml::from_str(concat!(
            "[cluster]\nmode = \"master\"\n",
            "[cluster.master]\ncan_execute = false\n",
            "quota_failover_mode = \"http\"\n",
            "quota_failover_provider = \"9router\"\n",
            "quota_failover_model = \"9router/free-forever\"\n",
        ))
        .expect("http master config must parse");
        assert_eq!(http.cluster.master.quota_failover_mode, "http");
        assert_eq!(http.cluster.master.quota_failover_provider.as_deref(), Some("9router"));
        assert_eq!(http.cluster.master.quota_failover_model, "9router/free-forever");

        // Code defaults match.
        let d = MasterConfig::default();
        assert_eq!(d.quota_failover_mode, "");
        assert_eq!(d.quota_failover_model, "9router/free-forever");
    }

    #[test]
    fn generated_and_code_defaults_match_current_release() {
        let generated: Config = toml::from_str(default_config_content())
            .expect("generated default config must be valid TOML");

        // Token-saver budgets: proven deployment values (64 injected / 256 accepted).
        assert_eq!(generated.limits.max_inject, 64);
        assert_eq!(generated.limits.max_tools, 256);
        assert_eq!(generated.bridge.limits.max_inject, 64);
        assert_eq!(generated.bridge.limits.max_tools, 256);
        assert_eq!(generated.bridge.max_steps, 20);
        assert!(generated.bridge.passthrough_host_mcp);
        assert!(generated.bridge.emit_unregistered_tools);
        assert!(generated.bridge.allow_client_mcp);
        assert!(!generated.bridge.reroute_free_models); // 0.3.72: healthy free models stay pinned (ses_ resume)

        // Cluster skeleton ships standalone; quota cooldown default is 600s.
        assert_eq!(generated.cluster.mode, "standalone");
        assert_eq!(generated.cluster.max_active_sessions, 3);
        assert_eq!(generated.quota.cooldown_secs, 600);

        // Code defaults (configs without [limits]) must match the template.
        let d = LimitsConfig::default();
        assert_eq!(d.max_inject, 64);
        assert_eq!(d.max_tools, 256);

        // Opencode seed models: current free pool, no removed no-route models.
        let op = generated
            .provider
            .iter()
            .find(|p| p.id == "opencode")
            .expect("opencode provider missing in generated config");
        assert!(op.models.iter().any(|m| m == "opencode/muse-ember-1.1-free"));
        assert!(!op.models.iter().any(|m| m == "opencode/flint-40b-free"));
        assert!(!op.models.iter().any(|m| m == "opencode/tinsel-alpha-free"));
    }
}










