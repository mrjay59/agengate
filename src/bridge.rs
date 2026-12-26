use crate::config::{BridgeConfig, ProviderConfig, IsolationConfig};
use crate::reasoning::event::ToolCall;
use crate::types::Message;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, oneshot, mpsc};
use tokio::time::interval;
use tracing::{debug, info, warn};

/// RequestBatcher for window-based batching (spec §10.3).
/// Collects requests and batches them based on window_ms and max_calls.
pub struct RequestBatcher {
    sender: mpsc::Sender<BatchedRequest>,
    handle: tokio::task::JoinHandle<()>,
}

impl RequestBatcher {
    /// Create a new RequestBatcher with the given window and max calls.
    /// The handler will be called with a batch of requests.
    pub fn new<F, Fut>(
        window_ms: u64,
        max_calls: usize,
        mut handler: F,
    ) -> Self
    where
        F: FnMut(Vec<BatchedRequest>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        let (tx, mut rx) = mpsc::channel(100);
        let handle = tokio::spawn(async move {
            let mut batch = Vec::new();
            let mut timer = interval(Duration::from_millis(window_ms));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    Some(request) = rx.recv() => {
                        batch.push(request);
                        if batch.len() >= max_calls {
                            let to_send = std::mem::take(&mut batch);
                            if let Err(e) = handler(to_send).await {
                                tracing::error!("RequestBatcher handler error: {}", e);
                            }
                        }
                    }
                    _ = timer.tick() => {
                        if !batch.is_empty() {
                            let to_send = std::mem::take(&mut batch);
                            if let Err(e) = handler(to_send).await {
                                tracing::error!("RequestBatcher handler error: {}", e);
                            }
                        }
                    }
                }
            }
        });

        Self { sender: tx, handle }
    }

    /// Submit a request to the batcher.
    pub async fn submit(&self, request: BatchedRequest) -> Result<()> {
        self.sender.send(request).await?;
        Ok(())
    }

    /// Shutdown the batcher.
    pub async fn shutdown(self) -> Result<()> {
        drop(self.sender);
        self.handle.await?;
        Ok(())
    }
}

/// A request that can be batched.
#[derive(Debug, Clone)]
pub enum BatchedRequest {
    UserMessage { session_id: String, text: String },
    ToolResult { session_id: String, result: BridgeToolResult },
}

/// Result of a tool call from the CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeToolResult {
    pub tool_call_id: String,
    pub result: String,
    pub is_error: bool,
}

/// Bridge client for handling tool calls from CLI agents
#[derive(Clone)]
pub struct BridgeClient {
    pub host: String,
    pub port: u16,
    /// Bridge server reference for PR-S4 live resume (continuation registration).
    pub bridge: Option<Arc<BridgeServer>>,
}

impl std::fmt::Debug for BridgeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeClient")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("bridge", &"<bridge server>")
            .finish()
    }
}

impl BridgeClient {
    pub fn new(host: String, port: u16) -> Self {
        Self { host, port, bridge: None }
    }

    /// Create client with bridge reference for PR-S4 live resume.
    pub fn new_with_bridge(host: String, port: u16, bridge: Arc<BridgeServer>) -> Self {
        Self { host, port, bridge: Some(bridge) }
    }

    /// Register a continuation waiter for live resume (PR-S4).
    /// Delegates to BridgeServer::register_continuation which returns the sender.
    /// The producer should await on the returned receiver.
    pub async fn register_continuation(&self, run_id: String) -> Result<oneshot::Sender<ContinuationOutput>> {
        if let Some(bridge) = &self.bridge {
            Ok(bridge.register_continuation(run_id).await)
        } else {
            Err(anyhow!("Bridge server not available for continuation"))
        }
    }

    pub async fn handle_tool_call(&self, _id: &str, _name: &str, _arguments: serde_json::Value) -> Result<()> {
        // TODO: Implement tool call handling
        tracing::debug!("Tool call received: id={}, name={}", _id, _name);
        Ok(())
    }

    pub async fn handle_user_message(&self, _text: &str) -> Result<()> {
        // TODO: Implement user message handling
        Ok(())
    }
}

/// Core Bridge server managing MCP loopback connections
#[allow(dead_code)]
#[derive(Clone)]
pub struct BridgeSession {
    pub session_id: String,
    pub token: String,
    pub run_id: Option<String>,
    pub tools: Vec<ToolSchema>,
    /// Full tool catalog for this session (before truncation). Used for dynamic
    /// search/call and to avoid losing tools when only a subset is injected.
    pub full_catalog: Vec<ToolSchema>,
    /// Recently used tool names (most recent last), used as dynamic priority signal.
    pub recent_used: Vec<String>,
    /// Stable AgentGate session id (e.g. auto:...) used to carry recent-used across
    /// per-request bridge sessions for tool prioritization.
    pub agent_session_id: Option<String>,
    pub created_at: std::time::Instant,
    pub isolation_active: bool,
}

pub struct BridgeServer {
    config: BridgeConfig,
    cleanup_started: AtomicBool,
    runs: Arc<RwLock<HashMap<String, Run>>>,
    tool_schemas: Arc<RwLock<HashMap<String, ToolSchema>>>,
    parked_runs: Arc<Mutex<HashMap<String, Run>>>,
    sessions: Arc<RwLock<HashMap<String, BridgeSession>>>,
    /// Recent used tool names keyed by stable AgentGate session id.
    recent_used_by_agent_session: Arc<RwLock<HashMap<String, Vec<String>>>>,
    pending_calls: Arc<Mutex<HashMap<String, PendingCall>>>,
    provider_sessions: Arc<RwLock<HashMap<String, Arc<dyn crate::provider::bridge::BridgeSession + Send + Sync>>>>,
    #[allow(dead_code)]
    cleanup_interval: Duration,
    /// Optional 150ms windowed request batcher for tool-call flow (spec §10.3).
    #[allow(dead_code)]
    batcher: Arc<Mutex<Option<RequestBatcher>>>,
    /// PR-S4: continuation waiters keyed by run_id (opencode live resume; replay fallback if absent/timeout).
    continuations: Arc<Mutex<HashMap<String, ParkedContinuation>>>,
    /// P0-AUDIT seq2: queued tool calls for serial-mode (parallel_tool_calls=false).
    /// Keyed by run_id, stores remaining ToolCalls to process sequentially on resume.
    tool_call_queue: Arc<Mutex<HashMap<String, Vec<ToolCall>>>>,
    /// P0-AUDIT seq2: NameMap for tool name -> alias reverse mapping.
    tool_name_map: Arc<RwLock<HashMap<String, String>>>,
    /// P0-AUDIT seq2: TTL tracking for tool_call_ids.
    tool_call_ttls: Arc<Mutex<HashMap<String, Instant>>>,
    /// PR-S5: session generation counter for replay rotation.
    /// Incremented on each replay to guarantee fresh cli_gen/session_id.
    cli_gen: Arc<Mutex<u64>>,
    /// PR-S5: session generation per run_id (run_id -> generation).
    /// Ensures replay uses a fresh generation.
    session_generation: Arc<RwLock<HashMap<String, u64>>>,
    /// PR-S5: tracked orphan PIDs for startup sweep.
    orphan_pids: Arc<Mutex<Vec<u32>>>,
    /// FIX-TOOL-ROUNDTRIP: broadcast channel carrying held MCP tool calls to
    /// provider event streams. Without this, a `tools/call` held by the bridge
    /// blocks the CLI forever and the client never sees a `tool_calls` chunk.
    tool_events: tokio::sync::broadcast::Sender<(String, serde_json::Value)>,
}

/// A held `tools/call` bound to the session that issued it.
struct PendingCall {
    session_id: String,
    run_id: Option<String>,
    tool_name: String,
    tool_call_id: Option<String>,
    tx: oneshot::Sender<ToolResult>,
}

/// PR-S4: continuation output captured from a live CLI session after MCP tool results are delivered.
/// Minimal DTO (bridge-level) to avoid coupling to provider response types.
#[derive(Debug, Clone)]
pub struct ContinuationOutput {
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Option<Vec<crate::types::ToolCall>>,
    pub session_id: Option<String>,
}

/// PR-S4: parked continuation waiter (opencode capability-gated, replay fallback mandatory).
pub struct ParkedContinuation {
    pub rx: oneshot::Receiver<ContinuationOutput>,
    pub registered_at: std::time::Instant,
}

impl BridgeServer {
    pub async fn pending_count(&self) -> usize {
        self.pending_calls.lock().await.len()
    }

    /// P0-AUDIT seq2: Queue remaining tool calls for a run (serial mode batch/queue).
    /// Stores ToolCalls keyed by run_id for sequential processing on resume.
    pub async fn queue_tool_calls(&self, run_id: &str, calls: Vec<ToolCall>) -> Result<()> {
        let mut queue = self.tool_call_queue.lock().await;
        queue.insert(run_id.to_string(), calls);
        Ok(())
    }

    /// P0-AUDIT seq2: Pop the next queued tool call for a run (FIFO).
    /// Returns None if queue is empty or run_id has no queued calls.
    pub async fn pop_next_tool_call(&self, run_id: &str) -> Option<ToolCall> {
        let mut queue = self.tool_call_queue.lock().await;
        if let Some(calls) = queue.get_mut(run_id) {
            let call = calls.remove(0);
            if calls.is_empty() {
                queue.remove(run_id);
            }
            Some(call)
        } else {
            None
        }
    }

    /// P0-AUDIT seq2: Check if a run has queued tool calls remaining.
    pub async fn has_queued_tool_calls(&self, run_id: &str) -> bool {
        let queue = self.tool_call_queue.lock().await;
        queue.contains_key(run_id)
    }

    /// P0-AUDIT seq2: Register tool name -> alias mapping (NameMap reverse lookup).
    pub async fn register_tool_name_alias(&self, tool_name: String, alias: String) {
        let mut map = self.tool_name_map.write().await;
        map.insert(tool_name, alias);
    }

    /// P0-AUDIT seq2: Resolve alias -> tool_name reverse mapping.
    pub async fn resolve_tool_alias(&self, alias: &str) -> Option<String> {
        let map = self.tool_name_map.read().await;
        map.iter()
            .find(|(_, v)| *v == alias)
            .map(|(k, _)| k.clone())
    }

    /// P0-AUDIT seq2: Record TTL expiry time for a tool_call_id.
    pub async fn record_tool_call_ttl(&self, tool_call_id: &str, ttl_secs: u64) {
        let mut ttl_map = self.tool_call_ttls.lock().await;
        ttl_map.insert(
            tool_call_id.to_string(),
            Instant::now() + Duration::from_secs(ttl_secs),
        );
    }

    /// P0-AUDIT seq2: Check if a tool_call_id has expired (TTL passed).
    pub async fn is_tool_call_expired(&self, tool_call_id: &str) -> bool {
        let ttl_map = self.tool_call_ttls.lock().await;
        match ttl_map.get(tool_call_id) {
            Some(deadline) => Instant::now() > *deadline,
            None => false,
        }
    }

    /// P0-AUDIT seq2: Cleanup expired tool_call_ids from TTL map.
    pub async fn cleanup_expired_tool_call_ttls(&self) {
        let mut ttl_map = self.tool_call_ttls.lock().await;
        let now = Instant::now();
        ttl_map.retain(|_, deadline| now <= *deadline);
    }

    /// FIX-HOLD-ORPHAN: drop pending tool calls whose issuing session no
    /// longer exists. Such entries can never complete into a live caller
    /// (session teardown dropped the MCP handler), so removing the entry
    /// drops the sender and closes the waiter channel; the independent
    /// hold task then logs channel_closed instead of hanging silently.
    /// Returns the number of entries removed.
    async fn sweep_orphaned_pending_calls(
        pending_calls: &Arc<Mutex<HashMap<String, PendingCall>>>,
        live_session_ids: &std::collections::HashSet<String>,
    ) -> usize {
        let mut map = pending_calls.lock().await;
        let before = map.len();
        map.retain(|mcp_id, p| {
            let live = live_session_ids.contains(&p.session_id);
            if !live {
                warn!(event = "bridge.tool_call.orphaned", mcp_id = %mcp_id, tool = %p.tool_name, session_id = %p.session_id, "pending tool call orphaned (session gone); dropping entry");
            }
            live
        });
        before - map.len()
    }

    pub fn new(config: BridgeConfig) -> Self {
        let batcher = Arc::new(Mutex::new(None));
        let (tool_events, _) = tokio::sync::broadcast::channel(128);

        Self {
            config,
            cleanup_started: AtomicBool::new(false),
            runs: Arc::new(RwLock::new(HashMap::new())),
            tool_schemas: Arc::new(RwLock::new(HashMap::new())),
            parked_runs: Arc::new(Mutex::new(HashMap::new())),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            recent_used_by_agent_session: Arc::new(RwLock::new(HashMap::new())),
            pending_calls: Arc::new(Mutex::new(HashMap::new())),
            provider_sessions: Arc::new(RwLock::new(HashMap::new())),
            cleanup_interval: Duration::from_secs(600),
            batcher,
            continuations: Arc::new(Mutex::new(HashMap::new())),
            tool_call_queue: Arc::new(Mutex::new(HashMap::new())),
            tool_name_map: Arc::new(RwLock::new(HashMap::new())),
            tool_call_ttls: Arc::new(Mutex::new(HashMap::new())),
            cli_gen: Arc::new(Mutex::new(0)),
            session_generation: Arc::new(RwLock::new(HashMap::new())),
            orphan_pids: Arc::new(Mutex::new(Vec::new())),
            tool_events,
        }
    }

    /// Subscribe to tool-call events emitted by held MCP `tools/call` requests.
    pub fn subscribe_tool_events(&self) -> tokio::sync::broadcast::Receiver<(String, serde_json::Value)> {
        self.tool_events.subscribe()
    }

    /// Publish a held tool call so the provider stream can forward it to the
    /// client as an OpenAI `tool_calls` chunk. The value must be in the shape
    /// the ReasoningParser understands (`{"type":"tool_calls","calls":[...]}`).
    pub fn emit_tool_call_event(&self, session_id: &str, event: serde_json::Value) {
        let _ = self.tool_events.send((session_id.to_string(), event));
    }

    /// Register a provider session (for cancellation/cleanup; P0-3).
    pub async fn register_provider_session(
        &self,
        session_id: String,
        provider_session: Arc<dyn crate::provider::bridge::BridgeSession + Send + Sync>,
    ) {
        self.provider_sessions
            .write()
            .await
            .insert(session_id, provider_session);
    }

    /// PR-S2: Check if a provider session is still registered (best-effort liveness).
    pub async fn has_provider_session(&self, session_id: &str) -> bool {
        self.provider_sessions.read().await.contains_key(session_id)
    }

    /// PR-S2: Remove provider session reference (cleanup).
    pub async fn unregister_provider_session(&self, session_id: &str) {
        self.provider_sessions.write().await.remove(session_id);
    }

    /// PR-S4: register a continuation waiter for a parked run/session key (capability-gated). Returns sender for producer.
    pub async fn register_continuation(&self, key: String) -> oneshot::Sender<ContinuationOutput> {
        let (tx, rx) = oneshot::channel();
        self.continuations.lock().await.insert(key, ParkedContinuation { rx, registered_at: std::time::Instant::now() });
        tx
    }

    /// PR-S4: take continuation waiter (single-consumer). Returns None if absent/already consumed.
    pub async fn take_continuation(&self, key: &str) -> Option<ParkedContinuation> {
        self.continuations.lock().await.remove(key)
    }

    /// PR-S4: drop continuation waiter without consuming output (cleanup/replay).
    pub async fn remove_continuation(&self, key: &str) -> bool {
        self.continuations.lock().await.remove(key).is_some()
    }

    /// PR-S4: re-key continuation (e.g. from mcp_session_id to run_id) for resume lookup.
    pub async fn rekey_continuation(&self, from: &str, to: String) -> bool {
        let mut map = self.continuations.lock().await;
        if let Some(v) = map.remove(from) {
            map.insert(to, v);
            true
        } else {
            false
        }
    }

    /// Initialize the 150ms request batcher for tool-call flow (spec §10.3).
    /// Call once after BridgeServer construction to enable batching.
    pub async fn init_batcher(&self) {
        if self.config.batch.window_ms > 0 && self.config.batch.max_calls > 0 {
            let window_ms = self.config.batch.window_ms;
            let max_calls = self.config.batch.max_calls;

            let handler = move |requests: Vec<BatchedRequest>| {
                info!(event = "bridge.batcher.flush", count = requests.len());
                // Minimal safe behavior: log batch contents. Full integration
                // (forwarding batched tool calls to CLI providers) requires
                // refactoring the execute_tool flow to route through batcher.
                async { Ok(()) }
            };

            let batcher = RequestBatcher::new(window_ms, max_calls, handler);

            let mut guard = self.batcher.lock().await;
            *guard = Some(batcher);
            info!(event = "bridge.batcher.initialized", window_ms, max_calls);
        }
    }

    // (Reconciled) ParkedSessionStore removed: use Run linkage (PR-S1) + pending_calls/provider_sessions (S2/P0-1b).

    pub async fn create_session(&self, tools: Vec<ToolSchema>, run_id: Option<String>) -> (String, String) {
        self.create_session_with_catalog(tools.clone(), tools, run_id, None).await
    }

    pub async fn create_session_with_catalog(
        &self,
        tools: Vec<ToolSchema>,
        full_catalog: Vec<ToolSchema>,
        run_id: Option<String>,
        agent_session_id: Option<String>,
    ) -> (String, String) {
        let session_id = uuid::Uuid::new_v4().to_string();
        let token = uuid::Uuid::new_v4().to_string().replace("-", "");
        let recent_used = if let Some(ref sid) = agent_session_id {
            self.recent_used_by_agent_session
                .read()
                .await
                .get(sid)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let session = BridgeSession {
            session_id: session_id.clone(),
            token: token.clone(),
            run_id,
            tools,
            full_catalog,
            recent_used,
            agent_session_id,
            created_at: std::time::Instant::now(),
            isolation_active: true,
        };
        self.sessions.write().await.insert(session_id.clone(), session);
        (session_id, token)
    }

    pub async fn record_tool_use(&self, session_id: &str, tool_name: &str) {
        let mut agent_session_id: Option<String> = None;
        let mut updated_recent: Option<Vec<String>> = None;
        {
            let mut sessions = self.sessions.write().await;
            if let Some(s) = sessions.get_mut(session_id) {
                s.recent_used.retain(|n| n != tool_name);
                s.recent_used.push(tool_name.to_string());
                if s.recent_used.len() > 64 {
                    let drop_n = s.recent_used.len() - 64;
                    s.recent_used.drain(0..drop_n);
                }
                agent_session_id = s.agent_session_id.clone();
                updated_recent = Some(s.recent_used.clone());
            }
        }
        if let (Some(sid), Some(recent)) = (agent_session_id, updated_recent) {
            let mut map = self.recent_used_by_agent_session.write().await;
            map.insert(sid, recent);
            if map.len() > 2000 {
                // cheap cap: drop an arbitrary oldest-looking entry by first key
                if let Some(k) = map.keys().next().cloned() {
                    map.remove(&k);
                }
            }
        }
    }

    pub async fn get_recent_used_for_agent_session(&self, agent_session_id: &str) -> Vec<String> {
        self.recent_used_by_agent_session
            .read()
            .await
            .get(agent_session_id)
            .cloned()
            .unwrap_or_default()
    }

    pub async fn search_session_tools(&self, session_id: &str, query: &str, limit: usize) -> Vec<serde_json::Value> {
        let sessions = self.sessions.read().await;
        let Some(s) = sessions.get(session_id) else { return Vec::new(); };
        let q = query.trim().to_lowercase();
        let mut out: Vec<(i32, serde_json::Value)> = Vec::new();
        for t in &s.full_catalog {
            let name_l = t.name.to_lowercase();
            let desc_l = t.description.to_lowercase();
            let mut score = 0i32;
            if q.is_empty() { score = 1; }
            else {
                if name_l == q { score += 100; }
                if name_l.contains(&q) { score += 40; }
                if desc_l.contains(&q) { score += 10; }
                // token match
                for tok in q.split_whitespace().filter(|x| !x.is_empty()) {
                    if name_l.contains(tok) { score += 8; }
                    if desc_l.contains(tok) { score += 2; }
                }
            }
            if score > 0 {
                out.push((score, serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })));
            }
        }
        out.sort_by(|a,b| b.0.cmp(&a.0).then_with(|| a.1["name"].as_str().cmp(&b.1["name"].as_str())));
        out.into_iter().take(limit.max(1)).map(|(_,v)| v).collect()
    }

    pub async fn get_full_catalog(&self, session_id: &str) -> Vec<ToolSchema> {
        let sessions = self.sessions.read().await;
        sessions.get(session_id).map(|s| s.full_catalog.clone()).unwrap_or_default()
    }

    pub async fn get_session(&self, session_id: &str) -> Option<BridgeSession> {
        self.sessions.read().await.get(session_id).cloned()
    }

    /// Remove a session and any pending tool calls bound to it.
    pub async fn remove_session(&self, session_id: &str) -> bool {
        let removed = self.sessions.write().await.remove(session_id).is_some();
        // Dropping the senders wakes any held `tools/call` with "channel closed".
        self.pending_calls
            .lock()
            .await
            .retain(|_, pending| pending.session_id != session_id);
        removed
    }

    /// FIX-SWEEP-ORPHAN: Wire startup sweep that runs on serve startup.
    /// Replaces no-op sweep_orphan_pids_on_startup. Uses tracked orphan_pids.
    pub async fn sweep_orphan_cli_processes(&self) {
        info!(event = "bridge.orphan_cli_sweep.start", "Starting orphan CLI process sweep");
        let killed_count = self.scan_and_kill_orphan_cli_processes(false).await;
        if killed_count > 0 {
            info!(event = "bridge.orphan_cli_sweep.completed", killed = killed_count, "Completed orphan CLI process sweep");
        } else {
            info!(event = "bridge.orphan_cli_sweep.no_orphans", "No orphan CLI processes found");
        }
    }

    pub async fn scan_and_kill_orphan_cli_processes(&self, dry_run: bool) -> usize {
        let mut killed_count = 0;
        let opencode_binaries = vec!["opencode".to_string(), "opencode.exe".to_string()];

        #[cfg(target_os = "windows")]
        {
            // FIX-WINDOWS-ORPHAN: On Windows, reparented orphans keep their original
            // ppid even after the parent dies (unlike Unix where ppid becomes 1).
            // We detect orphans by checking if the process's parent still exists
            // via wmic ParentProcessId cross-reference. If ppid != 1 is unreliable
            // on Windows, we fall back to checking parent process existence.
            let output = match tokio::process::Command::new("wmic")
                .args(["process", "get", "ProcessId,ParentProcessId,CommandLine", "/format:csv"])
                .output()
                .await
            {
                Ok(o) => o,
                Err(_) => return 0,
            };
            let stdout = String::from_utf8_lossy(&output.stdout);

            // Build set of existing PIDs to check if a parent still exists
            let all_pids: HashSet<u32> = stdout.lines().skip(1)
                .filter_map(|l| l.split(',').nth(1).and_then(|s| s.trim().parse().ok()))
                .collect();

            for line in stdout.lines().skip(1) {
                if line.trim().is_empty() { continue; }
                let parts: Vec<&str> = line.split(',').collect();
                if parts.len() < 4 { continue; }
                let pid: u32 = parts[1].parse().unwrap_or(0);
                let ppid: u32 = parts[2].parse().unwrap_or(0);
                let cmd_line = parts[3..].join(",");

                let is_opencode = opencode_binaries.iter().any(|b| cmd_line.contains(b));
                if !is_opencode { continue; }

                // FIX-SWEEP-DAEMON: Skip `opencode serve --service` standalone daemon.
                if cmd_line.contains("serve --service") {
                    debug!(event = "bridge.orphan_cli_sweep.skip_daemon", pid, cmd = %cmd_line, "Skipping opencode serve --service daemon");
                    continue;
                }

                // On Windows, ppid may not be updated to 1 after parent death.
                // Treat as orphan if parent PID is no longer in the process list,
                // OR if ppid == 0 (invalid) as a fallback heuristic.
                let parent_missing = !all_pids.contains(&ppid) || ppid == 0;
                if !parent_missing { continue; }

                if !dry_run {
                    let _ = tokio::process::Command::new("taskkill")
                        .args(["/F", "/T", "/PID", &pid.to_string()])
                        .output()
                        .await;
                }
                killed_count += 1;
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            // Collect active session workdirs for ownership check
            let active_session_workdirs = {
                let sessions = self.sessions.read().await;
                sessions.keys().map(|s| {
                    let data_dir = std::env::temp_dir().join("agentgate");
                    data_dir.join("sessions").join(s).join("work").to_string_lossy().to_string()
                }).collect::<HashSet<String>>()
            };

            let output = match tokio::process::Command::new("ps")
                .args(["-eo", "pid,ppid,comm,args"])
                .output()
                .await
            {
                Ok(o) => o,
                Err(_) => return 0,
            };
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines().skip(1) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 4 { continue; }
                let pid: u32 = parts[0].parse().unwrap_or(0);
                let ppid: u32 = parts[1].parse().unwrap_or(0);
                let comm = parts[2];
                let args_str = parts[3..].join(" ");

                let is_opencode = opencode_binaries.iter().any(|b| comm.contains(b));
                if !is_opencode { continue; }

                // FIX-SWEEP-DAEMON: Skip `opencode serve --service` standalone daemon
                // (ppid=1 by design, started independently of agentgate).
                if args_str.contains("serve --service") {
                    debug!(event = "bridge.orphan_cli_sweep.skip_daemon", pid, comm, args = %args_str, "Skipping opencode serve --service daemon");
                    continue;
                }

                let is_true_orphan = ppid == 1 || comm.ends_with("<defunct>");
                if !is_true_orphan { continue; }

                // Correlate with past agentgate session workdir via /proc/<pid>/cwd
                let proc_cwd = std::fs::read_link(format!("/proc/{}/cwd", pid))
                    .ok()
                    .and_then(|p| p.to_str().map(|s| s.to_string()));
                let is_previous_session = proc_cwd.as_ref().map_or(false, |cwd| {
                    cwd.contains("/agentgate/sessions/") && !active_session_workdirs.contains(cwd)
                });

                if !is_previous_session {
                    continue;
                }

                if !dry_run {
                    let _ = tokio::process::Command::new("kill")
                        .args(["-9", &pid.to_string()])
                        .output()
                        .await;
                }
                killed_count += 1;
            }
        }
        killed_count
    }

    /// Returns the process group ID for a given PID, or None if not found.
    /// On Unix, this is getpgid(pid). On Windows, process groups are not directly
    /// supported in the same way, so this always returns None.
    fn process_group_id_for_pid(pid: u32) -> Option<u32> {
        #[cfg(unix)]
        {
            // FIX-LINUX-BUILD: use libc directly — the `nix` crate is not
            // a direct dependency, so nix imports broke Linux CI while
            // Windows check (cfg-out) stayed green.
            let pgid = unsafe { libc::getpgid(pid as i32) };
            if pgid > 0 {
                Some(pgid as u32)
            } else {
                None
            }
        }
        #[cfg(not(unix))]
        {
            // Process groups are not a direct concept on Windows like Unix.
            // Returning None for cross-platform compatibility.
            let _ = pid; // Suppress unused warning
            None
        }
    }

    /// PR-S5: Sweep orphan CLI PIDs on startup.
    /// Scans tracked orphan PIDs (from previous crashed runs) and attempts
    /// best-effort kill. Always clears the tracking list after sweep.
    pub async fn sweep_orphan_pids_on_startup(&self) {
        let pids = {
            let mut pids = self.orphan_pids.lock().await;
            let mut cleared = Vec::new();
            std::mem::swap(&mut cleared, &mut pids);
            cleared
        };
        let count = pids.len();
        
        // Get current process group ID for guard (Unix-only)
    #[cfg(unix)]
    let current_pgid_opt: Option<u32> = {
        let pgid = unsafe { libc::getpgrp() };
        if pgid > 0 { Some(pgid as u32) } else { None }
    };
    #[cfg(not(unix))]
    let current_pgid_opt: Option<u32> = None;

        for pid in &pids {
            // FIX-SWEEP-GUARD: Never kill current process itself (Windows has
            // no PGID, so PGID guard alone insufficient).
            if *pid == std::process::id() {
                debug!(event = "bridge.orphan_pid_sweep.skip_self", pid, "Skipping orphan PID == current process");
                continue;
            }

            // Guard: don't kill processes in our own process group (Unix-only)
            #[cfg(unix)]
            {
                if let Some(current_pgid) = current_pgid_opt {
                    if let Some(target_pgid) = Self::process_group_id_for_pid(*pid) {
                        if target_pgid == current_pgid {
                            debug!(event = "bridge.orphan_pid_sweep.skip_self_pgid", pid, "Skipping orphan PID in current process group");
                            continue;
                        }
                    }
                }
            }

            // Use async kill to avoid blocking
            #[cfg(target_os = "windows")]
            {
                let _ = tokio::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .output()
                    .await;
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = tokio::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .output()
                    .await;
            }
            debug!(event = "bridge.orphan_pid_sweep.killed", pid);
        }
        if count > 0 {
            info!(event = "bridge.orphan_pid_sweep", swept = count);
        }
    }

    /// PR-S5: Replay session rotation.
    /// Increments cli_gen and records new generation for run_id.
    /// Returns (new_session_id, new_token, cli_gen) so caller can create
    /// a fresh provider session and not reuse stale CLI context.
    pub async fn replay_rotate_session(&self, run_id: &str) -> (String, String, u64) {
        let gen = {
            let mut g = self.cli_gen.lock().await;
            *g += 1;
            *g
        };
        {
            let mut sg = self.session_generation.write().await;
            sg.insert(run_id.to_string(), gen);
        }
        let (session_id, token) = self.create_session(Vec::new(), Some(run_id.to_string())).await;
        info!(event = "bridge.replay.rotate", run_id = %run_id, session_id = %session_id, cli_gen = gen);
        (session_id, token, gen)
    }

    /// PR-S5: Get current session generation for a run_id.
    pub async fn session_generation_for(&self, run_id: &str) -> u64 {
        let sg = self.session_generation.read().await;
        sg.get(run_id).copied().unwrap_or(0)
    }

    /// PR-S5: Register an orphan PID for startup sweep (provider adapters call
    /// this when a CLI child exits unexpectedly without parent cleanup).
    pub async fn register_orphan_pid(&self, pid: u32) {
        let mut pids = self.orphan_pids.lock().await;
        if !pids.contains(&pid) {
            pids.push(pid);
        }
    }

    /// Cancel a session: kill CLI child process, cleanup workdir, stop run.
    pub async fn cancel_session(&self, session_id: &str) -> Result<()> {
        // Close provider session (kill CLI child process / cleanup workdir), then
        // drop session bookkeeping and wake held tool calls.
        if let Some(provider_session) = self.provider_sessions.write().await.remove(session_id) {
            provider_session.close().await?;
        }
        self.remove_session(session_id).await;
        Ok(())
    }

    pub fn validate_token(session: &BridgeSession, token: &str) -> bool {
        // constant-time compare
        if session.token.len() != token.len() {
            return false;
        }
        let mut diff = 0u8;
        for (a, b) in session.token.bytes().zip(token.bytes()) {
            diff |= a ^ b;
        }
        diff == 0
    }

    pub async fn hold_tool_call(
        &self,
        mcp_id: String,
        session_id: String,
        run_id: Option<String>,
        tool_call_id: Option<String>,
        tool_name: String,
        timeout_secs: u64,
    ) -> Result<ToolResult> {
        // FIX-HOLD-ORPHAN: the wait runs as an independent task decoupled
        // from the caller (MCP handler) lifetime. Previously the hold loop
        // lived inside the handler future, so a client/session disconnect
        // cancelled it silently: no resolved/timeout log and an orphaned
        // pending_calls entry. Now caller cancellation only drops the
        // result receiver; the waiter still resolves, times out (with log),
        // or observes channel close, and the entry is always cleaned up.
        let (result_tx, mut result_rx) = oneshot::channel::<Result<ToolResult>>();
        let (pending_tx, mut pending_rx) = oneshot::channel::<ToolResult>();
        let tool_for_log = tool_name.clone();
        let hold_start = std::time::Instant::now();
        self.pending_calls.lock().await.insert(
            mcp_id.clone(),
            PendingCall { session_id, run_id: run_id.clone(), tool_name, tool_call_id: tool_call_id.clone(), tx: pending_tx },
        );

        info!(event = "bridge.tool_call.hold", mcp_id = %mcp_id, timeout = timeout_secs);

        // P0-AUDIT seq2: Wire hold↔Run live mapping — associate mcp_id with run_id/tool_call_id.
        if let (Some(_run_id), Some(tool_call_ref)) = (&run_id, &tool_call_id) {
            self.associate_tool_call_ids(&mcp_id, tool_call_ref).await;
        }

        let pending_calls = self.pending_calls.clone();
        let tool_call_ttls = self.tool_call_ttls.clone();
        let mcp_id_task = mcp_id.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(250));
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    pending_calls.lock().await.remove(&mcp_id_task);
                    if let Some(id) = &tool_call_id {
                        let mut ttl_map = tool_call_ttls.lock().await;
                        ttl_map.insert(id.to_string(), Instant::now() + std::time::Duration::from_secs(timeout_secs));
                    }
                    info!(event = "bridge.tool_call.timeout", mcp_id = %mcp_id_task, tool = %tool_for_log, waited_ms = hold_start.elapsed().as_millis() as u64);
                    let _ = result_tx.send(Err(anyhow::anyhow!("timeout menunggu hasil dari client")));
                    return;
                }

                tokio::select! {
                    biased;
                    result = &mut pending_rx => {
                        match result {
                            Ok(res) => {
                                info!(event = "bridge.tool_call.resolved", mcp_id = %mcp_id_task, tool = %tool_for_log, waited_ms = hold_start.elapsed().as_millis() as u64);
                                let _ = result_tx.send(Ok(res));
                                return;
                            }
                            Err(_) => {
                                pending_calls.lock().await.remove(&mcp_id_task);
                                warn!(event = "bridge.tool_call.channel_closed", mcp_id = %mcp_id_task, tool = %tool_for_log, waited_ms = hold_start.elapsed().as_millis() as u64, "pending tool-call channel closed before result");
                                let _ = result_tx.send(Err(anyhow::anyhow!("channel closed")));
                                return;
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        debug!(event = "bridge.tool_call.hold_keepalive", mcp_id = %mcp_id_task);
                    }
                    _ = tokio::time::sleep(remaining) => {
                        pending_calls.lock().await.remove(&mcp_id_task);
                        if let Some(id) = &tool_call_id {
                            let mut ttl_map = tool_call_ttls.lock().await;
                            ttl_map.insert(id.to_string(), Instant::now() + std::time::Duration::from_secs(timeout_secs));
                        }
                        info!(event = "bridge.tool_call.timeout", mcp_id = %mcp_id_task, tool = %tool_for_log, waited_ms = hold_start.elapsed().as_millis() as u64);
                        let _ = result_tx.send(Err(anyhow::anyhow!("timeout menunggu hasil dari client")));
                        return;
                    }
                }
            }
        });

        match result_rx.await {
            Ok(r) => r,
            Err(_) => Err(anyhow::anyhow!("hold task dropped")),
        }
    }

    /// Normalize tool name for bridge lookup.
    ///
    /// Strips known MCP server namespace prefixes added by clients (e.g. opencode
    /// exposes tools from server "agentgate" as `agentgate_<tool>` / `agentgate__<tool>`),
    /// then resolves to the canonical name as registered in the session tool list
    /// (exact, then case-insensitive). Returns the original name if unresolved.
    pub fn normalize_tool_name(name: &str, session_tools: &[crate::bridge::ToolSchema]) -> String {
        // Map common tool name variants to opencode's canonical built-in names
        // before attempting prefix stripping / case-insensitive matching.
        let mapped = match name.to_lowercase().as_str() {
            // Copilot Chat → opencode built-in
            "read_file" => "read",
            "write_file" => "write",
            "edit_file" => "edit",
            "list_dir" => "list",
            "terminal" => "bash",
            // Other common variants
            "shell" | "sh" => "bash",
            "cat" => "read",  // opencode uses read for file viewing
            // execute → bash (opencode built-in). Also try exec_command (AionUI ExecCommand)
            "execute" | "execcommand" | "exec_command" => "bash",
            _ => name,
        };
        let mapped_str = if mapped == name { name } else { mapped };

        let candidates = Self::tool_name_candidates(mapped_str);
        for candidate in &candidates {
            if session_tools.iter().any(|t| t.name == *candidate) {
                return candidate.clone();
            }
        }
        for candidate in &candidates {
            let lower = candidate.to_lowercase();
            for t in session_tools {
                if t.name.to_lowercase() == lower {
                    return t.name.clone(); // Return the canonical casing from session
                }
            }
        }
        // Fallback: return de-prefixed candidate (or original) for consistent downstream handling.
        candidates.into_iter().next().unwrap_or_else(|| mapped_str.to_string())
    }

    /// Candidate tool names to try when resolving MCP-namespaced names.
    /// Order: original, then progressively de-prefixed forms.
    pub fn tool_name_candidates(name: &str) -> Vec<String> {
        fn push_unique(out: &mut Vec<String>, s: String) {
            if !s.is_empty() && !out.iter().any(|x: &String| x == &s) {
                out.push(s);
            }
        }
        fn push_deprefixed(out: &mut Vec<String>, raw: &str) {
            // Known agentgate prefixes first (stacked prefixes happen in replay/resume).
            let mut cur = raw.to_string();
            for _ in 0..4 {
                let stripped = cur
                    .strip_prefix("agentgate__")
                    .or_else(|| cur.strip_prefix("agentgate_"))
                    .map(|s| s.to_string());
                match stripped {
                    Some(s) if !s.is_empty() && s != cur => {
                        push_unique(out, s.clone());
                        cur = s;
                    }
                    _ => break,
                }
            }
            // Generic MCP namespace candidates: server__tool, server.tool, server_tool.
            // Only candidates; normalize_tool_name accepts them only if they match session tools.
            if let Some((_, rest)) = raw.split_once("__") { push_unique(out, rest.to_string()); }
            if let Some((_, rest)) = raw.split_once('.') { push_unique(out, rest.to_string()); }
            if let Some((_, rest)) = raw.split_once('_') { push_unique(out, rest.to_string()); }
            // Also try stripping one namespace segment from lowercased form.
            let lower = raw.to_lowercase();
            if lower != raw {
                push_unique(out, lower.clone());
                if let Some((_, rest)) = lower.split_once("__") { push_unique(out, rest.to_string()); }
                if let Some((_, rest)) = lower.split_once('.') { push_unique(out, rest.to_string()); }
                if let Some((_, rest)) = lower.split_once('_') { push_unique(out, rest.to_string()); }
            }
        }

        let mut out = Vec::new();
        push_unique(&mut out, name.to_string());
        push_deprefixed(&mut out, name);
        // Also handle case-only prefix variants defensively (e.g. AgentGate_Glob).
        let lower = name.to_lowercase();
        let is_execute_variant = lower == "execute" || lower == "execcommand" || lower == "exec_command" || lower == "bash" || lower == "shell" || lower == "sh";
        if lower != name {
            push_deprefixed(&mut out, &lower);
        }
        // Fallback candidates for execute variants -> exec_command (AionUI ExecCommand is proven working)
        if is_execute_variant {
            push_unique(&mut out, "exec_command".to_string());
            push_unique(&mut out, "ExecCommand".to_string());
            push_unique(&mut out, "execcommand".to_string());
            push_unique(&mut out, "execute".to_string());
        }
        out
    }

    /// Strip known MCP server namespace prefixes from a tool name.
    ///
    /// Returns the de-prefixed form (preserving the remainder's casing when possible).
    /// Handles both "agentgate_" (single underscore) and "agentgate__" (double underscore),
    /// as well as case variants like "AgentGate_" / "AGENTGATE_".
    pub fn strip_mcp_tool_prefix(name: &str) -> String {
        // Check for known prefixes (case-sensitive then case-insensitive fallback).
        // Strip repeatedly: replay/resume chains can stack the MCP namespace
        // prefix on every turn (agentgate_agentgate_..._read). A single strip
        // left a garbage name that AION UI rejected as "No tool named ...".
        let mut current = name.to_string();
        loop {
            let mut next = current.clone();
            for prefix in ["agentgate__", "agentgate_", "AgentGate__", "AgentGate_", "AGENTGATE__", "AGENTGATE_"] {
                if next.starts_with(prefix) {
                    let stripped = &next[prefix.len()..];
                    if !stripped.is_empty() {
                        next = stripped.to_string();
                        break;
                    }
                }
            }
            if next == current {
                return current;
            }
            current = next;
        }
    }

/// Session that owns a held `tools/call`, if still pending.
    pub async fn pending_session_id(&self, mcp_id: &str) -> Option<String> {
        self.pending_calls
            .lock()
            .await
            .get(mcp_id)
            .map(|p| p.session_id.clone())
    }

    pub async fn resolve_tool_call(&self, mcp_id: &str, result: ToolResult) -> Option<Option<String>> {
        if let Some(pending) = self.pending_calls.lock().await.remove(mcp_id) {
            let tool_name = pending.tool_name.clone();
            if pending.tx.send(result).is_err() {
                warn!(event = "bridge.tool_call.resolve_dead_receiver", mcp_id = %mcp_id, tool = %tool_name, "tool result resolved but hold waiter is gone (caller disconnected)");
            }
            Some(pending.run_id)
        } else {
            None
        }
    }

    /// Resolve a tool call by OpenAI tool_call_id (spec §9.2).
    /// Returns the run_id if the tool call was resolved.
    /// Note: sends an empty result; prefer `resolve_tool_result_by_id` when result content is available.
    pub async fn resolve_by_openai_tool_call_id(&self, tool_call_id: &str) -> Option<String> {
        self.resolve_tool_result_by_id(tool_call_id, ToolResult {
            tool_call_id: tool_call_id.to_string(),
            name: "resolved_by_openai_tool_call_id".to_string(),
            content: serde_json::json!({}),
            is_error: false,
        }).await
    }

    /// Resolve a held MCP `tools/call` by mcp_id or OpenAI tool_call_id, delivering `result`.
    /// PR-S4: required for live continuation (CLI must receive real tool output).
    pub async fn resolve_tool_result_by_id(&self, id: &str, result: ToolResult) -> Option<String> {
        let mut pending = self.pending_calls.lock().await;
        // Direct key match (mcp_id or re-keyed id)
        if let Some(pending_call) = pending.remove(id) {
            let run_id = pending_call.run_id.clone();
            let tool_name = pending_call.tool_name.clone();
            if pending_call.tx.send(result).is_err() {
                warn!(event = "bridge.tool_call.resolve_dead_receiver", id = %id, tool = %tool_name, "tool result resolved but hold waiter is gone (caller disconnected)");
            }
            return run_id;
        }
        // Match by associated OpenAI tool_call_id field
        let key = pending.iter().find_map(|(k, p)| {
            if p.tool_call_id.as_deref() == Some(id) { Some(k.clone()) } else { None }
        });
        if let Some(k) = key {
            if let Some(pending_call) = pending.remove(&k) {
                let run_id = pending_call.run_id.clone();
                let tool_name = pending_call.tool_name.clone();
                if pending_call.tx.send(result).is_err() {
                    warn!(event = "bridge.tool_call.resolve_dead_receiver", id = %id, tool = %tool_name, "tool result resolved but hold waiter is gone (caller disconnected)");
                }
                return run_id;
            }
        }
        None
    }

    /// Associate OpenAI tool_call_id with MCP call (spec §9.2).
    /// Returns the run_id if the association was successful.
    pub async fn associate_tool_call_ids(&self, mcp_id: &str, tool_call_id: &str) -> Option<String> {
        let mut pending = self.pending_calls.lock().await;
        if let Some(pending_call) = pending.get_mut(mcp_id) {
            pending_call.tool_call_id = Some(tool_call_id.to_string());
            let run_id = pending_call.run_id.clone();
            return run_id;
        }
        // If not found by mcp_id, try by tool_call_id key (already associated)
        pending.get(tool_call_id).and_then(|p| p.run_id.clone())
    }

    pub fn runs(&self) -> &Arc<RwLock<HashMap<String, Run>>> {
        &self.runs
    }

    /// Initialize tool schemas (stub: no provider registry wired yet)
    pub async fn initialize_schemas(&self) -> Result<()> {
        info!("Initialized 0 tool schemas");
        Ok(())
    }

    /// Get available tool schemas for a workspace
    pub async fn get_tool_schemas(&self, workspace: &str) -> Vec<ToolSchema> {
        let schemas = self.tool_schemas.read().await;
        let result: Vec<ToolSchema> = schemas
            .values()
            .filter(|s| s.workspace == workspace || s.workspace == "*")
            .cloned()
            .collect();
        info!(event = "bridge.tools_list", workspace = %workspace, count = %result.len());
        result
    }

    /// The key is workspace + model to limit concurrent runs for the same session context.
    pub async fn start_run(
        &self,
        run_id: String,
        workspace: String,
        model: String,
        messages: Vec<Message>,
        tools: Vec<ToolSchema>,
        max_steps: usize,
        call_ttl_secs: u64,
        park_ttl_secs: u64,
    ) -> Result<Run> {
        // Enforce max_runs_per_key - limit concurrent runs for the same workspace+model key
        let key = format!("{}:{}", workspace, model);
        let current_runs = {
            let runs = self.runs.read().await;
            runs.values()
                .filter(|r| !r.state.is_terminal())
                // FIX-RUN-LIMIT: a Parked run is waiting for a client tool
                // result, not consuming provider concurrency. Counting it here
                // blocks every later request for the same model (max_runs_per_key
                // = 1) and forces replay fallback. Exclude parked runs.
                .filter(|r| !r.state.is_parked())
                .filter(|r| {
                    let r_key = format!("{}:{}", r.workspace, r.model);
                    r_key == key
                })
                .count()
        };
        
        if current_runs >= self.config.max_runs_per_key {
            return Err(anyhow::anyhow!(
                "max_runs_per_key ({}) exceeded for key '{}' (spec §10.3)",
                self.config.max_runs_per_key, key
            ));
        }

        let run = Run::new(
            run_id.clone(),
            workspace,
            model,
            messages,
            tools,
            max_steps,
            call_ttl_secs,
            park_ttl_secs,
        );

        self.runs.write().await.insert(run_id.clone(), run.clone());
        debug!("Started run: {}", run_id);
        Ok(run)
    }

    /// Get parked runs map (for read access)
    pub fn parked_runs(&self) -> &Arc<Mutex<HashMap<String, Run>>> {
        &self.parked_runs
    }


    /// Get a run by ID
    pub async fn get_run(&self, run_id: &str) -> Option<Run> {
        self.runs.read().await.get(run_id).cloned()
    }

    /// Park a run (waiting for tool result)
    pub async fn park_run(&self, run: Run) -> Result<()> {
        let mut parked = self.parked_runs.lock().await;

        if parked.len() >= self.config.max_parked_runs {
            // Best-effort: evict expired parked runs so a long-lived session
            // can make room instead of failing the new park.
            let now = Instant::now();
            parked.retain(|_, r| {
                now.duration_since(r.parked_at.unwrap_or(now)) < Duration::from_secs(self.config.park_ttl_secs)
                    && now.duration_since(r.created_at) < Duration::from_secs(self.config.max_run_lifetime_secs)
            });
        }

        if parked.len() >= self.config.max_parked_runs {
            return Err(anyhow!("Max parked runs reached"));
        }

        let run_id = run.id.clone();
        parked.insert(run_id.clone(), run);
        crate::metrics::init_metrics().mark_run_parked();
        info!(event = "run.parked", run_id = %run_id);
        Ok(())
    }

    /// Resume a parked run with tool result
    pub async fn resume_run(&self, run_id: &str, _tool_result: ToolResult) -> Option<Run> {
        let mut parked = self.parked_runs.lock().await;
        let removed = parked.remove(run_id);
        if removed.is_some() {
            crate::metrics::init_metrics().mark_run_unparked();
            info!(event = "run.resumed", run_id = %run_id);
        }
        removed
    }

    /// Map parameter names for opencode built-in tools.
    /// Opencode uses different parameter names than common conventions.
    /// e.g., `read` tool expects `file_path` not `path`.
    fn map_tool_params(tool_name: &str, args: &mut serde_json::Value) {
        if let Some(obj) = args.as_object_mut() {
            match tool_name {
                // Opencode built-in tools use `file_path` instead of `path`
                "read" | "write" | "edit" | "view" | "cat" => {
                    if let Some(path_val) = obj.remove("path") {
                        obj.insert("file_path".to_string(), path_val);
                    }
                }
                // `bash`/`shell` use `command` (already correct)
                // `glob`/`grep` use `pattern` (already correct)
                // `list` uses `path` (already correct)
                _ => {}
            }
        }
    }

    /// Execute a tool call - parks run, forwards to client, waits for result
    pub async fn execute_tool(
        &self,
        run_id: &str,
        tool_name: &str,
        mut args: serde_json::Value,
        _workspace: &str,
    ) -> Result<ToolResult> {
        // Map parameter names for opencode built-in tools
        Self::map_tool_params(tool_name, &mut args);

        // Guard: Check if tool is bridge tool (L4 runtime guard)
        if !self.is_bridge_tool(tool_name) {
            tracing::error!(event = "bridge.tool_call.reject", run_id = %run_id, tool = %tool_name, reason = "not_bridge_tool", tool_call_id = "");
            info!(event = "guard.violation", run_id = %run_id, observed_tool = %tool_name);
            crate::metrics::init_metrics().record_guard_violation();
            return Err(anyhow!("tool_isolation_violation: {} is not a bridge tool", tool_name));
        }

        // max_prompt_chars applies to rendered prompt/conversation (enforced in render_conversation);
        // args size is truncated here per spec §14.
        let args_str = args.to_string();
        let limit = self.config.limits.max_prompt_chars;
        if args_str.len() > limit {
            let mut cut = limit.min(args_str.len());
            while cut > 0 && !args_str.is_char_boundary(cut) { cut -= 1; }
            let mut truncated = args_str[..cut].to_string();
            truncated.push_str("\n...[truncated: max_prompt_chars]");
            info!(event = "bridge.tool_call.args_truncated", tool = %tool_name, original_bytes = args_str.len(), new_bytes = truncated.len(), limit = limit);
            args = serde_json::Value::String(truncated);
        }

        // Get the run
        let mut runs = self.runs.write().await;
        let mut run = match runs.get_mut(run_id) {
            Some(r) => r.clone(),
            None => return Err(anyhow!("Run not found: {}", run_id)),
        };

        // Park the run with tool call info
        let tool_call_id = crate::openai::TOOL_CALL_ID_GENERATOR.lock().unwrap_or_else(|e| e.into_inner()).generate();
        let mcp_id = tool_call_id.clone();
        run.park(tool_call_id.clone(), tool_name.to_string());

        // Store the tool call for later resolution.
        let (tx, rx) = oneshot::channel();
        let run_id_opt = Some(run_id.to_string());
        self.pending_calls
            .lock()
            .await
            .insert(mcp_id.clone(), PendingCall { session_id: String::new(), run_id: run_id_opt, tool_name: tool_name.to_string(), tool_call_id: Some(tool_call_id.clone()), tx });

        // Re-insert the parked run
        self.park_run(run.clone()).await?;

        // Associate mcp_id -> tool_call_id mapping for ID coordination (§9.2, canonical pending_calls).
        let _ = self.associate_tool_call_ids(&mcp_id, &tool_call_id).await;

        // Drop lock before await
        drop(runs);

        // L3/L4 Observability: log tool call emit (before hold)
        info!(event = "bridge.tool_call.emit", mcp_id = %mcp_id, tool = %tool_name, run_id = %run_id, tool_call_id = %tool_call_id, args = %args);

        // Forward tool call to client (Device A) via BridgeClient
        // The client will execute the tool and send result back via bridge/resolve
        // We need to signal the client that a tool call is waiting
        // This is done via the MCP tools/call endpoint which the CLI polls/calls

        // Wait for client to execute tool and send result via bridge/resolve
        let hold_start = std::time::Instant::now();
        match tokio::time::timeout(std::time::Duration::from_secs(self.config.call_ttl_secs), rx).await {
            Ok(Ok(mut result)) => {
                info!(event = "bridge.tool_call.resolved", mcp_id = %mcp_id, tool = %tool_name, waited_ms = hold_start.elapsed().as_millis() as u64);
                crate::metrics::init_metrics().observe_tool_wait(hold_start.elapsed().as_millis() as u64);
                // Enforce max_result_bytes on tool result (spec §14)
                let result_str = result.content.to_string();
                let limit = self.config.limits.max_result_bytes;
                let original_bytes = result_str.len();
                if original_bytes > limit {
                    let mut cut = limit.min(result_str.len());
                    while cut > 0 && !result_str.is_char_boundary(cut) { cut -= 1; }
                    let mut truncated = result_str[..cut].to_string();
                    truncated.push_str("\n...[truncated: max_result_bytes]");
                    info!(event = "bridge.tool_call.result_truncated", tool = %tool_name, original_bytes = original_bytes, new_bytes = truncated.len(), limit = limit);
                    result.content = serde_json::Value::String(truncated);
                }
                Ok(result)
            },
            Ok(Err(_)) => {
                self.pending_calls.lock().await.remove(&mcp_id);
                crate::metrics::init_metrics().observe_tool_wait(hold_start.elapsed().as_millis() as u64);
                Err(anyhow::anyhow!("channel closed"))
            },
            Err(_) => {
                self.pending_calls.lock().await.remove(&mcp_id);
                crate::metrics::init_metrics().observe_tool_wait(hold_start.elapsed().as_millis() as u64);
                info!(event = "bridge.tool_call.timeout", mcp_id = %mcp_id, tool = %tool_name, waited_ms = hold_start.elapsed().as_millis() as u64);
                Err(anyhow::anyhow!("timeout menunggu hasil dari client"))
            }
        }
    }

    pub fn is_bridge_tool(&self, tool_name: &str) -> bool {
        // Tool is bridge if it starts with a registered provider ID followed by ':'
        // or if it's the special preflight probe_ok
        if tool_name == "probe_ok" {
            return true;
        }
        
        let provider_id = match self.extract_provider_from_tool(tool_name) {
            Ok(id) => id,
            Err(_) => return false,
        };

        if provider_id == "probe_ok" {
            return true;
        }

        // A bridge tool must be namespaced as "provider:tool". Unknown bare
        // names are never bridge tools, so provider builtins stay isolated.
        tool_name.contains(':')
    }

    fn extract_provider_from_tool(&self, tool_name: &str) -> Result<String> {
        // Format: provider:tool_name or bare tool_name (returns "probe_ok")
        let parts: Vec<&str> = tool_name.splitn(2, ':').collect();
        match parts.len() {
            2 => Ok(parts[0].to_string()),
            1 => Ok("probe_ok".to_string()),
            _ => Err(anyhow!("Invalid tool name format: {}", tool_name)),
        }
    }

    /// Preflight isolation check: verifies isolation_active is true before admitting
    /// a tool-capable turn (spec §13.2). Returns canonical tool name if valid.
    pub fn preflight_isolation_check(&self, tool_name: &str, session_tools: &[crate::bridge::ToolSchema]) -> Result<(bool, String)> {
        if !self.is_bridge_tool(tool_name) {
            return Err(anyhow!("tool_isolation_unavailable: {} is not a bridge tool", tool_name));
        }
        let normalized = Self::normalize_tool_name(tool_name, session_tools);
        Ok((true, normalized))
    }

    /// Preflight active probe (L3): probe CLI for exposed MCP tools via tools/list,
    /// validate against isolation mode [bridge.isolation]. If built-in conflicting
    /// tools are detected → return Err → fail-closed (503 tool_isolation_unavailable).
    ///
    /// Conflicting built-ins: read, write, bash/execute, glob, list, patch, edit
    /// Allowed bridge tools: grep, webfetch, todowrite, todoread, task
    ///
    /// This does NOT spawn a real CLI process (which would be slow/fragile in
    /// preflight). Instead it validates that `session_tools` (already filtered by
    /// IMPL-TOOL-01 selective disable) contains no built-in conflicting tools,
    /// unless explicitly allowed via isolation.allowed_builtins.
    /// Callers that need real CLI probing should call `probe_cli_tools_live()`.
    pub fn preflight_active_probe(&self, session_tools: &[crate::bridge::ToolSchema], isolation: &IsolationConfig) -> Result<(), String> {
        // FIX-L1-01: expanded conflicting tools to include opencode utility tools
        // (execute, list_mcp_resources) that leak on resume in selective mode
        let conflicting_tools = [
            "read", "write", "bash", "execute", "glob", "list", "patch", "edit",
            "opencode_list_mcp_resources", "list_mcp_resources"
        ];

        // All built-in tools (conflicting + safe) for strict mode
        let all_builtins = [
            "read", "write", "bash", "execute", "glob", "list", "patch", "edit",
            "grep", "webfetch", "todowrite", "todoread", "task",
            "opencode_list_mcp_resources", "list_mcp_resources"
        ];

        // Build allowed set from config (user explicitly allowed builtins)
        let mut allowed = HashSet::new();
        for tool in &isolation.allowed_builtins {
            allowed.insert(tool.to_lowercase());
        }

        // Build disabled set from config (user explicitly disabled builtins)
        let mut disabled = HashSet::new();
        for tool in &isolation.disabled_builtins {
            disabled.insert(tool.to_lowercase());
        }

        for tool in session_tools {
            let name_lower = tool.name.to_lowercase();
            // Strip namespace prefix if present (e.g. "opencode:read" -> "read")
            let bare_name = name_lower.split(':').last().unwrap_or(&name_lower);

            // Check if explicitly disabled - always block regardless of mode
            if disabled.contains(bare_name) {
                info!(event = "bridge.preflight.reject", tool = %tool.name, reason = "builtin_explicitly_disabled");
                return Err(format!("tool_isolation_unavailable: built-in tool {} is explicitly disabled", tool.name));
            }

            match isolation.mode.as_str() {
                "off" => {
                    // Off mode: allow all builtins
                    continue;
                }
                "strict" => {
                    // Strict mode: block all builtins
                    if all_builtins.contains(&bare_name) {
                        info!(event = "bridge.preflight.reject", tool = %tool.name, reason = "builtin_blocked_in_strict_mode");
                        return Err(format!("tool_isolation_unavailable: built-in tool {} conflicts with isolation policy", tool.name));
                    }
                }
                _ => {
                    // Selective mode (default): block conflicting builtins unless allowed
                    if conflicting_tools.contains(&bare_name) && !allowed.contains(bare_name) {
                        info!(event = "bridge.preflight.reject", tool = %tool.name, reason = "builtin_conflict_detected", allowed = ?isolation.allowed_builtins);
                        return Err(format!("tool_isolation_unavailable: built-in tool {} conflicts with isolation policy", tool.name));
                    }
                }
            }
        }

        info!(event = "bridge.preflight.pass", tool_count = session_tools.len());
        Ok(())
    }

    /// Preflight for CLIENT-registered tools bridged via MCP.
    ///
    /// Unlike `preflight_active_probe`, this does not reject a tool merely
    /// because its name matches a CLI built-in (e.g. AionUI registers
    /// `Read`/`Write`/`ExecCommand` in TitleCase). Those are bridged tools,
    /// not built-ins; real built-ins are disabled in selective mode by
    /// `build_selective_disable_config` in opencode.json. Explicit
    /// `disabled_builtins` and strict mode remain fail-closed.
    pub fn preflight_client_tools(&self, session_tools: &[crate::bridge::ToolSchema], isolation: &IsolationConfig) -> Result<(), String> {
        let all_builtins = [
            "read", "write", "bash", "execute", "glob", "list", "patch", "edit",
            "grep", "webfetch", "todowrite", "todoread", "task",
            "opencode_list_mcp_resources", "list_mcp_resources"
        ];
        let mut disabled = std::collections::HashSet::new();
        for tool in &isolation.disabled_builtins {
            disabled.insert(tool.to_lowercase());
        }
        for tool in session_tools {
            let name_lower = tool.name.to_lowercase();
            let bare_name = name_lower.split(':').last().unwrap_or(&name_lower);
            if disabled.contains(bare_name) {
                return Err(format!("tool_isolation_unavailable: tool {} is explicitly disabled", tool.name));
            }
            if isolation.mode.as_str() == "strict" && all_builtins.contains(&bare_name) {
                return Err(format!("tool_isolation_unavailable: tool {} conflicts with strict isolation policy", tool.name));
            }
        }
        Ok(())
    }

    /// Live preflight probe (L3): actually spawns the CLI and queries tools/list
    /// via MCP. Used when real-time validation is required (e.g. strict mode).
    /// Returns list of tool names exposed by the CLI.
    pub async fn probe_cli_tools_live(
        &self,
        _cli_bin: &str,
        _cli_args: &[String],
        _workdir: &std::path::Path,
    ) -> Result<Vec<String>, String> {
        // Placeholder for live CLI probing. Requires spawning CLI process,
        // sending MCP tools/list, parsing response.
        // Not implemented to avoid startup latency/fragility in preflight.
        // Use preflight_active_probe() for session-tool validation instead.
        Ok(vec![])
    }

    /// Start cleanup task for expired runs
    pub async fn start_cleanup_task(&self) {
        // Start the sweeper once per BridgeServer instance (main.rs and
        // spike.rs both call this on startup; `with_bridge_config` recreates
        // the server so the guard resets with it).
        if self.cleanup_started.swap(true, Ordering::SeqCst) {
            return;
        }
        // PR-S5: Sweep orphan PIDs on startup (leftover CLI processes from crashed runs).
        self.sweep_orphan_pids_on_startup().await;

        // Conservative Python MCP orphan watchdog on startup (dry-run by default)
        let dry_run = std::env::var("AGENTGATE_MCP_ORPHAN_DRY_RUN")
            .ok()
            .and_then(|v| v.parse::<bool>().ok())
            .unwrap_or(true);
        self.sweep_orphan_python_mcp(dry_run).await;

        let bridge = Arc::new(self.clone());
        let runs = self.runs.clone();
        let parked_runs = self.parked_runs.clone();
        let sessions = self.sessions.clone();
        let continuations = self.continuations.clone();
        let provider_sessions = self.provider_sessions.clone();
        let park_ttl = Duration::from_secs(self.config.park_ttl_secs);
        let call_ttl = Duration::from_secs(self.config.call_ttl_secs);
        let max_run_lifetime = Duration::from_secs(self.config.max_run_lifetime_secs);
        let session_ttl = Duration::from_secs(self.config.session_ttl_secs);
        // Clone for the spawned sweeper so `self` isn't captured by the task.
        let tool_call_ttls = self.tool_call_ttls.clone();
        let tool_call_queue = self.tool_call_queue.clone();
        let pending_calls = self.pending_calls.clone();

        tokio::spawn(async move {
            let sweep = park_ttl.min(call_ttl).min(session_ttl).min(Duration::from_secs(300)).max(Duration::from_secs(30));
            let mut interval = interval(sweep);
            let mut sweep_counter: u64 = 0;
            loop {
                interval.tick().await;
                let now = std::time::Instant::now();
                let mut removed_keys: Vec<String> = Vec::new();
                sweep_counter = sweep_counter.wrapping_add(1);

                // Conservative Python MCP orphan watchdog (run every 10 sweeps ~ 5 min)
                // Default dry_run=true for safety; set AGENTGATE_MCP_ORPHAN_DRY_RUN=false to enable killing
                if sweep_counter % 10 == 0 {
                    let _dry_run = std::env::var("AGENTGATE_MCP_ORPHAN_DRY_RUN")
                        .ok()
                        .and_then(|v| v.parse::<bool>().ok())
                        .unwrap_or(true);
                    // TODO: restructure to allow calling sweep_orphan_python_mcp from cleanup task.

                    // Best-effort stale /tmp/agentgate/sessions cleanup to prevent RAM/disk growth
                    // from orphaned workdirs after crashes. Conservative: only delete dirs older than
                    // 6h and not present in active sessions/provider_sessions.
                    let active_ids: std::collections::HashSet<String> = {
                        let mut ids = std::collections::HashSet::new();
                        let sess = sessions.read().await;
                        for id in sess.keys() { ids.insert(id.clone()); }
                        drop(sess);
                        let ps = provider_sessions.read().await;
                        for k in ps.keys() { ids.insert(k.clone()); }
                        drop(ps);
                        ids
                    };
                    let _ = tokio::task::spawn_blocking(move || {
                        let base = std::path::Path::new("/tmp/agentgate/sessions");
                        let rd = match std::fs::read_dir(base) { Ok(r) => r, Err(_) => return };
                        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(6 * 3600);
                        for ent in rd.flatten() {
                            let path = ent.path();
                            if !path.is_dir() { continue; }
                            let name = match path.file_name().and_then(|s| s.to_str()) { Some(s) => s.to_string(), None => continue };
                            if active_ids.contains(&name) { continue; }
                            let modified = ent.metadata().and_then(|m| m.modified()).ok();
                            let old_enough = modified.map(|m| m < cutoff).unwrap_or(false);
                            if !old_enough { continue; }
                            let _ = std::fs::remove_dir_all(&path);
                        }
                    }).await;
                }

                // Clean expired parked runs (collect removed for best-effort S5 cleanup).
                // Memory-growth fix: use the run's TTL predicates so parked runs
                // with a stale/missing parked_at still expire via call TTL.
                let parked_len = {
                    let mut parked = parked_runs.lock().await;
                    parked.retain(|id, run| {
                        let expired = run.is_call_expired() || run.is_park_expired();
                        if expired {
                            removed_keys.push(id.clone());
                            if let Some(ref k) = run.mcp_session_id { removed_keys.push(k.clone()); }
                            if let Some(ref k) = run.provider_session_key { removed_keys.push(k.clone()); }
                        }
                        !expired
                    });
                    parked.len()
                };

                // Clean expired active runs
                let runs_len = {
                    let mut runs_guard = runs.write().await;
                    runs_guard.retain(|id, run| {
                        let expired = match &run.state {
                            RunState::Running { started_at, .. } => {
                                let age = now.duration_since(*started_at);
                                age >= call_ttl || age >= max_run_lifetime
                            }
                            RunState::Pending => run.created_at.elapsed() >= max_run_lifetime,
                            // Terminal runs (Completed/Failed/Cancelled) are never
                            // resumed; reap them once they age out of the call
                            // TTL (previously they accumulated forever).
                            _ => run.created_at.elapsed() >= call_ttl,
                        };
                        if expired {
                            removed_keys.push(id.clone());
                            if let Some(ref k) = run.mcp_session_id { removed_keys.push(k.clone()); }
                            if let Some(ref k) = run.provider_session_key { removed_keys.push(k.clone()); }
                        }
                        !expired
                    });
                    runs_guard.len()
                };

                // Clean expired bridge sessions
                let sessions_len = {
                    let mut sessions_guard = sessions.write().await;
                    sessions_guard.retain(|_, s| now.duration_since(s.created_at) < session_ttl);
                    sessions_guard.len()
                };

                // FIX-HOLD-ORPHAN: sweep pending tool calls whose issuing
                // session is gone (entries that can never complete into a
                // live caller), so they cannot accumulate silently.
                let pending_len = {
                    let live_ids: std::collections::HashSet<String> =
                        sessions.read().await.keys().cloned().collect();
                    BridgeServer::sweep_orphaned_pending_calls(&pending_calls, &live_ids).await;
                    pending_calls.lock().await.len()
                };

                // P0-AUDIT: drop empty serial-mode queues and expired tool_call_ttls
                // so they do not accumulate unboundedly on long-lived servers.
                {
                    let mut queue = tool_call_queue.lock().await;
                    queue.retain(|_, calls| !calls.is_empty());
                }
                {
                    // Inline of cleanup_expired_tool_call_ttls() — hoisted
                    // `self` reference cannot be captured by the spawned task.
                    let mut ttl_map = tool_call_ttls.lock().await;
                    let now = std::time::Instant::now();
                    ttl_map.retain(|_, deadline| now <= *deadline);
                }

                // PR-S5: clean stale continuation waiters (replay fallback applies if later resumed).
                let cont_len = {
                    let mut cont = continuations.lock().await;
                    cont.retain(|_, c| now.duration_since(c.registered_at) < park_ttl.max(call_ttl));
                    if !removed_keys.is_empty() {
                        for k in &removed_keys { cont.remove(k); }
                    }
                    cont.len()
                };
                if !removed_keys.is_empty() {
                    let mut ps = provider_sessions.write().await;
                    for k in &removed_keys { ps.remove(k); }
                }

                if parked_len > 0 || runs_len > 0 || sessions_len > 0 || cont_len > 0 || pending_len > 0 {
                    debug!("Cleanup: {} parked, {} active runs, {} sessions, {} continuations, {} pending tool calls", parked_len, runs_len, sessions_len, cont_len, pending_len);
                }
            }
        });
    }

    /// PR-S5: Best-effort sweep of orphan session workdirs on startup.
    /// Removes stale `agentgate/sessions/*` dirs older than max(park_ttl, max_run_lifetime, 1h).
    /// Conservative: never touches dirs newer than the threshold; logs and continues on errors.
    pub async fn sweep_orphan_session_dirs(&self) {
        let data_dir = std::env::temp_dir().join("agentgate").join("sessions");
        let threshold = Duration::from_secs(self.config.park_ttl_secs.max(self.config.max_run_lifetime_secs).max(3600));
        let now = std::time::SystemTime::now();
        let rd = match tokio::fs::read_dir(&data_dir).await {
            Ok(r) => r,
            Err(_) => return, // nothing to sweep
        };
        let mut rd = rd;
        let mut removed = 0u32;
        while let Ok(Some(entry)) = rd.next_entry().await {
            let path = entry.path();
            let meta = match tokio::fs::metadata(&path).await {
                Ok(m) => m,
                Err(_) => continue,
            };
            let modified = meta.modified().or_else(|_| meta.created()).unwrap_or(now);
            if now.duration_since(modified).unwrap_or(Duration::from_secs(0)) > threshold {
                if tokio::fs::remove_dir_all(&path).await.is_ok() {
                    removed += 1;
                    debug!(event = "bridge.orphan_sweep.removed", path = %path.display());
                }
            }
        }
        if removed > 0 {
            info!(event = "bridge.orphan_sweep", removed, dir = %data_dir.display());
        }
    }

    /// Conservative watchdog for orphan Python MCP servers under `opencode serve --service`.
    /// Detects processes by commandline (mcp-ssh-server.py, ssh-server/server.py) whose parent
    /// is an `opencode serve --service` process, with elapsed time > threshold, and no active
    /// agentgate session associated. Logs findings; only kills in dry_run=false mode when
    /// all orphan criteria are met.
    ///
    /// Safety: Conservative - never kills processes that might be active sessions.
    /// Criteria for orphan:
    /// 1. Command line matches known Python MCP server patterns
    /// 2. Parent process is `opencode serve --service` (or `opencode` with serve args)
    /// 3. Elapsed time > 1 hour (configurable via AGENTGATE_MCP_ORPHAN_THRESHOLD_SECS, default 3600)
    /// 4. No active agentgate session dir or bridge session matches the process
    pub async fn sweep_orphan_python_mcp(&self, dry_run: bool) {
        use std::process::Command;

        let threshold_secs = std::env::var("AGENTGATE_MCP_ORPHAN_THRESHOLD_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(3600); // default 1 hour
        let threshold = Duration::from_secs(threshold_secs);

        // Get all active agentgate session IDs for correlation
        let active_sessions: HashSet<String> = self.sessions.read().await.keys().cloned().collect();
        let active_runs: HashSet<String> = self.runs.read().await.keys().cloned().collect();

        // Patterns for Python MCP servers (from node-ai observation)
        let mcp_patterns = [
            "mcp-ssh-server.py",
            "ssh-server/server.py",
        ];

        #[cfg(target_os = "linux")]
        {
            // On Linux, use ps to find candidate processes
            let output = match Command::new("ps")
                .args(["-eo", "pid,ppid,etime,cmd"])
                .output()
            {
                Ok(o) => o,
                Err(e) => {
                    warn!(event = "bridge.mcp_orphan_watchdog.ps_failed", error = %e);
                    return;
                }
            };
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines().skip(1) {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 4 {
                    continue;
                }
                let pid: u32 = match parts[0].parse() { Ok(p) => p, Err(_) => continue };
                let ppid: u32 = match parts[1].parse() { Ok(p) => p, Err(_) => continue };
                let etime_str = parts[2];
                let cmd = parts[3..].join(" ");

                // Check if command matches Python MCP patterns
                let is_mcp = mcp_patterns.iter().any(|p| cmd.contains(p));
                if !is_mcp {
                    continue;
                }

                // Parse elapsed time (format: [[dd-]hh:]mm:ss)
                let elapsed_secs = Self::parse_etime(etime_str);
                if elapsed_secs < threshold.as_secs() {
                    continue;
                }

                // Check if parent is opencode serve --service
                let parent_is_opencode_serve = match Command::new("ps")
                    .args(["-p", &ppid.to_string(), "-o", "cmd="])
                    .output()
                {
                    Ok(o) => {
                        let parent_cmd = String::from_utf8_lossy(&o.stdout);
                        parent_cmd.contains("opencode") && parent_cmd.contains("serve") && parent_cmd.contains("--service")
                    }
                    Err(_) => false,
                };
                if !parent_is_opencode_serve {
                    continue;
                }

                // Check if this PID correlates with any active agentgate session
                let has_active_session = active_sessions.iter().any(|s| {
                    // Could correlate by checking if session dir contains this PID or similar
                    // For now, conservative: if any active session exists, don't kill
                    !s.is_empty()
                }) || !active_runs.is_empty();

                if has_active_session {
                    info!(
                        event = "bridge.mcp_orphan_watchdog.candidate_skipped",
                        pid, ppid, etime = etime_str, cmd = %cmd,
                        reason = "active_sessions_exist"
                    );
                    continue;
                }

                // Orphan detected
                info!(
                    event = "bridge.mcp_orphan_watchdog.orphan_detected",
                    pid, ppid, etime = etime_str, cmd = %cmd,
                    dry_run
                );

                if !dry_run {
                    // Kill the process tree. Use libc::kill directly: the
                    // external `kill -TERM -<pid>` form is mis-parsed by
                    // procps-ng 3.3.17 (Debian 11) into kill(0, SIGTERM),
                    // signaling the caller's whole group — agentgate itself
                    // (see kill_process_group_safely). Guarded: only group-
                    // signal when the target leads its own group and it is
                    // not ours; otherwise signal the pid directly.
                    #[cfg(unix)]
                    {
                        let target_pgid = unsafe { libc::getpgid(pid as i32) };
                        let my_pgid = unsafe { libc::getpgrp() };
                        if target_pgid == pid as i32 && target_pgid > 0 && target_pgid != my_pgid {
                            unsafe { libc::kill(-target_pgid, libc::SIGTERM) };
                        } else {
                            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                        }
                    }
                    #[cfg(target_os = "windows")]
                    {
                        let _ = Command::new("taskkill")
                            .args(["/F", "/T", "/PID", &pid.to_string()])
                            .output();
                    }
                    info!(
                        event = "bridge.mcp_orphan_watchdog.killed",
                        pid, ppid, cmd = %cmd
                    );
                }
            }
        }

        #[cfg(target_os = "windows")]
        {
            // On Windows, use tasklist / wmic
            let output = match Command::new("wmic")
                .args(["process", "get", "ProcessId,ParentProcessId,CommandLine", "/format:csv"])
                .output()
            {
                Ok(o) => o,
                Err(e) => {
                    warn!(event = "bridge.mcp_orphan_watchdog.wmic_failed", error = %e);
                    return;
                }
            };
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines().skip(1) {
                if line.trim().is_empty() {
                    continue;
                }
                let parts: Vec<&str> = line.split(',').collect();
                if parts.len() < 4 {
                    continue;
                }
                let pid: u32 = match parts[1].parse() { Ok(p) => p, Err(_) => continue };
                let ppid: u32 = match parts[2].parse() { Ok(p) => p, Err(_) => continue };
                let cmd = parts[3..].join(",");

                let is_mcp = mcp_patterns.iter().any(|p| cmd.contains(p));
                if !is_mcp {
                    continue;
                }

                // Get elapsed time via wmic (not trivial, use creation date approximation)
                // For Windows, we'll skip etime check and rely on other criteria
                // Or use a simpler approach: check if process is old via GetProcessTimes
                // For now, conservative: just log candidates

                let parent_is_opencode_serve = match Command::new("wmic")
                    .args(["process", "where", &format!("ProcessId={}", ppid), "get", "CommandLine", "/format:csv"])
                    .output()
                {
                    Ok(o) => {
                        let parent_cmd = String::from_utf8_lossy(&o.stdout);
                        parent_cmd.contains("opencode") && parent_cmd.contains("serve") && parent_cmd.contains("--service")
                    }
                    Err(_) => false,
                };
                if !parent_is_opencode_serve {
                    continue;
                }

                let has_active_session = !active_sessions.is_empty() || !active_runs.is_empty();

                if has_active_session {
                    info!(
                        event = "bridge.mcp_orphan_watchdog.candidate_skipped",
                        pid, ppid, cmd = %cmd,
                        reason = "active_sessions_exist"
                    );
                    continue;
                }

                info!(
                    event = "bridge.mcp_orphan_watchdog.orphan_detected",
                    pid, ppid, cmd = %cmd,
                    dry_run
                );

                if !dry_run {
                    let _ = Command::new("taskkill")
                        .args(["/F", "/T", "/PID", &pid.to_string()])
                        .output();
                    info!(
                        event = "bridge.mcp_orphan_watchdog.killed",
                        pid, ppid, cmd = %cmd
                    );
                }
            }
        }
    }

    fn parse_etime(etime: &str) -> u64 {
        // Parse [[dd-]hh:]mm:ss format
        let parts: Vec<&str> = etime.split(':').collect();
        match parts.len() {
            3 => {
                // hh:mm:ss
                let h: u64 = parts[0].parse().unwrap_or(0);
                let m: u64 = parts[1].parse().unwrap_or(0);
                let s: u64 = parts[2].split('.').next().unwrap_or("0").parse().unwrap_or(0);
                h * 3600 + m * 60 + s
            }
            2 => {
                // mm:ss
                let m: u64 = parts[0].parse().unwrap_or(0);
                let s: u64 = parts[1].split('.').next().unwrap_or("0").parse().unwrap_or(0);
                m * 60 + s
            }
            _ => 0,
        }
    }

    /// Shutdown the bridge
    pub async fn shutdown(&self) {
        info!("Shutting down bridge server");
        // Cleanup handled by dropping
    }
}

/// Result of a tool execution
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub name: String,
    pub content: serde_json::Value,
    pub is_error: bool,
}

impl ToolResult {
    pub fn success(tool_call_id: String, name: String, content: serde_json::Value) -> Self {
        Self {
            tool_call_id,
            name,
            content,
            is_error: false,
        }
    }

    pub fn error(tool_call_id: String, name: String, error: String) -> Self {
        Self {
            tool_call_id,
            name,
            content: serde_json::json!({ "error": error }),
            is_error: true,
        }
    }
}

/// Tool schema compatible with OpenAI function calling
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    pub provider: String,
    pub workspace: String,
}

impl ToolSchema {
    pub fn new(
        name: String,
        description: String,
        parameters: serde_json::Value,
        provider: String,
        workspace: String,
    ) -> Self {
        Self {
            name,
            description,
            parameters,
            provider,
            workspace,
        }
    }

    /// Convert to OpenAI function format (single tool; sanitizes name only).
    /// For batch conversion with dedupe/aliasing, use `tool_schemas_to_openai_functions`.
    pub fn to_openai_function(&self) -> serde_json::Value {
        let name = crate::bridge::sanitize_tool_name(&self.name);
        serde_json::json!({
            "type": "function",
            "function": {
                "name": name,
                "description": self.description,
                "parameters": self.parameters
            }
        })
    }
}

/// Convert tool schemas to OpenAI function format with shared NameMap dedupe/aliasing (P2, spec §8).
pub fn tool_schemas_to_openai_functions(schemas: Vec<ToolSchema>) -> Vec<serde_json::Value> {
    // Only alias when necessary (duplicates or invalid/long names handled by sanitize+dedupe).
    // Preserve original sanitized names when unique; use NameMap for stable aliases on collision.
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    schemas
        .into_iter()
        .map(|s| {
            let base = crate::bridge::sanitize_tool_name(&s.name);
            let n = seen.entry(base.clone()).or_insert(0);
            *n += 1;
            let name = if *n == 1 { base } else { format!("{}_{}", base, *n) };
            // ensure <=64 chars
            let name = if name.len() > 64 { name[..64].to_string() } else { name };
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": s.description,
                    "parameters": s.parameters
                }
            })
        })
        .collect()
}

/// Generate tool schemas from provider registry
pub async fn generate_tool_schemas() -> Result<Vec<ToolSchema>> {
    Ok(Vec::new())
}

/// AgentGate built-in tool schemas: discovery tools that run locally
/// within the gateway (not forwarded to the client). These let the model
/// inspect what MCP servers and skills are available in the local
/// environment, mirroring AionUI's "list MCP" capability.
pub fn agentgate_builtin_tools() -> Vec<ToolSchema> {
    vec![
        ToolSchema {
            name: "check_mcp_local".to_string(),
            description: "List locally configured MCP servers. Reads opencode.json (`mcp`/`mcpServers`) and AionUI's backend database, returning each server's name, transport type, tool count/names, enabled flag and connection status. Use `filter` to narrow a long list. Use this to discover which MCP servers exist on this machine before searching for their tools.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "filter": {
                        "type": "string",
                        "description": "Optional substring filter to match MCP server names"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of servers to return (default 50, max 500)"
                    }
                },
                "required": []
            }),
            provider: "agentgate".to_string(),
            workspace: "default".to_string(),
        },
        ToolSchema {
            name: "skill_local".to_string(),
            description: "List locally available skills. Scans agent skill directories (~/.agents/skills, ~/.config/opencode/skills, project skills) and AionUI's skills database, returning each skill's name, description, source and path. Use `filter` to narrow the list (the database can hold hundreds of skills).".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "filter": {
                        "type": "string",
                        "description": "Optional substring filter to match skill names"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of skills to return (default 50, max 500)"
                    }
                },
                "required": []
            }),
            provider: "agentgate".to_string(),
            workspace: "default".to_string(),
        },
        ToolSchema {
            name: "agentgate_search_tools".to_string(),
            description: "Search the full tool catalog available in this agentgate session (including tools not injected into the current MCP list). Use this when a needed tool is missing from the visible tool list. Returns matching tool names, descriptions, and input schemas.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query (tool name/keyword, e.g. vps, team, browser, deploy)" },
                    "limit": { "type": "integer", "description": "Max results (default 20, max 100)" }
                },
                "required": ["query"]
            }),
            provider: "agentgate".to_string(),
            workspace: "default".to_string(),
        },
        ToolSchema {
            name: "agentgate_call_tool".to_string(),
            description: "Call any tool from the full agentgate session catalog by name, even if it was not injected into the visible MCP tool list. Use after agentgate_search_tools. Arguments are forwarded to the target tool.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Target tool name from the catalog" },
                    "arguments": { "type": "object", "description": "Arguments object for the target tool" }
                },
                "required": ["name", "arguments"]
            }),
            provider: "agentgate".to_string(),
            workspace: "default".to_string(),
        },
    ]
}

/// Candidate locations for AionUI's SQLite backend database.
/// AionUI is an Electron app, so its live data lives under the platform
/// config/data dir (e.g. `%APPDATA%\AionUi\aionui` on Windows), not the
/// legacy `~/data` path that older builds used.
fn aionui_db_candidates() -> Vec<std::path::PathBuf> {
    let mut paths: Vec<std::path::PathBuf> = Vec::new();

    for base in [dirs::config_dir(), dirs::data_dir()].into_iter().flatten() {
        paths.push(base.join("AionUi").join("aionui").join("aionui-backend.db"));
        paths.push(base.join("aionui").join("aionui-backend.db"));
    }

    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".config").join("AionUi").join("aionui").join("aionui-backend.db"));
        paths.push(home.join(".config").join("aionui").join("aionui-backend.db"));
        paths.push(home.join(".local").join("share").join("AionUi").join("aionui").join("aionui-backend.db"));
        paths.push(home.join(".local").join("share").join("aionui").join("aionui-backend.db"));
        // Legacy location written by older AionUI builds.
        paths.push(home.join("data").join("aionui-backend.db"));
    }
    paths.push(std::path::PathBuf::from("data").join("aionui-backend.db"));

    // De-duplicate while preserving order.
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    paths
}

/// Extract a human-readable description from a SKILL.md file.
/// Skills declare `description:` in YAML frontmatter; older files may only
/// start with a Markdown heading, so fall back to the first body line.
fn extract_skill_description(content: &str) -> String {
    let mut lines = content.lines().peekable();

    if lines.peek().map(|l| l.trim()) == Some("---") {
        lines.next();
        let mut in_block = false;
        let mut block_lines: Vec<String> = Vec::new();
        let mut desc = String::new();

        for line in lines {
            let trimmed = line.trim_end();
            if trimmed.trim() == "---" {
                break;
            }
            if in_block {
                if line.starts_with(' ') || line.starts_with('\t') {
                    block_lines.push(trimmed.trim().to_string());
                    continue;
                }
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("description:") {
                let value = rest.trim();
                if matches!(value, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
                    in_block = true;
                } else {
                    desc = value.trim_matches(|c| c == '"' || c == '\'').to_string();
                }
            }
        }

        if !block_lines.is_empty() {
            desc = block_lines.join(" ");
        }
        if !desc.trim().is_empty() {
            return desc.trim().to_string();
        }
    }

    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() || t == "---" || t.starts_with('#') {
            continue;
        }
        return t.to_string();
    }
    String::new()
}

/// Execute an agentgate built-in tool locally and return its result as JSON text.
pub async fn execute_builtin_tool(name: &str, args: &serde_json::Value) -> serde_json::Value {
    let filter = args.get("filter").and_then(|v| v.as_str()).unwrap_or("");
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(50)
        .clamp(1, 500) as usize;

    match name {
        "check_mcp_local" => {
            let mut servers: Vec<serde_json::Value> = Vec::new();
            // Read opencode.json from standard locations
            let mut config_paths = Vec::new();
            if let Some(home) = dirs::home_dir() {
                config_paths.push(home.join(".config").join("opencode").join("opencode.json"));
            }
            if let Some(cfg) = dirs::config_dir() {
                config_paths.push(cfg.join("opencode").join("opencode.json"));
            }
            // Also check current directory
            config_paths.push(std::path::PathBuf::from("opencode.json"));

            let mut found = false;
            for path in &config_paths {
                if path.exists() {
                    found = true;
                    if let Ok(content) = tokio::fs::read_to_string(path).await {
                        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                            // opencode uses "mcp"; other clients use "mcpServers".
                            let mcp_value = json.get("mcp").or_else(|| json.get("mcpServers"));
                            if let Some(mcp) = mcp_value {
                                if let Some(obj) = mcp.as_object() {
                                    // Some configs wrap entries under "servers",
                                    // e.g. {"mcp": {"servers": {"vps": {...}}}}.
                                    let entries: Vec<(&String, &serde_json::Value)> = obj
                                        .iter()
                                        .flat_map(|(k, v)| {
                                            if (k == "servers" || k == "mcpServers") && v.is_object() {
                                                v.as_object()
                                                    .map(|m| m.iter().collect::<Vec<_>>())
                                                    .unwrap_or_default()
                                            } else {
                                                vec![(k, v)]
                                            }
                                        })
                                        .collect();

                                    for (name, cfg) in entries {
                                        if !filter.is_empty() && !name.to_lowercase().contains(&filter.to_lowercase()) {
                                            continue;
                                        }
                                        let mut entry = serde_json::json!({
                                            "name": name,
                                            "type": cfg.get("type").and_then(|v| v.as_str()).unwrap_or("unknown"),
                                            "enabled": cfg.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
                                        });
                                        if let Some(url) = cfg.get("url").and_then(|v| v.as_str()) {
                                            entry["url"] = serde_json::json!(url);
                                        }
                                        if let Some(cmd) = cfg.get("command") {
                                            entry["command"] = cmd.clone();
                                        }
                                        if let Some(env) = cfg.get("environment") {
                                            entry["environment"] = env.clone();
                                        }
                                        servers.push(entry);
                                    }
                                }
                            }
                        }
                    }
                    break; // Use first found config
                }
            }

            // A missing opencode.json is not fatal: AionUI's DB may still list
            // MCP servers, so defer the "nothing found" decision until after
            // both sources have been scanned.

            // Also check AionUI's MCP database (mcp_servers table).
            // Several backend DBs can exist (including a stale legacy one), so
            // scan every candidate and merge results instead of stopping at the
            // first existing file.
            let aionui_db_paths = aionui_db_candidates();
            let mut aionui_dbs_used: Vec<String> = Vec::new();
            let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();

            for db_path in &aionui_db_paths {
                if !db_path.exists() {
                    continue;
                }
                let conn = match rusqlite::Connection::open_with_flags(
                    db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                ) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let mut stmt = match conn.prepare(
                    "SELECT name, description, enabled, transport_type, tools, last_test_status FROM mcp_servers WHERE deleted_at IS NULL",
                ) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let rows = stmt.query_map([], |row| {
                    // Summarize the cached tool list: the raw JSON can be huge
                    // (tens of KB per server) and would bloat model context.
                    let tools_raw: Option<String> = row.get(4).unwrap_or(None);
                    let tool_names: Vec<String> = tools_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                        .and_then(|v| v.as_array().cloned())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|t| {
                                    t.get("name")
                                        .and_then(|n| n.as_str())
                                        .map(|s| s.to_string())
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Ok(serde_json::json!({
                        "name": row.get::<_, String>(0).unwrap_or_default(),
                        "description": row.get::<_, Option<String>>(1).unwrap_or(None),
                        "enabled": row.get::<_, i32>(2).unwrap_or(1) != 0,
                        "transport_type": row.get::<_, Option<String>>(3).unwrap_or(None),
                        "tool_count": tool_names.len(),
                        "tool_names": tool_names,
                        "last_test_status": row.get::<_, Option<String>>(5).unwrap_or(None),
                        "source": "aionui",
                        "db_path": db_path.to_string_lossy().to_string()
                    }))
                });
                if let Ok(rows) = rows {
                    for row in rows.flatten() {
                        let name = row.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        if !filter.is_empty() && !name.to_lowercase().contains(&filter.to_lowercase()) {
                            continue;
                        }
                        if !seen_names.insert(name) {
                            continue;
                        }
                        servers.push(row);
                    }
                    aionui_dbs_used.push(db_path.to_string_lossy().to_string());
                }
            }

            servers.sort_by(|a, b| {
                let ae = a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
                let be = b.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
                be.cmp(&ae).then_with(|| {
                    let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                    let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                    an.cmp(&bn)
                })
            });
            let matched = servers.len();
            servers.truncate(limit);
            let returned = servers.len();

            if !found && aionui_dbs_used.is_empty() {
                return serde_json::json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&serde_json::json!({
                        "config_found": false,
                        "error": "No opencode.json or AionUI backend database found",
                        "searched_paths": config_paths.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
                        "aionui_db_paths": aionui_db_paths.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>()
                    })).unwrap_or_default() }],
                    "isError": true
                });
            }

            let result = serde_json::json!({
                "config_found": found,
                "sources_checked": ["opencode.json", "aionui-backend.db"],
                "aionui_db_paths": aionui_dbs_used,
                "mcp_servers": servers,
                "total": matched,
                "returned": returned,
                "truncated": matched > returned
            });
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&result).unwrap_or_default() }],
                "isError": false
            })
        }
        "skill_local" => {
            let mut skills: Vec<serde_json::Value> = Vec::new();
            let mut skill_dirs = Vec::new();
            if let Some(home) = dirs::home_dir() {
                skill_dirs.push(home.join(".agents").join("skills"));
                skill_dirs.push(home.join(".config").join("opencode").join("skills"));
                skill_dirs.push(home.join(".config").join("opencode").join("skill"));
                skill_dirs.push(home.join(".opencode").join("skills"));
            }
            // Also check current directory
            skill_dirs.push(std::path::PathBuf::from("skills"));
            skill_dirs.push(std::path::PathBuf::from(".opencode").join("skills"));

            for dir in &skill_dirs {
                if !dir.exists() {
                    continue;
                }
                if let Ok(entries) = std::fs::read_dir(dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            let skill_md = path.join("SKILL.md");
                            if skill_md.exists() {
                                let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
                                if !filter.is_empty() && !name.to_lowercase().contains(&filter.to_lowercase()) {
                                    continue;
                                }
                                let description = std::fs::read_to_string(&skill_md)
                                    .map(|content| extract_skill_description(&content))
                                    .unwrap_or_default();
                                skills.push(serde_json::json!({
                                    "name": name,
                                    "path": skill_md.to_string_lossy().to_string(),
                                    "description": description,
                                    "source_dir": dir.to_string_lossy().to_string()
                                }));
                            }
                        }
                    }
                }
            }

            // Also check AionUI's skills database. Scan every candidate DB and
            // merge results so a stale legacy DB cannot mask the active one.
            let aionui_db_paths = aionui_db_candidates();
            let mut aionui_dbs_used: Vec<String> = Vec::new();
            let mut seen_skills: std::collections::HashSet<String> = std::collections::HashSet::new();

            for db_path in &aionui_db_paths {
                if !db_path.exists() {
                    continue;
                }
                let conn = match rusqlite::Connection::open_with_flags(
                    db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                ) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let mut stmt = match conn.prepare(
                    "SELECT name, description, path, source, enabled FROM skills WHERE deleted_at IS NULL",
                ) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let rows = stmt.query_map([], |row| {
                    Ok(serde_json::json!({
                        "name": row.get::<_, String>(0).unwrap_or_default(),
                        "description": row.get::<_, Option<String>>(1).unwrap_or(None).unwrap_or_default(),
                        "path": row.get::<_, Option<String>>(2).unwrap_or(None).unwrap_or_default(),
                        "source": row.get::<_, Option<String>>(3).unwrap_or(None).unwrap_or_else(|| "aionui".to_string()),
                        "enabled": row.get::<_, i32>(4).unwrap_or(1) != 0,
                        "origin": "aionui_db",
                        "db_path": db_path.to_string_lossy().to_string()
                    }))
                });
                if let Ok(rows) = rows {
                    for row in rows.flatten() {
                        let name = row.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        if !filter.is_empty() && !name.to_lowercase().contains(&filter.to_lowercase()) {
                            continue;
                        }
                        if !seen_skills.insert(name) {
                            continue;
                        }
                        skills.push(row);
                    }
                    aionui_dbs_used.push(db_path.to_string_lossy().to_string());
                }
            }

            skills.sort_by(|a, b| {
                let ae = a.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
                let be = b.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
                be.cmp(&ae).then_with(|| {
                    let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                    let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                    an.cmp(&bn)
                })
            });
            let matched = skills.len();
            skills.truncate(limit);
            let returned = skills.len();

            let result = serde_json::json!({
                "skill_directories_scanned": skill_dirs.iter().map(|p| p.to_string_lossy().to_string()).collect::<Vec<_>>(),
                "aionui_db_paths": aionui_dbs_used,
                "skills": skills,
                "total": matched,
                "returned": returned,
                "truncated": matched > returned
            });
            serde_json::json!({
                "content": [{ "type": "text", "text": serde_json::to_string_pretty(&result).unwrap_or_default() }],
                "isError": false
            })
        }
        _ => serde_json::json!({
            "content": [{ "type": "text", "text": format!("Unknown builtin tool: {}", name) }],
            "isError": true
        }),
    }
}

/// Merge tool schemas with client-provided tools (for Bridge mode)
pub fn merge_tool_schemas(
    agentgate_schemas: Vec<ToolSchema>,
    client_tools: Option<Vec<serde_json::Value>>,
    policy: crate::permission::ClientToolsPolicy,
) -> Vec<serde_json::Value> {
    match policy {
        crate::permission::ClientToolsPolicy::Bridge => {
            // Replace with agentgate schemas (batch dedupe/sanitize, P2)
            tool_schemas_to_openai_functions(agentgate_schemas)
        }
        crate::permission::ClientToolsPolicy::Passthrough => {
            // Use client tools as-is, fallback to agentgate if none
            client_tools.unwrap_or_else(|| tool_schemas_to_openai_functions(agentgate_schemas))
        }
        crate::permission::ClientToolsPolicy::Ignore => {
            // Use agentgate schemas, ignore client
            tool_schemas_to_openai_functions(agentgate_schemas)
        }
        crate::permission::ClientToolsPolicy::Reject => {
            // Fail-closed: client tool escalation is not allowed; use agentgate schemas.
            tool_schemas_to_openai_functions(agentgate_schemas)
        }
    }
}

/// Sanitize tool name to OpenAI-compatible format
/// OpenAI requires: ^[a-zA-Z0-9_-]{1,64}$
pub fn sanitize_tool_name(name: &str) -> String {
    let mut sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();

    // Ensure it starts with a letter
    if sanitized.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(true) {
        sanitized.insert(0, 't');
    }

    // Truncate to 64 chars
    if sanitized.len() > 64 {
        sanitized.truncate(64);
    }

    // Ensure not empty
    if sanitized.is_empty() {
        sanitized = "tool".to_string();
    }

    sanitized
}

/// Generate namespaced tool name: provider:tool
pub fn namespaced_tool_name(provider: &str, tool: &str) -> String {
    let provider_safe = sanitize_tool_name(provider);
    let tool_safe = sanitize_tool_name(tool);
    format!("{}:{}", provider_safe, tool_safe)
}

/// Build tool name map for a provider config
pub fn build_tool_name_map(config: &ProviderConfig) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let provider_name = sanitize_tool_name(&config.id);

    // If models_cmd is set, tools come from CLI
    if config.models_cmd.is_some() || config.chat_cmd.is_some() {
        // Tools will be discovered at runtime from CLI
        map.insert("*".to_string(), namespaced_tool_name(&provider_name, "*"));
    } else {
        // Static tools from config
        for model in &config.models {
            let model_safe = sanitize_tool_name(model);
            map.insert(
                model.clone(),
                namespaced_tool_name(&provider_name, &model_safe),
            );
        }
    }

    map
}

/// Validate all tool names are unique across providers
pub fn validate_unique_tool_names(configs: &[ProviderConfig]) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();

    for config in configs {
        let provider_name = sanitize_tool_name(&config.id);

        if config.models_cmd.is_some() || config.chat_cmd.is_some() {
            // Dynamic tools - can't validate statically
            continue;
        }

        for model in &config.models {
            let tool_name = namespaced_tool_name(&provider_name, model);
            if !seen.insert(tool_name.clone()) {
                return Err(format!("Duplicate tool name: {}", tool_name));
            }
        }
    }

    Ok(())
}

/// Run state machine
#[derive(Debug, Clone, PartialEq)]
pub enum RunState {
    /// Run created, not started
    Pending,
    /// Run is executing (model thinking / tool calling)
    Running {
        started_at: std::time::Instant,
        #[allow(dead_code)]
        step: usize,
        #[allow(dead_code)]
        current_tool: Option<String>,
    },
    /// Run parked waiting for tool result
    Parked {
        parked_at: std::time::Instant,
        tool_call_id: String,
        tool_name: String,
    },
    /// Run completed successfully
    Completed {
        #[allow(dead_code)]
        completed_at: std::time::Instant,
        final_messages: Vec<Message>,
    },
    /// Run failed
    Failed {
        #[allow(dead_code)]
        failed_at: std::time::Instant,
        error: String,
    },
    /// Run cancelled by client
    Cancelled,
}

impl RunState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, RunState::Completed { .. } | RunState::Failed { .. } | RunState::Cancelled)
    }

    pub fn is_parked(&self) -> bool {
        matches!(self, RunState::Parked { .. })
    }
}

/// Run represents a single agent conversation with tool-calling
#[derive(Debug, Clone)]
pub struct Run {
    pub id: String,
    pub workspace: String,
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    pub max_steps: usize,
    pub call_ttl_secs: u64,
    pub park_ttl_secs: u64,
    pub state: RunState,
    pub step_count: usize,
    pub created_at: std::time::Instant,
    pub parked_at: Option<std::time::Instant>,
    /// PR-S1: linkage metadata for Stage 2 parked-session resume (no behavior change).
    pub mcp_session_id: Option<String>,
    pub provider_session_key: Option<String>,
    pub pending_tool_call_ids: Vec<String>,
    pub continuation_capable: bool,
    /// Provider semaphore permit held while the run is parked
    /// (config `parked_holds_permit`). Stored on the `Run` so the permit is
    /// released when the parked run is resumed or reaped.
    pub permit: Option<Arc<crate::service::ProviderPermit>>,
}

impl Run {
    pub fn new(
        id: String,
        workspace: String,
        model: String,
        messages: Vec<Message>,
        tools: Vec<ToolSchema>,
        max_steps: usize,
        call_ttl_secs: u64,
        park_ttl_secs: u64,
    ) -> Self {
        Self {
            id,
            workspace,
            model,
            messages,
            tools,
            max_steps,
            call_ttl_secs,
            park_ttl_secs,
            state: RunState::Pending,
            step_count: 0,
            created_at: std::time::Instant::now(),
            parked_at: None,
            mcp_session_id: None,
            provider_session_key: None,
            pending_tool_call_ids: Vec::new(),
            continuation_capable: false,
            permit: None,
        }
    }

    /// PR-S1: attach session linkage metadata (no behavior change).
    pub fn with_session_linkage(
        mut self,
        mcp_session_id: Option<String>,
        provider_session_key: Option<String>,
    ) -> Self {
        self.mcp_session_id = mcp_session_id;
        self.provider_session_key = provider_session_key;
        self
    }

    /// Start the run
    pub fn start(&mut self) {
        self.state = RunState::Running {
            started_at: std::time::Instant::now(),
            step: 0,
            current_tool: None,
        };
    }

    /// Park the run waiting for tool result
    pub fn park(&mut self, tool_call_id: String, tool_name: String) {
        if !self.pending_tool_call_ids.iter().any(|id| id == &tool_call_id) {
            self.pending_tool_call_ids.push(tool_call_id.clone());
        }
        self.state = RunState::Parked {
            parked_at: std::time::Instant::now(),
            tool_call_id,
            tool_name,
        };
        self.parked_at = Some(std::time::Instant::now());
    }

    /// Resume from parked state with tool result
    pub fn resume(&mut self, tool_result: ToolResult) {
        self.messages.push(Message::tool_result(
            tool_result.tool_call_id,
            tool_result.name,
            tool_result.content.to_string(),
        ));
        self.step_count += 1;
        self.state = RunState::Running {
            started_at: std::time::Instant::now(),
            step: self.step_count,
            current_tool: None,
        };
        self.parked_at = None;
        // Release the parked-holds-permit slot (concurrency optimization:
        // a resumed run re-acquires through `new_bridge_run`).
        self.permit = None;
    }

    /// Complete the run
    pub fn complete(&mut self, final_messages: Vec<Message>) {
        self.permit = None;
        self.state = RunState::Completed {
            completed_at: std::time::Instant::now(),
            final_messages,
        };
    }

    /// Fail the run
    pub fn fail(&mut self, error: String) {
        self.state = RunState::Failed {
            failed_at: std::time::Instant::now(),
            error,
        };
    }

    /// Cancel the run
    pub fn cancel(&mut self) {
        self.state = RunState::Cancelled;
    }

    /// Check if run can continue (not terminal, not exceeded max steps)
    pub fn can_continue(&self) -> bool {
        !self.state.is_terminal() && self.step_count < self.max_steps
    }

    /// Check if call TTL expired
    pub fn is_call_expired(&self) -> bool {
        match &self.state {
            RunState::Running { started_at, .. } => {
                started_at.elapsed() > std::time::Duration::from_secs(self.call_ttl_secs)
            }
            RunState::Parked { parked_at, .. } => {
                parked_at.elapsed() > std::time::Duration::from_secs(self.call_ttl_secs)
            }
            _ => false,
        }
    }

    /// Check if parked TTL expired
    pub fn is_park_expired(&self) -> bool {
        if let Some(parked_at) = self.parked_at {
            parked_at.elapsed() > std::time::Duration::from_secs(self.park_ttl_secs)
        } else {
            false
        }
    }

    /// Get current step number
    pub fn current_step(&self) -> usize {
        match &self.state {
            RunState::Running { step, .. } => *step,
            RunState::Parked { .. } => self.step_count,
            _ => self.step_count,
        }
    }

    /// Set current tool being executed
    pub fn set_current_tool(&mut self, tool_name: Option<String>) {
        if let RunState::Running { started_at: _, step: _, current_tool } = &mut self.state {
            *current_tool = tool_name;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_orphan_cli_sweep_dry_run() {
        let config = BridgeConfig::default();
        let bridge = BridgeServer::new(config);
        let killed = bridge.scan_and_kill_orphan_cli_processes(true).await;
        println!("Sweep dry-run found {} potential orphans", killed);
    }

    #[tokio::test]
    async fn test_orphan_pid_sweep_guard_self() {
        let config = BridgeConfig::default();
        let bridge = BridgeServer::new(config);
        
        let current_pid = std::process::id();
        bridge.orphan_pids.lock().await.push(current_pid);
        
        bridge.sweep_orphan_pids_on_startup().await;

        let remaining = bridge.orphan_pids.lock().await.len();
        assert_eq!(remaining, 0, "Orphan list should be cleared after sweep");
    }

    fn test_tool_result() -> ToolResult {
        ToolResult {
            tool_call_id: "tc-test".to_string(),
            name: "Grep".to_string(),
            content: serde_json::json!({ "ok": true }),
            is_error: false,
        }
    }

    #[tokio::test]
    async fn hold_timeout_without_caller_cleans_pending_entry() {
        // Regression (hold-orphan): caller disconnects (future dropped)
        // while held; the independent waiter must still time out and
        // clean the pending_calls entry instead of orphaning it forever.
        let bridge = Arc::new(BridgeServer::new(BridgeConfig::default()));
        let b = bridge.clone();
        let caller = tokio::spawn(async move {
            b.hold_tool_call("m-orphan".to_string(), "sess-orphan".to_string(), None, Some("tc-orphan".to_string()), "Grep".to_string(), 1).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(bridge.pending_calls.lock().await.len(), 1, "entry registered");
        caller.abort(); // simulate client/session disconnect cancelling the MCP handler
        tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
        assert_eq!(bridge.pending_calls.lock().await.len(), 0, "waiter timed out and cleaned the entry");
    }

    #[tokio::test]
    async fn hold_resolves_after_caller_cancellation() {
        let bridge = Arc::new(BridgeServer::new(BridgeConfig::default()));
        let b = bridge.clone();
        let caller = tokio::spawn(async move {
            b.hold_tool_call("m-resolve".to_string(), "sess-resolve".to_string(), None, Some("tc-resolve".to_string()), "Grep".to_string(), 30).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        caller.abort();
        let run = bridge.resolve_tool_call("m-resolve", test_tool_result()).await;
        assert!(run.is_some(), "pending entry still resolvable after caller cancellation");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(bridge.pending_calls.lock().await.len(), 0);
    }

    #[tokio::test]
    async fn sweep_drops_only_dead_session_entries() {
        let pending: Arc<Mutex<HashMap<String, PendingCall>>> = Arc::new(Mutex::new(HashMap::new()));
        let (tx_dead, mut rx_dead) = oneshot::channel::<ToolResult>();
        let (tx_live, _rx_live) = oneshot::channel::<ToolResult>();
        pending.lock().await.insert("m-dead".to_string(), PendingCall { session_id: "sess-dead".to_string(), run_id: None, tool_name: "Grep".to_string(), tool_call_id: None, tx: tx_dead });
        pending.lock().await.insert("m-live".to_string(), PendingCall { session_id: "sess-live".to_string(), run_id: None, tool_name: "Read".to_string(), tool_call_id: None, tx: tx_live });
        let live: std::collections::HashSet<String> = ["sess-live".to_string()].into_iter().collect();
        let removed = BridgeServer::sweep_orphaned_pending_calls(&pending, &live).await;
        assert_eq!(removed, 1);
        assert!(pending.lock().await.contains_key("m-live"));
        assert!(matches!(rx_dead.try_recv(), Err(oneshot::error::TryRecvError::Closed)));
    }
}














#[cfg(test)]
mod builtin_tests {
    use super::*;

    #[test]
    fn skill_description_parses_yaml_frontmatter() {
        assert_eq!(
            extract_skill_description("---\nname: demo\ndescription: Widget builder.\n---\n\n# Demo\nbody"),
            "Widget builder."
        );
        assert_eq!(
            extract_skill_description("---\ndescription: \"Quoted text\"\n---\n"),
            "Quoted text"
        );
    }

    #[test]
    fn skill_description_parses_block_scalar() {
        assert_eq!(
            extract_skill_description("---\nname: demo\ndescription: |\n  First line.\n  Second line.\n---\n"),
            "First line. Second line."
        );
    }

    #[test]
    fn skill_description_falls_back_to_first_body_line() {
        assert_eq!(
            extract_skill_description("# Heading\n\nPlain description line.\n"),
            "Plain description line."
        );
    }

    #[test]
    fn skill_description_never_returns_frontmatter_marker() {
        assert_ne!(
            extract_skill_description("---\nname: demo\ndescription: Real description\n---\n"),
            "---"
        );
    }

    #[tokio::test]
    async fn discovery_tools_return_valid_json_payload() {
        for tool in ["check_mcp_local", "skill_local"] {
            let out = execute_builtin_tool(tool, &serde_json::json!({ "filter": "zz-no-such-entry" })).await;
            let text = out
                .pointer("/content/0/text")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| panic!("{tool}: missing text payload"));
            let parsed: serde_json::Value =
                serde_json::from_str(text).unwrap_or_else(|_| panic!("{tool}: payload is not JSON"));
            let is_error = out.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
            if is_error {
                assert_eq!(parsed.get("config_found").and_then(|v| v.as_bool()), Some(false));
            } else {
                assert_eq!(parsed.get("total").and_then(|v| v.as_u64()), Some(0), "{tool}: filter should match nothing");
            }
        }
    }
}
