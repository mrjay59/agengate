use serde_json::Value as JsonValue;
use crate::config::ReasoningConfig;
use crate::error::AppError;
use crate::gateway::admin as admin_api;
use crate::reasoning::{
    format::{parse_reasoning_format, reasoning_headers, SseWriter},
    Coalescer, CoalescerSettings, ReasoningFormat, ReasoningKind, ReasoningPipeline, RunEvent,
};
use crate::service::ServiceRegistry;
use crate::stream_utils::{classify_stream_prefix, StreamPrefix};
use crate::portal::is_csrf_ok;
use crate::types::{
    AddKeyRequest, AddMcpRequest, AddProviderRequest, ChatCompletionRequest, ModelsResponse,
    ProxyRequest, AddSkillRequest, RuntimeContext, UpdateAllRequest,
};

use std::sync::Arc;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Response, Sse},
    routing::{get, post, put},
    Json, Router,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tracing::info;

pub fn api() -> Router<Arc<ServiceRegistry>> {
    Router::new()
        .route("/", get(root_info))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/health", get(health_check))
        .route("/_metrics", get(metrics_endpoint))
        .route("/_bridge/mcp/:session_id", post(bridge_mcp).delete(bridge_mcp_delete))
        .route("/_bridge/resolve/:call_id", post(bridge_resolve))
        .route("/_bridge/preflight/:session_id", get(preflight_isolation_check))
        // Internal cluster (master/node MVP)
        .route("/internal/cluster/join", post(cluster_join))
        .route("/internal/cluster/heartbeat", post(cluster_heartbeat))
        .route("/internal/cluster/nodes", get(cluster_nodes))
        .route("/internal/cluster/nodes/:id/drain", post(cluster_drain_node))
        .route("/internal/cluster/nodes/:id/enable", post(cluster_enable_node))
        .route("/internal/cluster/status", get(cluster_status))
        .route("/internal/cluster/model-disabled", post(cluster_model_disabled))
        .route("/internal/cluster/update-binary", post(cluster_update_binary).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)))
        .route("/internal/cluster/rollback-binary", post(cluster_rollback_binary))
        .route("/internal/cluster/nodes/:id/update-binary", post(cluster_master_update_binary).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024)))
        .route("/internal/cluster/nodes/:id/rollback-binary", post(cluster_master_rollback_binary))
        // Portal dashboard (§3–§7) — serves the embedded single-file SPA and
        // the session/SSE/update-all endpoints it talks to.
        .route("/portal", get(portal_index))
        .route("/portal/*path", get(portal_index))
        .route("/auth/login", post(auth_login))
        .route("/auth/logout", post(auth_logout))
        .route("/auth/me", get(auth_me))
        .route("/internal/cluster/events", get(cluster_events_sse))
        .route(
            "/internal/cluster/update-all",
            post(cluster_master_update_all)
                .layer(axum::extract::DefaultBodyLimit::max(256 * 1024 * 1024)),
        )
        .route(
            "/internal/cluster/nodes/update-all",
            post(cluster_master_update_all)
                .layer(axum::extract::DefaultBodyLimit::max(256 * 1024 * 1024)),
        )
        .route(
            "/admin/portal/update-all",
            post(cluster_master_update_all)
                .layer(axum::extract::DefaultBodyLimit::max(256 * 1024 * 1024)),
        )
        .route("/internal/cluster/update-all/cancel", post(cluster_master_update_all_cancel))
        // Admin management plane (spec §8.2). All routes require admin scope
        // and return redacted payloads; see gateway::admin::authorize.
        .route("/admin/providers", get(admin_api::list_providers).post(admin_api::add_provider))
        .route("/admin/providers/*id", get(admin_api::get_provider).patch(admin_api::update_provider).delete(admin_api::delete_provider).post(admin_api::test_provider))
        .route("/admin/9router-catalog", get(admin_api::ninerouter_catalog))
        .route("/admin/models", get(admin_api::list_models).post(admin_api::add_model))
        .route("/admin/models/sync", post(admin_api::sync_models))
        .route("/admin/models/*id", get(admin_api::get_model).patch(admin_api::update_model).delete(admin_api::delete_model))
        .route("/admin/combos", get(admin_api::list_combos).post(admin_api::add_combo))
        .route("/admin/combos/*id", get(admin_api::get_combo).patch(admin_api::update_combo).delete(admin_api::delete_combo))
        .route("/admin/proxies", get(admin_api::list_proxies).post(admin_api::add_proxy))
        .route("/admin/proxies/*id", get(admin_api::get_proxy).patch(admin_api::update_proxy).delete(admin_api::delete_proxy).post(admin_api::test_proxy))
        .route("/admin/pools", get(admin_api::list_pools).put(admin_api::put_pool))
        .route("/admin/pools/:name", put(admin_api::put_pool_named))
        // T2: Internal runtime context endpoint.
        .route("/internal/runtime/context", get(runtime_context_handler))
        .route("/admin/status", get(admin_api::gateway_status))
        .route("/admin/versions", get(crate::admin::list_versions))
        .route("/internal/node-versions", get(crate::admin::list_versions))
        .route("/internal/node-releases/:version", get(crate::gateway::admin::release_artifact))
        .route("/admin/releases/:version", get(admin_api::release_artifact))
        // FIX-KEYSTORE / FIX-QUOTA-ACCOUNTING: key lifecycle + usage/quota.
        // Owned by Quota & Key Store; kept in its own block to avoid clashing
        // with the provider/model/proxy routes above.
        .route("/admin/keys", post(crate::admin::create_key).get(crate::admin::list_keys))
        .route("/admin/keys/:id", get(crate::admin::get_key).patch(crate::admin::patch_key_handler))
        .route("/admin/keys/:id/revoke", post(crate::admin::revoke_key_handler))
        .route("/admin/keys/:id/rotate", post(crate::admin::rotate_key_handler))
        .route("/admin/usage", get(crate::admin::usage))
        .route("/admin/quotas", get(crate::admin::quotas_get).patch(crate::admin::quotas_patch_defaults))
        .route("/admin/quotas/keys/:id", get(crate::admin::key_quota_get).patch(crate::admin::key_quota_patch))
        // Deprecated aliases kept for backward compatibility (spec §8.3).
        .route("/admin/provider", post(add_provider))
        .route("/admin/key", post(legacy_add_key))
        .route("/admin/proxy", post(proxy))
        .route("/admin/skill", post(add_skill))
        .route("/admin/mcp", post(add_mcp))
}

async fn runtime_context_handler(State(registry): State<Arc<ServiceRegistry>>) -> Json<RuntimeContext> {
    let config = registry.config.read().await;
    let rt_context = config.get_runtime_context();
    Json(rt_context)
}

/// Preflight isolation check before a tool-capable turn is admitted (spec §13.2).
/// Verifies that isolation is active and tool is bridge-compatible.
async fn preflight_isolation_check(
    State(registry): State<Arc<ServiceRegistry>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let session = match registry.bridge.get_session(&session_id).await {
        Some(s) => s,
        None => return (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error":"session not found"}))).into_response(),
    };

    // Auth
    let token = headers.get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if !crate::bridge::BridgeServer::validate_token(&session, token) {
        return (axum::http::StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"invalid token"}))).into_response();
    }

    // Verify isolation is active for this session
    if !session.isolation_active {
        info!(event = "guard.violation", session = %session.session_id, reason = "isolation_not_active");
        crate::metrics::init_metrics().record_guard_violation();
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "message": "tool_isolation_unavailable",
                    "type": "invalid_request_error",
                    "code": "tool_isolation_unavailable",
                }
            })),
        ).into_response();
    }

    // Verify the tool name is bridge-compatible
    let tool_name = headers.get("x-agentgate-tool-name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !registry.bridge.is_bridge_tool(tool_name) {
        info!(event = "guard.violation", session = %session.session_id, observed_tool = %tool_name, reason = "not_bridge_tool");
        crate::metrics::init_metrics().record_guard_violation();
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": {
                    "message": format!("tool_isolation_unavailable: {}", tool_name),
                    "type": "invalid_request_error",
                    "code": "tool_isolation_unavailable",
                }
            })),
        ).into_response();
    }

    // Normalize tool name for bridge lookup
    let normalized_name = crate::bridge::BridgeServer::normalize_tool_name(tool_name, &session.tools);
    if normalized_name != tool_name {
        info!(event = "tool.normalized", session = %session.session_id, original = %tool_name, normalized = %normalized_name);
    }

    // All checks passed
    Json(serde_json::json!({
        "status": "ok",
        "isolation_active": true,
        "tool_name": normalized_name,
    })).into_response()
}

async fn metrics_endpoint() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        crate::metrics::init_metrics().render_prometheus_full(),
    )
        .into_response()
}

async fn root_info(State(registry): State<Arc<ServiceRegistry>>) -> Json<serde_json::Value> {
    let providers = registry.list_providers().await.unwrap_or_default();
    Json(serde_json::json!({
        "name": "agentgate",
        "version": env!("CARGO_PKG_VERSION"),
        "providers": providers.iter().map(|p| serde_json::json!({
            "id": p.id,
            "available": p.is_available,
            "models": p.models,
        })).collect::<Vec<_>>(),
        "endpoints": {
            "health": "/health",
            "models": "/v1/models",
            "chat": "/v1/chat/completions"
        }
    }))
}

async fn list_models(
    State(registry): State<Arc<ServiceRegistry>>,
) -> Result<Json<ModelsResponse>, AppError> {
    let models = registry.list_models(None).await?;
    Ok(Json(models))
}

/// Context shared by every chunk in one response (OpenAI ids are stable).
struct ChunkContext {
    id: String,
    created: i64,
    model: String,
    /// FIX-TOOL-EXEC: names the client registered in this request. Used to
    /// fail-closed at SSE emit so a raw built-in `execute` never leaks to
    /// AionUI as an unknown tool.
    tool_names: Vec<String>,
    /// When bridge.emit_unregistered_tools is explicitly enabled, allow emitting
    /// tool calls not declared by the client nor known in the bridge session.
    /// Decoupled from passthrough_host_mcp: host MCP tools are executed locally
    /// by the CLI and must never be forwarded to a client that cannot run them.
    allow_unregistered_tools: bool,
    /// Tool names registered in the bridge session for this run (client tools + builtins).
    /// Used as an additional allowlist source for emit filtering.
    session_tool_names: Vec<String>,
    /// Priority tool prefixes (e.g. "team_", "aionui-team") that are always
    /// treated as client-forwardable even if missing from tool_names/session_tool_names.
    /// Prevents false "unregistered host/local MCP" skips for injected priority tools.
    priority_tool_prefixes: Vec<String>,
}

impl ChunkContext {
    fn new(model: &str, tool_names: Vec<String>, allow_unregistered_tools: bool, session_tool_names: Vec<String>, priority_tool_prefixes: Vec<String>) -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4()),
            created: chrono::Utc::now().timestamp(),
            model: model.to_string(),
            tool_names,
            allow_unregistered_tools,
            session_tool_names,
            priority_tool_prefixes,
        }
    }

    fn chunk(&self, delta: serde_json::Value, finish_reason: Option<&str>) -> String {
        serde_json::json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }]
        })
        .to_string()
    }
}

/// Determine the effective reasoning format.
///
/// Priority (spec_reasoning §5.1): request header > request body > config.
fn resolve_reasoning(
    registry: &ServiceRegistry,
    headers: &HeaderMap,
    request: &ChatCompletionRequest,
) -> (ReasoningConfig, ReasoningFormat, &'static str) {
    let mut cfg = registry.reasoning_config().clone();
    let mut source = "config";
    let mut format = parse_reasoning_format(&cfg.format).unwrap_or_default();

    if let Some(reasoning) = request.reasoning.as_ref() {
        if reasoning
            .get("exclude")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            format = ReasoningFormat::None;
            source = "body";
        }
        if let Some(value) = reasoning.get("format").and_then(|v| v.as_str()) {
            if let Some(parsed) = parse_reasoning_format(value) {
                format = parsed;
                source = "body";
            }
        }
    }

    if let Some(value) = headers
        .get("x-agentgate-reasoning")
        .and_then(|v| v.to_str().ok())
    {
        if let Some(parsed) = parse_reasoning_format(value) {
            format = parsed;
            source = "header";
        }
    }

    if !cfg.enabled {
        format = ReasoningFormat::None;
    }
    if format == ReasoningFormat::None {
        cfg.activity_via_reasoning = false;
    }

    (cfg, format, source)
}

/// Validate the requested tool count against the configured ceiling.
/// Returns the error message to surface when the count exceeds the limit.
fn validate_tool_count(count: usize, max_tools: usize) -> Result<(), String> {
    if count > max_tools {
        Err(format!(
            "too_many_tools ({} > {}; set [bridge.limits] max_tools to raise)",
            count, max_tools
        ))
    } else {
        Ok(())
    }
}

/// FIX-SESSION-MATCH (choice A): derive the fallback auto session id from a
/// stable conversation anchor so every turn of the same conversation matches
/// already the same id.
///
/// The anchor is model + caller identity (when authenticated) + the first
/// message + the first non-system message. Later turns only append messages
/// after that anchor, so hashing the whole prefix (the previous behaviour,
/// FIX-SESSION-MIXING) changed the id on every turn and lost CLI-session
/// context. Two different chats still differ as soon as their first
/// user/tool message differs; two chats with an identical opening share a
/// session (accepted trade-off of choice A — clients that need isolation
/// must send an explicit `session_id` / `x-session-id` header).
fn derive_auto_session_id(
    model: &str,
    identity: Option<&crate::keystore::KeyIdentity>,
    messages: &[crate::types::ChatMessage],
) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // Do not include model in auto-session hash: model can change during
    // failover/reroute, and session continuity must survive model switches.
    // model.hash(&mut h);
    if let Some(kid) = identity {
        kid.id.hash(&mut h);
        kid.name.hash(&mut h);
        kid.static_key.hash(&mut h);
    }
    // Anchor: first message, plus first non-system message (when different).
    // Hashing only the first message would collapse every chat sharing the
    // usual identical system prompt into one session.
    let mut anchor_idx: Vec<usize> = Vec::new();
    if !messages.is_empty() {
        anchor_idx.push(0);
    }
    if let Some(pos) = messages
        .iter()
        .position(|m| !matches!(m.role, crate::types::MessageRole::System))
    {
        if pos != 0 {
            anchor_idx.push(pos);
        }
    }
    for &idx in &anchor_idx {
        let m = &messages[idx];
        m.role.to_string().hash(&mut h);
        if let Some(c) = &m.content {
            c.hash(&mut h);
        }
        if let Some(tc) = &m.tool_calls {
            for t in tc {
                t.id.hash(&mut h);
                t.function.name.hash(&mut h);
                t.function.arguments.hash(&mut h);
            }
        }
        if let Some(id) = &m.tool_call_id {
            id.hash(&mut h);
        }
    }
    format!("auto:{:016x}", h.finish())
}

/// FIX-MASTER-HTTP-FAILOVER: decide the master-local HTTP failover plan.
/// Returns `Some((provider_id, gateway_model))` only in `http` mode with a
/// resolved HTTP provider; workers then never CLI-degrade. Any other mode
/// (default `""`/`"node"`) keeps the legacy worker free-forever degrade.
fn master_http_failover_plan(
    mode: &str,
    provider_id: Option<String>,
    failover_model: &str,
) -> Option<(String, String)> {
    if !mode.trim().eq_ignore_ascii_case("http") {
        return None;
    }
    let pid = provider_id.filter(|s| !s.trim().is_empty())?;
    let model = failover_model.trim();
    let model = if model.is_empty() {
        format!("{pid}/free-forever")
    } else {
        model.to_string()
    };
    Some((pid, model))
}

/// FIX-PIN-DISCONNECT: decide whether a finished stream should record the
/// session's effective model pin. Clean endings always record. Endings
/// with a recorded usage error still record when the stream demonstrably
/// produced output (tool calls delivered to the client, or any tokens
/// consumed): ACP clients routinely disconnect after receiving
/// tool_calls in order to execute them, and requiring a clean end meant
/// pins were almost never recorded for teammate traffic.
fn should_record_model_pin(
    usage_error_is_none: bool,
    tool_calls_finished: bool,
    usage_in: u64,
    usage_out: u64,
) -> bool {
    usage_error_is_none || tool_calls_finished || usage_in > 0 || usage_out > 0
}

async fn chat_completions(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(mut request): Json<ChatCompletionRequest>,
) -> Result<axum::response::Response, AppError> {
    // Stabilize session across turns: prefer explicit body.session_id, then common session headers.
    if request.session_id.as_deref().unwrap_or("").trim().is_empty() {
        let header_sid = headers
            .get("x-session-id")
            .or_else(|| headers.get("x-agentgate-session-id"))
            .or_else(|| headers.get("x-conversation-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let user_sid = request.user.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(|s| format!("user:{}", s));
        if let Some(sid) = header_sid.or(user_sid) {
            request.session_id = Some(sid);
        } else {
            // Fallback: FIX-SESSION-MATCH (choice A) — stable anchor so all
            // turns of the same conversation reuse the same CLI session even
            // when the client never sends session_id.
            let identity = crate::keystore::identity_from_headers(&headers);
            let sid = derive_auto_session_id(&request.model, identity.as_ref(), &request.messages);
            request.session_id = Some(sid);
        }
    }
    if headers.get("x-agentgate-forwarded").is_some() {
        request.agentgate_from_cluster = true;
    }
    if headers.get("x-agentgate-allow-failover").is_some() {
        request.agentgate_allow_local_failover = true;
    }
    let response_session_id = request.session_id.clone();
    // FIX-MASTER-HTTP-FAILOVER: set inside the master block when the master
    // itself must execute the quota failover over HTTP (bypasses the local
    // node admission slot below — HTTP execution is not a node CLI slot).
    let mut master_http_fallthrough = false;
    info!(
        "Request received: model={}, stream={:?}, messages={}, session_id={}",
        request.model,
        request.stream,
        request.messages.len(),
        request.session_id.as_deref().unwrap_or("-")
    );

    // Cluster master routing (MVP): forward to selected node unless this is local/self or already forwarded.
    if registry.cluster.mode_string().await == "master" && !headers.get("x-agentgate-forwarded").is_some() {
        // Canonicalize the requested model before routing so it matches the
        // per-node disabled-model keys reported by workers.
        let resolved_for_routing = registry.resolve_model_alias(&request.model);
        if resolved_for_routing != request.model {
            info!("Model alias resolved before cluster routing: {} -> {}", request.model, resolved_for_routing);
            request.model = resolved_for_routing;
        }
        let cfg = registry.config.read().await.clone();
        // Ensure local self node exists in registry when master can execute.
        if cfg.cluster.master.can_execute {
            let self_url = format!("http://127.0.0.1:{}", cfg.server.port);
            let _ = registry.cluster.upsert_node(crate::cluster::JoinRequest {
                id: cfg.cluster.master.self_node_id.clone(),
                url: self_url,
                weight: 1,
                max_inflight: cfg.defaults.max_concurrency_per_provider as u32,
                tags: vec!["master".into(),"local".into()],
                can_execute: true,
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
                mode: Some("master".into()),
                platform: Some(std::env::consts::OS.to_string()),
                disabled_models: None,
            }).await;
        }
        // Also register configured seed nodes (idempotent).
        for n in &cfg.cluster.master.nodes {
            let _ = registry.cluster.upsert_node(crate::cluster::JoinRequest {
                id: n.id.clone(),
                url: n.url.clone(),
                weight: n.weight,
                max_inflight: n.max_inflight,
                tags: n.tags.clone(),
                can_execute: true,
                version: None,
                mode: Some("node".into()),
                platform: n.platform.clone(),
                disabled_models: None,
            }).await;
        }
        let mut exclude: Vec<String> = Vec::new();
        let mut first_tried: Option<crate::cluster::NodeRecord> = None;
        let mut final_res: Option<Result<axum::response::Response, AppError>> = None;
        // Attempts = min(node count, 3). Use node count if >=3.
        let eligible_node_count = registry.cluster.node_count().await;
        let max_attempts = std::cmp::max(3, eligible_node_count);
        for _attempt in 0..max_attempts {
            let Some(target) = registry.cluster.select_node_excluding(request.session_id.as_deref(), &exclude, Some(&request.model)).await else { break; };
            let self_id = cfg.cluster.master.self_node_id.clone();
            let is_self = target.id == self_id || crate::cluster::is_loopback_url(&target.url);
            if is_self { break; }
            if cfg.cluster.tailscale_only && !(crate::cluster::is_tailscale_url(&target.url) || crate::cluster::is_loopback_url(&target.url)) {
                exclude.push(target.id.clone());
                continue;
            }
            registry.cluster.mark_inflight(&target.id, 1).await;
            if first_tried.is_none() { first_tried = Some(target.clone()); }
            crate::portal::emit_cluster_event(serde_json::json!({
                "event": "selected",
                "ts": chrono::Utc::now().to_rfc3339(),
                "node_id": target.id,
                "target": target.id,
                "model": request.model,
                "session_id": request.session_id,
                "inflight": target.inflight,
            }));
            let res = proxy_chat_to_node(&registry, &headers, &request, &target, false).await;
            registry.cluster.mark_inflight(&target.id, -1).await;
            match &res {
                Ok(resp) if resp.status().is_server_error() || resp.status().as_u16() == 429 => {
                    tracing::warn!(event="cluster.proxy.failover", node_id=%target.id, status=%resp.status().as_u16(), "node busy/error; retrying on another node");
                    crate::portal::emit_cluster_event(serde_json::json!({
                        "event": "retry",
                        "ts": chrono::Utc::now().to_rfc3339(),
                        "node_id": target.id,
                        "target": target.id,
                        "model": request.model,
                        "status": resp.status().as_u16(),
                    }));
                    exclude.push(target.id.clone());
                    final_res = Some(res);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(event="cluster.proxy.error", node_id=%target.id, error=%e.to_string(), "retrying on another node");
                    crate::portal::emit_cluster_event(serde_json::json!({
                        "event": "retry",
                        "ts": chrono::Utc::now().to_rfc3339(),
                        "node_id": target.id,
                        "target": target.id,
                        "model": request.model,
                        "error": e.to_string(),
                    }));
                    exclude.push(target.id.clone());
                    final_res = Some(res);
                    continue;
                }
                Ok(_) => return res,
            }
        }

        // FIX-MASTER-HTTP-FAILOVER: in "http" mode workers only ever serve
        // healthy models. When every eligible node surfaced a quota /
        // no-route error for the original model, the master executes the
        // failover itself over HTTP (9router) instead of throwing
        // free-forever at more workers or CLI-degrading on one of them.
        if cfg.cluster.master.quota_failover_mode.trim().eq_ignore_ascii_case("http") {
            let pid = registry
                .ensure_master_http_failover_provider(
                    cfg.cluster.master.quota_failover_provider.as_deref(),
                )
                .await;
            if let Some((pid, gw_model)) = master_http_failover_plan(
                &cfg.cluster.master.quota_failover_mode,
                pid,
                &cfg.cluster.master.quota_failover_model,
            ) {
                // Sticky-session continuity: keep the original session id so
                // the HTTP failover stays in the same conversation.
                tracing::info!(
                    event = "cluster.master_http_failover",
                    provider_id = %pid,
                    failover_model = %gw_model,
                    original_model = %request.model,
                    "all nodes exhausted for original model; master executes HTTP failover"
                );
                let original_for_event = request.model.clone();
                request.model = gw_model;
                request.provider = Some(pid);
                master_http_fallthrough = true;
                crate::portal::emit_cluster_event(serde_json::json!({
                    "event": "http-failover",
                    "ts": chrono::Utc::now().to_rfc3339(),
                    "node_id": cfg.cluster.master.self_node_id,
                    "target": cfg.cluster.master.self_node_id,
                    "from_model": original_for_event,
                    "model": request.model.clone(),
                    "reason": "all nodes exhausted",
                }));
            }
        }

        if !master_http_fallthrough {
        // If the original model failed on all nodes, try free-forever once.
        let mut req = request.clone();
        req.model = "opencode/9router/free-forever".to_string();
        let original_model = request.model.clone();
        let mut exclude_free: Vec<String> = Vec::new();
        for _attempt in 0..3 {
            let Some(target) = registry.cluster.select_node_excluding(req.session_id.as_deref(), &exclude_free, Some(&req.model)).await else { break; };
            let self_id = cfg.cluster.master.self_node_id.clone();
            let is_self = target.id == self_id || crate::cluster::is_loopback_url(&target.url);
            if is_self { break; }
            if cfg.cluster.tailscale_only && !(crate::cluster::is_tailscale_url(&target.url) || crate::cluster::is_loopback_url(&target.url)) {
                exclude_free.push(target.id.clone());
                continue;
            }
            registry.cluster.mark_inflight(&target.id, 1).await;
            crate::portal::emit_cluster_event(serde_json::json!({
                "event": "selected",
                "ts": chrono::Utc::now().to_rfc3339(),
                "node_id": target.id,
                "target": target.id,
                "model": req.model,
                "session_id": req.session_id,
                "failover": true,
                "inflight": target.inflight,
            }));
            let res = proxy_chat_to_node(&registry, &headers, &req, &target, false).await;
            registry.cluster.mark_inflight(&target.id, -1).await;
            match &res {
                Ok(resp) if resp.status().is_server_error() || resp.status().as_u16() == 429 => {
                    tracing::warn!(event="cluster.proxy.failover", node_id=%target.id, status=%resp.status().as_u16(), original_model=%original_model, failover_model=%req.model, "free-forever node busy/error; retrying on another node");
                    crate::portal::emit_cluster_event(serde_json::json!({
                        "event": "retry",
                        "ts": chrono::Utc::now().to_rfc3339(),
                        "node_id": target.id,
                        "target": target.id,
                        "model": req.model,
                        "status": resp.status().as_u16(),
                        "failover": true,
                    }));
                    exclude_free.push(target.id.clone());
                    final_res = Some(res);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(event="cluster.proxy.error", node_id=%target.id, error=%e.to_string(), original_model=%original_model, failover_model=%req.model, "free-forever retrying on another node");
                    crate::portal::emit_cluster_event(serde_json::json!({
                        "event": "retry",
                        "ts": chrono::Utc::now().to_rfc3339(),
                        "node_id": target.id,
                        "target": target.id,
                        "model": req.model,
                        "error": e.to_string(),
                        "failover": true,
                    }));
                    exclude_free.push(target.id.clone());
                    final_res = Some(res);
                    continue;
                }
                Ok(_) => return res,
            }
        }
        } // end legacy worker free-forever loop (skipped in http failover mode)

        // If we got here, no worker node handled the request.
        if master_http_fallthrough {
            // Fall through to local HTTP execution below; request.model /
            // request.provider were rewritten to the HTTP failover target.
        } else if !cfg.cluster.master.can_execute {
            // All eligible nodes surfaced errors (e.g. quota on the requested
            // model, which each node now tries model-first before surfacing).
            // One final attempt on the first tried node, allowed to degrade
            // internally to free-forever, preserves an answer instead of a
            // generic busy error.
            if let Some(first) = &first_tried {
                registry.cluster.mark_inflight(&first.id, 1).await;
                let res = proxy_chat_to_node(&registry, &headers, &request, first, true).await;
                registry.cluster.mark_inflight(&first.id, -1).await;
                if let Ok(resp) = res {
                    if resp.status().is_success() {
                        return Ok(resp);
                    }
                }
            }
            return Err(AppError::ProviderError(
                "Semua node cluster sedang sibuk/tidak tersedia (master can_execute=false). Coba lagi nanti.".to_string(),
            ));
        } else if !master_http_fallthrough {
            // Legacy tail (can_execute=true masters): surface the last
            // worker result. FIX-MASTER-HTTP-FAILOVER: in http mode we
            // must instead fall through to local HTTP execution below —
            // returning "all cluster nodes failed" here was the 0.3.57 bug.
            if let Some(res) = final_res { return res; }
            return Err(AppError::ProviderError("all cluster nodes failed".to_string()));
        }
    }

    // Node/local execution admission limit (cluster max active sessions).
    // FIX-MASTER-HTTP-FAILOVER: master HTTP failover executes directly
    // against the upstream HTTP provider and must not consume (or be
    // rejected by) the local node execution slot.
    let _local_slot: Option<crate::cluster::LocalSlotGuard> = if master_http_fallthrough {
        None
    } else {
        match registry.cluster.try_acquire_local_slot_guard() {
            Some(g) => Some(g),
            None => {
                let max = registry.cluster.local_max_inflight();
                let cur = registry.cluster.local_inflight();
                return Err(AppError::QuotaExceeded {
                    reason: format!(
                        "Node ini sedang penuh: {} sesi aktif (maks {}). Request ditolak, coba node/master lain.",
                        cur, max
                    ),
                    scope: "node_capacity".to_string(),
                    reset_at: None,
                });
            }
        }
    };

    // FIX-QUOTA-ACCOUNTING: capture raw request size before any mutation and
    // resolve the authenticated key identity (also works when middleware is
    // bypassed in unit tests).
    let content_in_bytes = serde_json::to_string(&request)
        .map(|s| s.len() as u64).unwrap_or(0);
    // Capture original requested model for observability header comparison
    let requested_model = request.model.clone();
    let mut key_identity = crate::keystore::identity_from_headers(&headers);
    if key_identity.is_none() {
        if let Some(store) = crate::keystore::keystore() {
            if store.quota_config().enforce_anonymous {
                key_identity = Some(crate::keystore::KeyStore::anonymous_identity());
            }
        }
    }
    let request_started = Instant::now();

    // Spec validation (spec_tooling §7.1)
    if request.n.unwrap_or(1) > 1 {
        return Err(AppError::ToolError("n > 1 is not supported".to_string()));
    }
    if let Some(tools) = &request.tools {
        // Use the configurable `[bridge.limits] max_tools` ceiling instead of
        // a hard-coded 128. Operators with tool-heavy clients (AionUI MCP
        // catalogs) can raise it without a code change; fail-closed remains.
        let max_tools = registry.bridge_config.limits.max_tools;
        if let Err(message) = validate_tool_count(tools.len(), max_tools) {
            return Err(AppError::ToolError(message));
        }
        for t in tools {
            if t.r#type != "function" {
                return Err(AppError::UnsupportedToolType);
            }
        }
    }

    // tool_choice "none" => no tools exposed (chat_only)
    if request.tool_choice.as_ref().and_then(|v| v.as_str()) == Some("none") {
        request.tools = None;
    }

    // Resolve model alias (e.g., "gpt-4o" → "agg/opencode/beam-free").
    // FIX-MASTER-HTTP-FAILOVER: an explicitly pinned HTTP provider keeps
    // its model id verbatim — the legacy alias table would otherwise
    // remap "9router/free-forever" back to the CLI opencode provider.
    let explicit_http_provider = match &request.provider {
        Some(pid) => registry.is_http_provider(pid).await,
        None => false,
    };
    let resolved_model = if explicit_http_provider {
        request.model.clone()
    } else {
        registry.resolve_model_alias(&request.model)
    };
    if resolved_model != request.model {
        info!("Model alias resolved: {} -> {}", request.model, resolved_model);
    }

    let provider_id = match request.provider.clone() {
        Some(provider) => provider,
        None => registry
            .resolve_provider(&resolved_model)
            .await
            .ok_or_else(|| AppError::ModelNotFound(request.model.clone()))?,
    };

    // Update request.model to resolved model for downstream processing
    request.model = resolved_model.clone();

    // FIX-QUOTA-ACCOUNTING: enforce per-key/provider/model limits before any
    // provider work starts. The permit is released when this request (or its
    // spawned stream task) finishes, so concurrency is bounded in-process.
    let mut quota_permit = None;
    if let (Some(store), Some(identity)) = (crate::keystore::keystore(), key_identity.as_ref()) {
        if !identity.allows_provider(&provider_id) || !identity.allows_model(&resolved_model) {
            return Err(AppError::ScopeDenied(format!("provider={} model={}", provider_id, resolved_model)));
        }
        match store.check_quota(identity, &provider_id, &resolved_model, content_in_bytes) {
            Ok(permit) => quota_permit = permit,
            Err(d) => return Err(AppError::QuotaExceeded {
                reason: d.reason, scope: d.scope, reset_at: d.reset_at,
            }),
        }
    }

    // Fail fast: reject unavailable providers (missing binary, broken install)
    // before opening a stream that would only send keep-alives. Ollama served
    // over HTTP (`ollama_mode = "native"`) is exempt: its availability is the
    // Ollama server's responsibility, not the CLI's.
    let is_http_native = !registry.ollama_cli_mode
        && (provider_id == "ollama" || request.model.starts_with("ollama/"));
    if !is_http_native && !registry.as_ref().is_provider_available(&provider_id).await {
        return Err(AppError::ProviderUnavailable(provider_id));
    }

    let (reasoning_cfg, format, _source) = resolve_reasoning(&registry, &headers, &request);
    let is_stream = request.stream.unwrap_or(false);

    // Observability (spec §15): run id, mode, counters, headers.
    let run_id = uuid::Uuid::new_v4().to_string();
    let is_native = is_http_native;
    let known_ids: std::collections::HashSet<String> = registry
        .run_registry
        .get_known_tool_call_ids()
        .await;
    let classified = crate::run::classify(&request, &[], is_native, &known_ids);
    let mode = match &classified {
        crate::run::Classified::Native => "native",
        crate::run::Classified::Resume { .. } => "resume",
        crate::run::Classified::Replay { .. } => "replay",
        crate::run::Classified::NewBridge { .. } => "bridge",
        crate::run::Classified::NewChatOnly => "chat_only",
    };
    crate::metrics::init_metrics().mark_run_started();
    let input_msg_count = request.messages.len();
    let input_tool_count = request.tools.as_ref().map(|t| t.len()).unwrap_or(0);
    let input_tokens_est = (content_in_bytes / 4) as u64;
    info!(
        event = "run.start",
        run_id = %run_id,
        provider = %provider_id,
        model = %resolved_model,
        original_model = %request.model,
        mode = %mode,
        tools = input_tool_count,
        messages = input_msg_count,
        input_bytes = content_in_bytes,
        input_tokens_est = input_tokens_est
    );
    info!(
        event = "token.input",
        run_id = %run_id,
        provider = %provider_id,
        model = %resolved_model,
        input_bytes = content_in_bytes,
        input_tokens_est = input_tokens_est,
        messages = input_msg_count,
        tools = input_tool_count
    );
    let mut run_id_for_stream = Some(run_id.clone());
    let resume_mode = match mode {
        "resume" | "replay" => Some(mode),
        _ => None,
    };

    // FIX-QUOTA-FORWARDED-STREAM: a forwarded streaming request for a model
    // this node already knows is quota-disabled must fail as HTTP 429 BEFORE
    // any SSE bytes are emitted. Surfacing it as an SSE error event raced
    // the master's pre-commit buffer (the early role chunk looks meaningful
    // first) and leaked `quota-disabled` errors to the client. The master
    // treats 429 like other node failures: exclude this node and retry.
    if is_stream
        && provider_id == "opencode"
        && request.agentgate_from_cluster
        && !request.agentgate_allow_local_failover
        && registry.is_model_quota_disabled(&provider_id, &request.model).await
    {
        crate::metrics::init_metrics().record_error("quota_disabled", "forwarded_stream_guard");
        return Err(AppError::QuotaExceeded {
            reason: format!(
                "model '{}' (provider {}) is quota-disabled and no healthy alternative available",
                request.model, provider_id
            ),
            scope: "provider:model".to_string(),
            reset_at: None,
        });
    }

    if is_stream {
        let (tx, rx) = mpsc::channel::<Result<axum::response::sse::Event, axum::Error>>(128);
        let client_tool_names: Vec<String> = request
            .tools
            .as_ref()
            .map(|tools| tools.iter().map(|t| t.function.name.clone()).collect())
            .unwrap_or_default();
        let allow_unregistered_tools = registry.bridge_config.emit_unregistered_tools;
        let mut priority_tool_prefixes = registry.bridge_config.limits.priority_tool_prefixes.clone();
        for p in &registry.limits.priority_tool_prefixes {
            if !priority_tool_prefixes.iter().any(|x| x.eq_ignore_ascii_case(p)) {
                priority_tool_prefixes.push(p.clone());
            }
        }
        let registry_clone = registry.clone();
        let request_for_retry = request.clone();
        let (mut events, session_tool_names) = registry_clone
            .stream_run_events(&provider_id, request)
            .await;
        let ctx = ChunkContext::new(&resolved_model, client_tool_names, allow_unregistered_tools, session_tool_names, priority_tool_prefixes);
        let activity_via_reasoning = reasoning_cfg.activity_via_reasoning;
        let response_cfg = reasoning_cfg.clone();
        let stream_run_id = run_id_for_stream.take().unwrap_or_default();
        // FIX-QUOTA-ACCOUNTING: state carried into the stream task so usage is
        // recorded even when the client disconnects or the provider errors.
        let usage_provider = provider_id.clone();
        let usage_model = resolved_model.clone();
        let usage_mode = mode.to_string();
        let usage_identity = key_identity.clone();
        let usage_in_bytes = content_in_bytes;
        let usage_started = request_started;
        // Hold the concurrency slot for the whole stream, not just until the
        // SSE response headers are returned.
        let stream_quota_permit = quota_permit;
        let attempt_model_seed = resolved_model.clone();

        tokio::spawn(async move {
            let _quota_permit = stream_quota_permit;
            let mut attempt_model = attempt_model_seed;
            let mut usage_in = 0u64;
            let mut usage_out = 0u64;
            let mut usage_out_bytes = 0u64;
            let mut usage_error: Option<String> = None;
            // FIX-TRANSPORT-BUILD: this was a closure that immutably borrowed
            // usage_in/usage_out/usage_out_bytes while the stream loop mutates
            // them (E0506). A local macro expands at the call site and reads
            // the current values without holding a borrow across mutations.
                        macro_rules! record_stream_usage {
                ($error:expr) => {{
                    let error: Option<String> = $error;
                    let estimated = usage_in == 0 && usage_out == 0;
                    let (in_tokens, out_tokens) = if estimated {
                        ((usage_out_bytes / 4) as u64, 0u64)
                    } else {
                        (usage_in, usage_out)
                    };
                    let duration_ms = usage_started.elapsed().as_millis() as u64;
                    let status = if error.is_some() { "error" } else { "ok" };
                    record_request_usage(
                        usage_identity.as_ref(), &usage_provider, &usage_model, &usage_mode,
                        &stream_run_id, status, error.clone(),
                        duration_ms,
                        in_tokens, out_tokens, estimated,
                        usage_in_bytes, usage_out_bytes, true,
                    );
                    info!(
                        event = "token.output",
                        run_id = %stream_run_id,
                        provider = %usage_provider,
                        model = %usage_model,
                        prompt_tokens = in_tokens,
                        completion_tokens = out_tokens,
                        total_tokens = (in_tokens + out_tokens),
                        input_bytes = usage_in_bytes,
                        output_bytes = usage_out_bytes,
                        estimated = estimated,
                        duration_ms = duration_ms,
                        status = status,
                        error = ?error
                    );
                }};
            }
            let mut pipeline = ReasoningPipeline::new(&reasoning_cfg);
            let mut coalescer = Coalescer::with_settings(CoalescerSettings {
                flush_ms: reasoning_cfg.flush_ms,
                flush_bytes: reasoning_cfg.flush_bytes,
            });
            let mut writer = SseWriter::new(format, reasoning_cfg.null_content);

            // Early role chunk lowers time-to-first-byte and lets UIs show a
            // typing/thinking indicator (spec_reasoning §6.4).
            if reasoning_cfg.early_role_chunk {
                let _ = send_sse(
                    &tx,
                    &ctx.chunk(serde_json::json!({ "role": "assistant" }), None),
                )
                .await;
                // A comment also keeps intermediaries from buffering the
                // response while the CLI is still starting.
                let _ = tx
                    .send(Ok(axum::response::sse::Event::default().comment("ping")))
                    .await;
            }

            for event in pipeline.start() {
                emit_event(&tx, &ctx, &mut writer, event, activity_via_reasoning).await;
            }

            let mut ttft_start = Instant::now();
            let mut ttft_recorded = false;
            let mut first_token_retries: u32 = 0;
            let mut ticker = tokio::time::interval(Duration::from_millis(250));
            let mut last_heartbeat = Instant::now();
            let mut tool_calls_finished = false;
            // Fail fast on silence. A provider that never produces an event
            // (missing CLI, an upstream error the CLI never terminates after,
            // stuck process) used to keep this loop alive forever: the client
            // only ever saw `: keep-alive` comments and finally gave up with
            // "no response". Bound the silence and end the stream with an
            // explicit error chunk followed by `[DONE]`.
            //
            //  - before the first event: `defaults.first_token_timeout_secs`
            //    (agentgate.toml, default 300 s so cold CPU model loads fit)
            //  - after the first event: max silence, default 120 s
            //    (`defaults.stream_idle_timeout_secs`, env AGENTGATE_STREAM_IDLE_TIMEOUT_SECS overrides)
            let first_token_timeout = registry_clone.first_token_timeout;
            // Opencode is remote: cap the first-token wait so a hung CLI
            // spawn/upstream can retry on a fresh stream instead of burning
            // the whole cold-load budget in silence. Other providers keep
            // the configured budget untouched.
            let first_deadline = |retries_done: u32| -> Duration {
                if provider_id == "opencode" {
                    if retries_done == 0 {
                        first_token_timeout.min(Duration::from_secs(90))
                    } else {
                        first_token_timeout.min(Duration::from_secs(120))
                    }
                } else {
                    first_token_timeout
                }
            };
            let mut first_token_timer = Box::pin(tokio::time::sleep(first_deadline(0)));
            let idle_timeout = registry_clone.stream_idle_timeout;
            let mut last_provider_activity = Instant::now();
            let mut terminated_by_error = false;

            loop {
                tokio::select! {
                    // The client hung up (browser closed, curl killed, proxy
                    // dropped the body). Stop draining provider events and drop
                    // the receiver when this task returns: the provider-side
                    // stream then sees a closed channel and kills its CLI child
                    // instead of orphaning `ollama run` / `opencode` processes.
                    _ = tx.closed() => {
                        info!(
                            event = "stream.client_disconnected",
                            run_id = %stream_run_id
                        );
                        break;
                    }
                    event = events.recv() => {
                        match event {
                            Some(event) => {
                                last_provider_activity = Instant::now();
                                if !ttft_recorded {
                                    crate::metrics::init_metrics().observe_ttft(ttft_start.elapsed().as_millis() as u64);
                                    ttft_recorded = true;
                                }
                                let is_tool_calls = matches!(event, RunEvent::ToolCalls { .. });
                                let is_error = matches!(event, RunEvent::Error { .. });
                                // FIX-QUOTA-ACCOUNTING: token usage comes from the
                                // upstream usage event; bytes are accumulated from
                                // the produced content as a always-available proxy.
                                match &event {
                                    RunEvent::Usage { prompt_tokens, completion_tokens, .. } => {
                                        usage_in = *prompt_tokens as u64;
                                        usage_out = *completion_tokens as u64;
                                    }
                                    RunEvent::Text { text } | RunEvent::ReasoningDelta { text, .. } => {
                                        usage_out_bytes += text.len() as u64;
                                    }
                                    RunEvent::ToolCalls { calls } => {
                                        usage_out_bytes += serde_json::to_string(calls)
                                            .map(|s| s.len() as u64).unwrap_or(0);
                                    }
                                    RunEvent::Error { message, .. } => {
                                        usage_error = Some(message.clone());
                                    }
                                    _ => {}
                                }
                                let mut emitted_tool_calls: usize = 0;
                                for processed in pipeline.process(event) {
                                    for coalesced in coalescer.add_event(processed) {
                                        emitted_tool_calls += emit_event(&tx, &ctx, &mut writer, coalesced, activity_via_reasoning).await;
                                    }
                                }
                                if is_error {
                                    terminated_by_error = true;
                                    let _ = tx
                                        .send(Ok(axum::response::sse::Event::default().data("[DONE]")))
                                        .await;
                                    break;
                                }
                                if is_tool_calls {
                                    if emitted_tool_calls > 0 {
                                        tool_calls_finished = true;
                                        break;
                                    } else {
                                        // All tool calls were skipped (host/local MCP,
                                        // raw builtin, or unregistered). The CLI may
                                        // have executed them locally and will keep
                                        // emitting. Do NOT send stop/[DONE] or break —
                                        // that is what made prompting stop.
                                        tracing::warn!(
                                            "all tool_calls skipped/not forwarded; continuing stream"
                                        );
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                    _ = &mut first_token_timer, if !ttft_recorded => {
                        // Retry once on a fresh provider stream before giving
                        // up: silence this long is usually a hung CLI spawn or
                        // upstream, and only early role/keep-alive bytes have
                        // been sent so far. Dropping the receiver kills the
                        // hung CLI child via the provider-side closed-channel
                        // path.
                        if let Some(retry_model) = first_token_retry_model(&provider_id, &attempt_model, first_token_retries) {
                            first_token_retries += 1;
                            tracing::warn!(
                                event = "stream.first_token_retry",
                                run_id = %stream_run_id,
                                from_model = %attempt_model,
                                to_model = %retry_model,
                                attempt = first_token_retries,
                                "first token timeout; retrying once on a fresh provider stream"
                            );
                            drop(events);
                            let mut req_retry = request_for_retry.clone();
                            req_retry.model = retry_model.clone();
                            // ponytail: force_fresh_cli_session on reroute/retry. Add when opencode run supports full resume of partial CLI context.
                            // req_retry.agentgate_force_fresh_cli_session = true;
                            let (new_events, _stn) = registry_clone.stream_run_events(&provider_id, req_retry).await;
                            events = new_events;
                            pipeline = ReasoningPipeline::new(&reasoning_cfg);
                            coalescer = Coalescer::with_settings(CoalescerSettings {
                                flush_ms: reasoning_cfg.flush_ms,
                                flush_bytes: reasoning_cfg.flush_bytes,
                            });
                            for _ in pipeline.start() {}
                            attempt_model = retry_model;
                            ttft_start = Instant::now();
                            last_provider_activity = Instant::now();
                            first_token_timer = Box::pin(tokio::time::sleep(first_deadline(first_token_retries)));
                            continue;
                        }
                        // First token timeout fired before any event received
                        let error_msg = format!(
                            "provider '{}' did not produce first token within {} seconds",
                            provider_id, ttft_start.elapsed().as_secs()
                        );
                        // Emit as normal content warning, NOT a top-level JSON "error"
                        // object — some clients (Aionrs) misparse that as
                        // UNKNOWN_UPSTREAM_ERROR "without an HTTP status".
                        let _ = send_sse(&tx, &ctx.chunk(serde_json::json!({
                            "content": format!("\n\n⚠️ Warning: {}", error_msg)
                        }), None)).await;
                        let _ = send_sse(&tx, &ctx.chunk(serde_json::json!({}), Some("stop"))).await;
                        let _ = tx
                            .send(Ok(axum::response::sse::Event::default().data("[DONE]")))
                            .await;
                        terminated_by_error = true;
                        break;
                    }
                    _ = ticker.tick() => {
                        for event in pipeline.tick(Instant::now()) {
                            for coalesced in coalescer.add_event(event) {
                                emit_event(&tx, &ctx, &mut writer, coalesced, activity_via_reasoning).await;
                            }
                        }
                        // Keep-alive heartbeat to prevent intermediaries/clients
                        // from treating a long-running turn as a dead connection.
                        if last_heartbeat.elapsed() >= Duration::from_secs(10) {
                            let _ = tx
                                .send(Ok(axum::response::sse::Event::default().comment("keep-alive")))
                                .await;
                            last_heartbeat = Instant::now();
                        }
                        // Ongoing idle timeout after first token
                        if ttft_recorded && last_provider_activity.elapsed() >= idle_timeout {
                            let error_msg = format!(
                                "provider '{}' produced no output for {}s; stream idle timeout",
                                provider_id, idle_timeout.as_secs()
                            );
                            // Emit as normal content warning, NOT a top-level JSON "error"
                            // object — some clients (Aionrs) misparse that as
                            // UNKNOWN_UPSTREAM_ERROR "without an HTTP status".
                            let _ = send_sse(&tx, &ctx.chunk(serde_json::json!({
                                "content": format!("\n\n⚠️ Warning: {}", error_msg)
                            }), None)).await;
                            let _ = send_sse(&tx, &ctx.chunk(serde_json::json!({}), Some("stop"))).await;
                            let _ = tx
                                .send(Ok(axum::response::sse::Event::default().data("[DONE]")))
                                .await;
                            terminated_by_error = true;
                            break;
                        }
                    }
                }
            }

            // Error/timeout paths already emitted their terminal chunk(s) and [DONE].
            if terminated_by_error {
                if should_record_model_pin(false, tool_calls_finished, usage_in, usage_out) {
                    if let Some(sid) = request_for_retry.session_id.as_deref() {
                        registry_clone.model_pins.record(sid, &attempt_model, &usage_provider);
                    }
                }
                record_stream_usage!(usage_error.take().or_else(|| Some("stream_timeout".to_string())));
                crate::metrics::init_metrics().mark_run_ended();
                info!(event = "run.end", run_id = %stream_run_id, tool_calls = tool_calls_finished, terminated_by_error = true, prompt_tokens = usage_in, completion_tokens = usage_out, input_bytes = usage_in_bytes, output_bytes = usage_out_bytes);
                return;
            }

            // For a completed tool-calling turn, avoid flushing buffered
            // reasoning/activity after the tool_calls boundary; emit only the
            // terminal finish_reason and [DONE].
            if tool_calls_finished {
                let _ = send_sse(&tx, &ctx.chunk(serde_json::json!({}), Some("tool_calls"))).await;
            } else {
                for processed in pipeline.finish() {
                    for coalesced in coalescer.add_event(processed) {
                        emit_event(&tx, &ctx, &mut writer, coalesced, activity_via_reasoning).await;
                    }
                }
                for coalesced in coalescer.force_flush() {
                    emit_event(&tx, &ctx, &mut writer, coalesced, activity_via_reasoning).await;
                }
                for delta in writer.close_think() {
                    let _ = send_sse(&tx, &ctx.chunk(delta, None)).await;
                }
                // End-of-turn footer (visible in AionUI). Never emitted for tool_calls.
                let footer_enabled = std::env::var("AGENTGATE_TURN_FOOTER")
                    .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
                    .unwrap_or(true);
                if footer_enabled {
                    let session_id = request_for_retry.session_id.clone().unwrap_or_else(|| "-".to_string());
                    let node_id = registry_clone.config.read().await.cluster.node_id.clone();
                    let footer = format!(
                        "\n\n<div align=\"right\"><sub>{} | {} | {}</sub></div>",
                        session_id, node_id, attempt_model
                    );
                    let _ = send_sse(&tx, &ctx.chunk(serde_json::json!({ "content": footer }), None)).await;
                }
                let _ = send_sse(&tx, &ctx.chunk(serde_json::json!({}), Some("stop"))).await;
            }
            let _ = tx
                .send(Ok(axum::response::sse::Event::default().data("[DONE]")))
                .await;
            if should_record_model_pin(usage_error.is_none(), tool_calls_finished, usage_in, usage_out) {
                if let Some(sid) = request_for_retry.session_id.as_deref() {
                    registry_clone.model_pins.record(sid, &attempt_model, &usage_provider);
                }
            }
            record_stream_usage!(usage_error.take());
            crate::metrics::init_metrics().mark_run_ended();
            info!(event = "run.end", run_id = %stream_run_id, tool_calls = tool_calls_finished, prompt_tokens = usage_in, completion_tokens = usage_out, input_bytes = usage_in_bytes, output_bytes = usage_out_bytes);
        });

        let stream = ReceiverStream::new(rx);
        let mut res = Sse::new(stream).into_response();
        res.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        );
        if let Some(sid) = response_session_id.as_deref() {
            if let Ok(v) = HeaderValue::from_str(sid) {
                res.headers_mut().insert(axum::http::header::HeaderName::from_static("x-agentgate-session-id"), v);
            }
        }
        res.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
        res.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-agentgate-run"),
            HeaderValue::from_str(&run_id).unwrap_or_else(|_| HeaderValue::from_static("unknown")),
        );
        res.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-agentgate-mode"),
            HeaderValue::from_static(mode),
        );
        if mode == "replay" {
            res.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-agentgate-replay"),
                HeaderValue::from_static("1"),
            );
            res.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-agentgate-replay-reason"),
                HeaderValue::from_static("replay_fallback"),
            );
        }
        add_reasoning_headers(&mut res, format, &response_cfg, "block");

        Ok(res)
    } else {
        let session_id_for_footer = request.session_id.clone().unwrap_or_else(|| "-".to_string());
        let response = match tokio::time::timeout(registry.request_timeout, registry.chat_completion(request)).await {
            Ok(Ok(resp)) => {
                if let Some(mode_label) = resume_mode {
                    crate::metrics::init_metrics().record_resume(if mode_label == "replay" {
                        "replay"
                    } else {
                        "ok"
                    });
                }
                resp
            }
            Ok(Err(e)) => {
                if resume_mode.is_some() && e.code() == "tool_already_resolved" {
                    crate::metrics::init_metrics().record_resume("conflict");
                }
                let duration_ms = request_started.elapsed().as_millis() as u64;
                // FIX-QUOTA-ACCOUNTING: failed requests still count toward RPD.
                record_request_usage(
                    key_identity.as_ref(), &provider_id, &resolved_model, mode, &run_id,
                    "error", Some(e.code().to_string()),
                    duration_ms,
                    0, 0, false, content_in_bytes, 0, false,
                );
                crate::metrics::init_metrics().mark_run_ended();
                info!(event = "run.end", run_id = %run_id, status = "error", error_code = e.code(), provider = %provider_id, model = %resolved_model, duration_ms = duration_ms, input_bytes = content_in_bytes, output_bytes = 0u64);
                info!(event = "token.output", run_id = %run_id, provider = %provider_id, model = %resolved_model, prompt_tokens = 0u64, completion_tokens = 0u64, total_tokens = 0u64, input_bytes = content_in_bytes, output_bytes = 0u64, estimated = true, duration_ms = duration_ms, status = "error", error = %e);
                return Err(e);
            }
            Err(_) => {
                let duration_ms = request_started.elapsed().as_millis() as u64;
                record_request_usage(
                    key_identity.as_ref(), &provider_id, &resolved_model, mode, &run_id,
                    "error", Some("request_timeout".to_string()),
                    duration_ms,
                    0, 0, false, content_in_bytes, 0, false,
                );
                crate::metrics::init_metrics().mark_run_ended();
                info!(event = "run.end", run_id = %run_id, status = "error", error_code = "request_timeout", provider = %provider_id, model = %resolved_model, duration_ms = duration_ms, input_bytes = content_in_bytes, output_bytes = 0u64);
                info!(event = "token.output", run_id = %run_id, provider = %provider_id, model = %resolved_model, prompt_tokens = 0u64, completion_tokens = 0u64, total_tokens = 0u64, input_bytes = content_in_bytes, output_bytes = 0u64, estimated = true, duration_ms = duration_ms, status = "error", error = "request_timeout");
                return Err(AppError::Timeout);
            }
        };
        // Capture routed model BEFORE response is moved
        let routed_model = response.model.clone();
        let upstream_usage = response.usage.clone().unwrap_or_default();
        let has_tool_calls = response.choices.first()
            .and_then(|c| c.message.tool_calls.as_ref())
            .map(|t| !t.is_empty())
            .unwrap_or(false);
        let mut value = apply_non_stream_format(response, format, &reasoning_cfg);
        // End-of-turn footer for non-stream responses (not for tool_calls).
        let turn_footer_enabled = std::env::var("AGENTGATE_TURN_FOOTER")
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
            .unwrap_or(true);
        if turn_footer_enabled && !has_tool_calls {
            let node_id = registry.config.read().await.cluster.node_id.clone();
            let footer = format!(
                "\n\n<div align=\"right\"><sub>{} | {} | {}</sub></div>",
                session_id_for_footer, node_id, routed_model
            );
            if let Some(msg) = value.get_mut("choices").and_then(|c| c.get_mut(0)).and_then(|c| c.get_mut("message")) {
                if let Some(content) = msg.get_mut("content") {
                    if let Some(s) = content.as_str() {
                        *content = serde_json::Value::String(format!("{}{}", s, footer));
                    } else if content.is_null() {
                        *content = serde_json::Value::String(footer);
                    }
                }
            }
        }
        // FIX-QUOTA-ACCOUNTING: upstream usage wins; fall back to a chars/4
        // estimator and flag it so reports can distinguish the two.
        let content_out_bytes = serde_json::to_string(&value)
            .map(|s| s.len() as u64).unwrap_or(0);
        let estimated = upstream_usage.total_tokens == 0;
        let (input_tokens, output_tokens) = if estimated {
            ((content_out_bytes / 4) as u64, 0u64)
        } else {
            (upstream_usage.prompt_tokens as u64, upstream_usage.completion_tokens as u64)
        };
        record_request_usage(
            key_identity.as_ref(), &provider_id, &resolved_model, mode, &run_id,
            "ok", None, request_started.elapsed().as_millis() as u64,
            input_tokens, output_tokens, estimated,
            content_in_bytes, content_out_bytes, false,
        );
        crate::metrics::init_metrics().mark_run_ended();
        let duration_ms = request_started.elapsed().as_millis() as u64;
        info!(event = "run.end", run_id = %run_id, tool_calls = has_tool_calls, prompt_tokens = input_tokens, completion_tokens = output_tokens, input_bytes = content_in_bytes, output_bytes = content_out_bytes, estimated = estimated, duration_ms = duration_ms);
        info!(event = "token.output", run_id = %run_id, provider = %provider_id, model = %resolved_model, prompt_tokens = input_tokens, completion_tokens = output_tokens, total_tokens = (input_tokens + output_tokens), input_bytes = content_in_bytes, output_bytes = content_out_bytes, estimated = estimated, duration_ms = duration_ms);
        let mut res = Json(value).into_response();
        res.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-agentgate-run"),
            HeaderValue::from_str(&run_id).unwrap_or_else(|_| HeaderValue::from_static("unknown")),
        );
        res.headers_mut().insert(
            axum::http::header::HeaderName::from_static("x-agentgate-mode"),
            HeaderValue::from_static(mode),
        );
        // FIX-OBSERVABILITY: surface the actually-used model after reroute/fallback
        if routed_model != requested_model {
            res.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-agentgate-routed-model"),
                HeaderValue::from_str(&routed_model).unwrap_or_else(|_| HeaderValue::from_static("unknown")),
            );
        }
        if let Some(sid) = response_session_id.as_deref() {
            if let Ok(v) = HeaderValue::from_str(sid) {
                res.headers_mut().insert(axum::http::header::HeaderName::from_static("x-agentgate-session-id"), v);
            }
        }
        if mode == "replay" {
            res.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-agentgate-replay"),
                HeaderValue::from_static("1"),
            );
            res.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-agentgate-replay-reason"),
                HeaderValue::from_static("replay_fallback"),
            );
        }
        add_reasoning_headers(&mut res, format, &reasoning_cfg, "final");
        Ok(res)
    }
}

/// FIX-QUOTA-ACCOUNTING: persist one usage row + update metrics. Called from
/// both the stream and non-stream paths; a no-op when no key store is active.
fn record_request_usage(
    identity: Option<&crate::keystore::KeyIdentity>,
    provider: &str,
    model: &str,
    mode: &str,
    run_id: &str,
    status: &str,
    error_class: Option<String>,
    latency_ms: u64,
    input_tokens: u64,
    output_tokens: u64,
    tokens_estimated: bool,
    content_in_bytes: u64,
    content_out_bytes: u64,
    stream: bool,
) {
    let store = match crate::keystore::keystore() {
        Some(s) => s,
        None => return,
    };
    let total_tokens = input_tokens.saturating_add(output_tokens);
    store.record_usage(crate::keystore::UsageRecord {
        request_id: run_id.to_string(),
        ts: chrono::Utc::now().timestamp(),
        key_id: identity.map(|i| i.id.clone()).unwrap_or_else(|| "anonymous".to_string()),
        provider_id: provider.to_string(),
        model: model.to_string(),
        upstream_model: None,
        mode: mode.to_string(),
        status: status.to_string(),
        error_class,
        latency_ms,
        input_tokens,
        output_tokens,
        total_tokens,
        tokens_estimated,
        content_in_bytes,
        content_out_bytes,
        stream,
    });
}

fn add_reasoning_headers(
    res: &mut Response,
    format: ReasoningFormat,
    _cfg: &ReasoningConfig,
    granularity: &str,
) {
    let kind = if format == ReasoningFormat::None {
        ReasoningKind::Omitted
    } else {
        ReasoningKind::Raw
    };
    for (k, v) in reasoning_headers(format, kind, granularity) {
        if let (Ok(name), Ok(value)) = (
            axum::http::header::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            res.headers_mut().insert(name, value);
        }
    }
}

async fn send_sse(
    tx: &mpsc::Sender<Result<axum::response::sse::Event, axum::Error>>,
    data: &str,
) -> bool {
    tx.send(Ok(axum::response::sse::Event::default().data(data)))
        .await
        .is_ok()
}

async fn send_delta(
    tx: &mpsc::Sender<Result<axum::response::sse::Event, axum::Error>>,
    ctx: &ChunkContext,
    delta: serde_json::Value,
) {
    let _ = send_sse(tx, &ctx.chunk(delta, None)).await;
}

/// Split a string into chunks of at most `max_bytes` bytes, never splitting a
/// UTF-8 code point. Returns string slices in original order.
fn utf8_chunks(s: &str, max_bytes: usize) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let len = s.len();
    while start < len {
        let mut end = (start + max_bytes).min(len);
        while end > start && !s.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            // Should not happen when max_bytes >= 4, but advance by one char.
            if let Some(ch) = s[start..].chars().next() {
                end = start + ch.len_utf8();
            } else {
                break;
            }
        }
        out.push(&s[start..end]);
        start = end;
    }
    out
}

fn redact_windows_path_snippet(text: &str, max_len: usize) -> String {
    let mut snippet: String = text.chars().take(max_len).collect();
    if text.chars().count() > max_len {
        snippet.push_str("...");
    }
    snippet
}

fn find_windows_abs_path(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let b = bytes[i];
        // Drive letter path: C:\ or C:/
        if b.is_ascii_alphabetic() && i + 2 < len && bytes[i + 1] == b':' {
            let sep = bytes[i + 2];
            if sep == b'\\' || sep == b'/' {
                let prev_ok = if i == 0 { true } else {
                    let p = bytes[i - 1] as char;
                    p.is_whitespace() || matches!(p, '"' | '\'' | '`' | '=' | '(' | '[' | '{' | '>' | ';' | ',' | ':')
                };
                if prev_ok {
                    // capture a small snippet around the match
                    let start = i;
                    let mut end = i + 3;
                    while end < len {
                        let c = bytes[end];
                        if c == b'"' || c == b'\'' || c.is_ascii_whitespace() || c == b',' || c == b'}' || c == b']' {
                            break;
                        }
                        end += 1;
                        if end - start > 120 { break; }
                    }
                    return Some(text[start..end].to_string());
                }
            }
        }
        // UNC path: \\server\share or //server/share
        if i + 3 < len {
            let a = bytes[i];
            let b2 = bytes[i + 1];
            let c = bytes[i + 2];
            if ((a == b'\\' && b2 == b'\\') || (a == b'/' && b2 == b'/'))
                && (c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'-')
            {
                let start = i;
                let mut end = i + 3;
                while end < len {
                    let ch = bytes[end];
                    if ch == b'"' || ch == b'\'' || ch.is_ascii_whitespace() || ch == b',' || ch == b'}' || ch == b']' {
                        break;
                    }
                    end += 1;
                    if end - start > 120 { break; }
                }
                return Some(text[start..end].to_string());
            }
        }
        i += 1;
    }
    None
}

fn warn_windows_path_on_non_windows_gateway(tool_name: &str, args: &str) {
    if cfg!(windows) {
        return;
    }
    if let Some(path) = find_windows_abs_path(args) {
        let snippet = redact_windows_path_snippet(&path, 120);
        tracing::warn!(
            code = "windows_path_on_non_windows_gateway",
            tool = %tool_name,
            path_snippet = %snippet,
            "Tool args contain a Windows absolute path on a non-Windows gateway; path likely does not exist in the Linux session workdir. Do not auto-rewrite."
        );
    }
}

/// Normalize tool names for registry matching/emission.
/// AionUI/9router register MCP tools with bare names (`list_nodes`) or
/// `mcp__<server>__<tool>`. AgentGate previously emitted flattened names like
/// `vps_list_nodes`, which the client rejected as `Unknown tool`.
fn normalize_emitted_tool_name(name: &str) -> String {
    let mut s = name.trim();
    for prefix in [
        "mcp__vps-mcp_", "mcp__vps_", "vps-mcp_", "vps_mcp_", "ssh-vps_", "vps_",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if !rest.is_empty() { s = rest; break; }
        }
    }
    s.to_string()
}

/// Emits a single `RunEvent` as SSE chunks. Returns the number of tool calls
/// actually emitted to the client (0 for non-ToolCalls events). Callers use
/// this to avoid terminating a stream with `finish_reason:"tool_calls"` when
/// every tool call was dropped by fail-closed filtering.
async fn emit_event(
    tx: &mpsc::Sender<Result<axum::response::sse::Event, axum::Error>>,
    ctx: &ChunkContext,
    writer: &mut SseWriter,
    event: RunEvent,
    _activity_via_reasoning: bool,
) -> usize {
    match event {
        RunEvent::Text { text } => {
            let text = crate::reasoning::parser::scrub_tool_trace_text(&text);
            if text.is_empty() {
                return 0;
            }
            for delta in writer.text_deltas(&text) {
                send_delta(tx, ctx, delta).await;
            }
            0
        }
        RunEvent::ReasoningDelta { text, .. } => {
            let text = crate::reasoning::parser::scrub_tool_trace_text(&text);
            if text.is_empty() {
                return 0;
            }
            for delta in writer.reasoning_deltas(&text) {
                send_delta(tx, ctx, delta).await;
            }
            0
        }
        RunEvent::ReasoningEnd { .. } => {
            for delta in writer.reasoning_end_deltas() {
                send_delta(tx, ctx, delta).await;
            }
            0
        }
        RunEvent::Activity { label, .. } => {
            send_delta(tx, ctx, serde_json::json!({ "activity": label })).await;
            0
        }
        RunEvent::ToolCalls { calls } => {
            for delta in writer.close_think() {
                send_delta(tx, ctx, delta).await;
            }
            let mut emitted_index = 0usize;
            let mut dropped: Vec<String> = Vec::new();
            for call in calls.iter() {
                let name = call.function.name.clone();
                // Normalize once: stacked MCP prefixes (agentgate_agentgate_...)
                // and casing must not hide a legitimately registered tool.
                let normalized = normalize_emitted_tool_name(
                    &crate::bridge::BridgeServer::strip_mcp_tool_prefix(&name)
                ).to_ascii_lowercase();
                let all_names: Vec<String> = ctx.tool_names.iter()
                    .chain(ctx.session_tool_names.iter())
                    .cloned()
                    .collect();
                let registered_name = all_names.iter().find(|n| {
                    normalize_emitted_tool_name(
                        &crate::bridge::BridgeServer::strip_mcp_tool_prefix(n)
                    ).eq_ignore_ascii_case(&normalized)
                }).cloned();
                let registered = registered_name.is_some();
                // A CLI built-in (e.g. opencode's `Bash`) may be the local
                // equivalent of a client tool with a different name (AionUI
                // registers `ExecCommand`, GitHub Copilot registers `execute`).
                // Map it to the client-registered name instead of dropping it,
                // so the client can execute the call under a tool it knows.
                // Emit the exact name the client registered, so the tool_call
                // resolves in the client's registry (9router-style passthrough).
                let mut emitted_name = registered_name.clone().unwrap_or_else(|| name.clone());
                if !registered {
                    let aliases: &[&str] = match normalized.as_str() {
                        "bash" | "shell" | "execute" | "exec" =>
                            &["execcommand", "exec_command", "execute", "bash", "shell"],
                        "read" => &["read_file", "read"],
                        "write" => &["write_file", "write"],
                        "edit" => &["edit_file", "edit"],
                        "list" | "glob" => &["list_dir", "list", "glob"],
                        _ => &[],
                    };
                    if let Some(client_name) = aliases.iter().find_map(|alias| {
                        all_names.iter().find(|n| n.eq_ignore_ascii_case(alias)).cloned()
                    }) {
                        emitted_name = client_name.clone();
                        tracing::info!(tool = %name, mapped_to = %emitted_name,
                            "mapped CLI built-in tool to client-registered name");
                    }
                }
                let registered = registered || emitted_name != name;
                let registered = registered || ctx.priority_tool_prefixes.iter().any(|p| {
                    let p = p.to_ascii_lowercase();
                    normalized == p || normalized.starts_with(&p)
                });
                let blocked_builtin = matches!(normalized.as_str(),
                    "execute" | "bash" | "shell" | "write" | "read" | "edit" | "patch" | "list" | "glob"
                );
                if !registered {
                    if ctx.allow_unregistered_tools && !blocked_builtin {
                        tracing::warn!(
                            tool = %name,
                            blocked_builtin,
                            passthrough = ctx.allow_unregistered_tools,
                            "Emitting unregistered tool_call with warning (not in client tools[])"
                        );
                    } else {
                        // Not client-executable: host MCP tools (vps_*, ...)
                        // are executed locally by opencode via passthrough, and
                        // raw builtins are never safe to forward. Skip silently
                        // (no tool_call delta) but DO NOT push to `dropped`:
                        // treating this as fatal terminates the turn even though
                        // the CLI already executed the tool and will continue.
                        tracing::warn!(
                            tool = %name,
                            blocked_builtin,
                            "Skipping unregistered tool_call (not forwarded; likely host/local MCP); stream continues"
                        );
                        crate::metrics::init_metrics().record_guard_violation();
                        continue;
                    }
                }
                let index = emitted_index;
                emitted_index += 1;
                let mut args_owned = call.function.arguments.clone();
                // Normalize ExecCommand arg keys for AionUI client (expects `cmd`).
                // This is a catch-all guard for all provider paths (bridge/HTTP).
                let emitted_lower = emitted_name.trim().to_ascii_lowercase();
                let is_exec_like = matches!(emitted_lower.as_str(), "exec_command" | "execcommand" | "execute" | "bash" | "shell" | "sh" | "terminal");
                if is_exec_like {
                    if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&args_owned) {
                        if let Some(obj) = v.as_object_mut() {
                            if !obj.contains_key("cmd") {
                                for k in ["command", "command_line", "commandline", "code"] {
                                    if let Some(val) = obj.remove(k) {
                                        obj.insert("cmd".to_string(), val);
                                        break;
                                    }
                                }
                            }
                            // Guard: model sometimes emits JS/CodeMode inside ExecCommand/execute cmd/code.
                            if let Some(cmd_val) = obj.get("cmd").and_then(|x| x.as_str()) {
                                let s = cmd_val;
                                // NOTE: do NOT block Windows-path-on-Linux here. This SSE path forwards tool_calls
                                // to the client (AionUI/bridge client) which may execute them on a different OS.
                                // Node-local execution guards belong in the provider/bridge execution layer.
                                let looks_js = (s.contains("tools.") && (s.contains("await ") || s.contains("Promise.all(") || s.contains("run_command(") || s.contains("upload_file(") || s.contains("list_files(")))
                                    || s.contains("Promise.all(")
                                    || (s.contains("await ") && s.contains("search("))
                                    || ((s.contains("run_command(") || s.contains("upload_file(") || s.contains("download_file(") || s.contains("check_status(") || s.contains("list_dir(") || s.contains("service_mgmt(")) && (s.contains("({") || s.contains("await ") || s.contains("return ")));
                                if looks_js {
                                    let tname = emitted_name.trim().to_ascii_lowercase();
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
                                            args_owned = serde_json::to_string(&v).unwrap_or(args_owned);
                                        } else {
                                            // Rewrite mistaken execute/ExecCommand(JS) into the intended tool call.
                                            emitted_name = tool_name;
                                            args_owned = tool_args;
                                        }
                                    } else if is_codemode_execute && !is_shell_exec {
                                        // Legit OpenCode CodeMode execute: JS is expected here.
                                        // Don't block non-salvageable scripts (search/multi-step/control flow).
                                        args_owned = serde_json::to_string(&v).unwrap_or(args_owned);
                                    } else {
                                        let detected = crate::openai::tools::detect_js_tool_name(s);
                                        let msg = crate::openai::tools::codemode_error_message(&emitted_name, detected.as_deref());
                                        obj.insert("cmd".to_string(), serde_json::Value::String(crate::openai::tools::js_in_cmd_error(&msg)));
                                        args_owned = serde_json::to_string(&v).unwrap_or(args_owned);
                                    }
                                } else {
                                    args_owned = serde_json::to_string(&v).unwrap_or(args_owned);
                                }
                            } else {
                                args_owned = serde_json::to_string(&v).unwrap_or(args_owned);
                            }
                        }
                    }
                }
                // NOTE: OS-path/shell guards intentionally NOT applied here. This SSE path forwards
                // tool_calls to the client (AionUI/MCP bridge client) which executes them on the
                // client's OS, not the agentgate node's OS. Blocking here breaks bridged-client flows
                // (worked before 0.3.100). If node-local execution guarding is needed, apply it in
                // the provider/bridge execution layer instead.
                let args = args_owned.as_str();
                warn_windows_path_on_non_windows_gateway(&emitted_name, args);
                send_delta(tx, ctx, serde_json::json!({
                    "tool_calls": [{
                        "index": index,
                        "id": call.id,
                        "type": call.r#type,
                        "function": { "name": emitted_name, "arguments": "" }
                    }]
                })).await;
                for chunk in utf8_chunks(args, 512) {
                    send_delta(tx, ctx, serde_json::json!({
                        "tool_calls": [{
                            "index": index,
                            "function": { "arguments": chunk }
                        }]
                    })).await;
                }
            }
            if emitted_index == 0 && !dropped.is_empty() {
                // Non-fatal: never terminate a turn because a tool call was
                // skipped. The CLI may have executed it locally; stopping here
                // is what caused "prompting stops" for host MCP tools.
                let msg = format!(
                    "Agent requested tool(s) not registered by client: {}. Skipped (not forwarded).",
                    dropped.join(", ")
                );
                tracing::warn!(dropped_tools = %dropped.join(","), "{}", msg);
                let _ = send_sse(tx, &ctx.chunk(serde_json::json!({
                    "content": format!("\n\n⚠️ Warning: {}", msg)
                }), None)).await;
            }
            emitted_index
        }
        RunEvent::Usage { prompt_tokens, completion_tokens, total_tokens, .. } => {
            let chunk = serde_json::json!({
                "id": ctx.id,
                "object": "chat.completion.chunk",
                "created": ctx.created,
                "model": ctx.model,
                "choices": [],
                "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens, "total_tokens": total_tokens }
            });
            let _ = send_sse(tx, &chunk.to_string()).await;
            0
        }
        RunEvent::Error { message, .. } => {
            let (safe_message, _code) = crate::service::terminal_stream_error_surface(&message);
            let _ = send_sse(tx, &ctx.chunk(serde_json::json!({
                "content": format!("\n\n⚠️ Error: {}", safe_message)
            }), None)).await;
            let _ = send_sse(tx, &ctx.chunk(serde_json::json!({}), Some("error"))).await;
            0
        }
        RunEvent::ReasoningStart { .. } | RunEvent::Done { .. } => 0,
    }
}

fn apply_non_stream_format(
    response: crate::types::ChatCompletionResponse,
    format: ReasoningFormat,
    _cfg: &ReasoningConfig,
) -> serde_json::Value {
    let mut value = serde_json::to_value(response).unwrap_or_else(|_| serde_json::json!({}));
    let reasoning = value
        .get_mut("choices")
        .and_then(|c| c.get_mut(0))
        .and_then(|c| c.get_mut("message"))
        .and_then(|m| {
            let message = m.as_object_mut()?;
            let reasoning = message
                .remove("reasoning_content")
                .and_then(|r| r.as_str().map(|s| s.to_string()))
                .filter(|s| !s.is_empty());
            if let Some(reasoning) = reasoning.as_ref() {
                match format {
                    ReasoningFormat::ReasoningContent => {
                        message.insert(
                            "reasoning_content".to_string(),
                            serde_json::Value::String(reasoning.clone()),
                        );
                    }
                    ReasoningFormat::Reasoning => {
                        message.insert(
                            "reasoning".to_string(),
                            serde_json::Value::String(reasoning.clone()),
                        );
                    }
                    ReasoningFormat::Both => {
                        message.insert(
                            "reasoning_content".to_string(),
                            serde_json::Value::String(reasoning.clone()),
                        );
                        message.insert(
                            "reasoning".to_string(),
                            serde_json::Value::String(reasoning.clone()),
                        );
                    }
                    ReasoningFormat::ThinkTags => {
                        let content = message
                            .get("content")
                            .and_then(|c| c.as_str())
                            .unwrap_or("")
                            .to_string();
                        let wrapped = crate::reasoning::format::format_reasoning(
                            reasoning,
                            ReasoningFormat::ThinkTags,
                            ReasoningKind::Raw,
                        );
                        message.insert(
                            "content".to_string(),
                            serde_json::Value::String(format!(
                                "{}{}",
                                wrapped.think_tags, content
                            )),
                        );
                    }
                    ReasoningFormat::None | ReasoningFormat::Passthrough => {}
                }
            }
            Some(())
        });
    let _ = reasoning;
    value
}

async fn health_check() -> Json<serde_json::Value> {
    info!("Health check called");
    Json(serde_json::json!({"status": "ok"}))
}

/// Deprecated alias: POST /admin/provider -> POST /admin/providers.
async fn add_provider(
    State(_registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(request): Json<AddProviderRequest>,
) -> axum::response::Response {
    let id = request.id.clone();
    let payload = serde_json::json!({
        "id": id,
        "name": id,
        "base_url": request.base_url,
        "provider_kind": request.provider_kind,
        "mode": "auto",
    });
    let mut response = admin_api::add_provider(headers, Json(payload)).await;
    admin_api::deprecation_headers(&mut response, "/admin/providers");
    response
}

async fn add_key(
    State(_registry): State<Arc<ServiceRegistry>>,
    Json(request): Json<AddKeyRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    info!("Admin endpoint: add key for provider {:?}", request.provider);
    Ok(Json(serde_json::json!({"status": "ok", "provider": request.provider})))
}

/// Deprecated alias: POST /admin/key -> POST /admin/keys.
async fn legacy_add_key(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(request): Json<AddKeyRequest>,
) -> axum::response::Response {
    // FIX-KEYSTORE: delegate to the real lifecycle-backed create handler.
    let mut response = match crate::admin::legacy_add_key(State(registry), headers, Json(request)).await {
        Ok(v) => v.into_response(),
        Err(e) => e.into_response(),
    };
    admin_api::deprecation_headers(&mut response, "/admin/keys");
    response
}

/// Deprecated alias: POST /admin/proxy -> POST /admin/proxies.
/// The legacy shape is a URL probe, not a proxy config; keep it side-effect
/// free and redact credentials from the echoed target.
async fn proxy(
    State(_registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(request): Json<ProxyRequest>,
) -> axum::response::Response {
    if let Err(response) = admin_api::authorize(&headers) { return response; }
    let mut response = if crate::gateway::store::validate_http_url(&request.target, true).is_ok() {
        (
            axum::http::StatusCode::OK,
            Json(serde_json::json!({
                "status": "ok",
                "target": crate::gateway::store::redact_url(&request.target),
                "method": request.method,
            })),
        ).into_response()
    } else {
        admin_api::error_response(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_request",
            "target must be an http(s) URL",
        )
    };
    admin_api::deprecation_headers(&mut response, "/admin/proxies");
    response
}

async fn add_skill(
    State(_registry): State<Arc<ServiceRegistry>>,
    Json(request): Json<AddSkillRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    info!("Admin endpoint: add skill {}", request.name);
    Ok(Json(serde_json::json!({"status": "ok", "skill": request.name})))
}

async fn add_mcp(
    State(_registry): State<Arc<ServiceRegistry>>,
    Json(request): Json<AddMcpRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    info!("Admin endpoint: add MCP {}", request.name);
    Ok(Json(serde_json::json!({"status": "ok", "mcp": request.name})))
}

async fn bridge_mcp(
    State(registry): State<Arc<ServiceRegistry>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    // Reject browser Origin
    if headers.get("origin").is_some() {
        return (axum::http::StatusCode::FORBIDDEN, Json(serde_json::json!({"error":"origin not allowed"}))).into_response();
    }
    let session = match registry.bridge.get_session(&session_id).await {
        Some(s) => s,
        None => return (axum::http::StatusCode::NOT_FOUND, Json(serde_json::json!({"error":"session not found"}))).into_response(),
    };
    // Auth
    let token = headers.get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if !crate::bridge::BridgeServer::validate_token(&session, token) {
        return (axum::http::StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"invalid token"}))).into_response();
    }

    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = body.get("id").cloned();
    let params = body.get("params").cloned().unwrap_or(serde_json::json!({}));

    let result = match method {
        "initialize" => {
            let pv = params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("2025-06-18");
            let supported = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
            let negotiated = if supported.contains(&pv) { pv } else { "2025-06-18" };
            serde_json::json!({
                "protocolVersion": negotiated,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "agentgate-bridge", "version": env!("CARGO_PKG_VERSION") }
            })
        }
        "notifications/initialized" => {
            return (axum::http::StatusCode::ACCEPTED, Json(serde_json::json!({}))).into_response();
        }
        "notifications/cancelled" => {
            // P0-AUDIT seq1: cancel pending calls, stop run, kill CLI child/process tree,
            // cleanup temp/agentgate/sessions/{id}. Best-effort; always ACK.
            let _ = registry.bridge.cancel_session(&session_id).await;
            return (axum::http::StatusCode::ACCEPTED, Json(serde_json::json!({}))).into_response();
        }
        "ping" => serde_json::json!({}),
        "tools/list" => {
            let tools: Vec<serde_json::Value> = session.tools.iter().map(|t| serde_json::json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.parameters,
            })).collect();
            serde_json::json!({ "tools": tools })
        }
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
            let _args = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));

            // Normalize MCP-namespaced tool names (e.g. agentgate_glob / agentgate__glob)
            // back to the canonical tool registered in this session before whitelist/guard checks.
            let normalized_name = crate::bridge::BridgeServer::normalize_tool_name(&name, &session.tools);
            if normalized_name != name {
                info!(event = "tool.normalized", session = %session.session_id, original = %name, normalized = %normalized_name);
            }

            // Fail-closed (spec §13.1): tool harus ada di whitelist session ini.
            // Allow tools from injected list OR full catalog (dynamic catalog support).
            let in_injected = session.tools.iter().any(|t| t.name == normalized_name);
            let in_catalog = session.full_catalog.iter().any(|t| t.name == normalized_name);
            if !(in_injected || in_catalog) {
                info!(event = "guard.violation", session = %session.session_id, observed_tool = %name, normalized = %normalized_name);
                crate::metrics::init_metrics().record_guard_violation();
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!("tool_isolation_unavailable: {}", name),
                            "type": "invalid_request_error",
                            "code": "tool_isolation_unavailable",
                        }
                    })),
                ).into_response();
            }
            registry.bridge.record_tool_use(&session.session_id, &normalized_name).await;
            // Preflight isolation check (spec §13.2): verify guard is active for this bridge provider.
            if let Err(e) = registry.bridge.preflight_isolation_check(&normalized_name, &session.tools) {
                info!(event = "guard.violation", session = %session.session_id, observed_tool = %name, normalized = %normalized_name, reason = %e);
                crate::metrics::init_metrics().record_guard_violation();
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!("tool_isolation_unavailable: {}", e),
                            "type": "invalid_request_error",
                            "code": "tool_isolation_unavailable",
                        }
                    })),
                ).into_response();
            }

            // Preflight active probe (L3): validate against isolation config allowed_builtins
            let isolation = registry.bridge_config.isolation.clone();
            if let Err(e) = registry.bridge.preflight_client_tools(&session.tools, &isolation) {
                info!(event = "guard.violation", session = %session.session_id, observed_tool = %name, normalized = %normalized_name, reason = %e);
                crate::metrics::init_metrics().record_guard_violation();
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    Json(serde_json::json!({
                        "error": {
                            "message": format!("tool_isolation_unavailable: {}", e),
                            "type": "invalid_request_error",
                            "code": "tool_isolation_unavailable",
                        }
                    })),
                ).into_response();
            }

            // FIX-BUILTIN-TOOLS: agentgate built-in discovery tools (check_mcp_local,
            // skill_local) are executed locally inside the gateway and never forwarded
            // to the client. Return their result directly without holding/parking.
            if normalized_name == "check_mcp_local" || normalized_name == "skill_local" {
                let args = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));
                let result = crate::bridge::execute_builtin_tool(&normalized_name, &args).await;
                let resp = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
                return Json(resp).into_response();
            }

            // Dynamic catalog meta-tools: search full catalog / call any catalog tool.
            if normalized_name == "agentgate_search_tools" {
                let args = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));
                let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20).min(100) as usize;
                let results = registry.bridge.search_session_tools(&session.session_id, query, limit).await;
                let resp = serde_json::json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "content": [{ "type": "text", "text": serde_json::to_string(&serde_json::json!({"count": results.len(), "tools": results})).unwrap_or_else(|_| "{}".to_string()) }], "isError": false }
                });
                return Json(resp).into_response();
            }
            if normalized_name == "agentgate_call_tool" {
                let args = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));
                let target_name = args.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let target_args = args.get("arguments").cloned().unwrap_or(serde_json::json!({}));
                if target_name.is_empty() {
                    return Json(serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"agentgate_call_tool: missing 'name'"}],"isError":true}})).into_response();
                }
                let catalog = registry.bridge.get_full_catalog(&session.session_id).await;
                let normalized_target = crate::bridge::BridgeServer::normalize_tool_name(&target_name, &catalog);
                if !catalog.iter().any(|t| t.name == normalized_target) {
                    let resp = serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":format!("agentgate_call_tool: tool not in session catalog: {}", target_name)}],"isError":true}});
                    return Json(resp).into_response();
                }
                registry.bridge.record_tool_use(&session.session_id, &normalized_target).await;
                let mcp_id = id.as_ref().map(|v| v.to_string()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                info!(event = "bridge.call_held.proxy", mcp_req_id = %mcp_id, session = %session.session_id, tool = %normalized_target, via = "agentgate_call_tool");
                let hold_start = Instant::now();
                let tool_call_id = crate::openai::TOOL_CALL_ID_GENERATOR.lock().unwrap_or_else(|e| e.into_inner()).generate();
                registry.bridge.emit_tool_call_event(&session.session_id, serde_json::json!({"type":"tool_calls","calls":[{"id":tool_call_id.clone(),"type":"function","function":{"name":normalized_target.clone(),"arguments": target_args.to_string()}}]}));
                let res_json = match registry.bridge.hold_tool_call(mcp_id.clone(), session.session_id.clone(), None, Some(tool_call_id), normalized_target.clone(), registry.bridge_config.call_ttl_secs).await {
                    Ok(res) => { crate::metrics::init_metrics().observe_tool_wait(hold_start.elapsed().as_millis() as u64); serde_json::json!({"content":[{"type":"text","text":res.content.to_string()}],"isError":res.is_error}) }
                    Err(e) => { let e_str = e.to_string(); serde_json::json!({"content":[{"type":"text","text":e_str}],"isError":true}) }
                };
                return Json(serde_json::json!({"jsonrpc":"2.0","id":id,"result":res_json})).into_response();
            }

            let mcp_id = id.as_ref().map(|v| v.to_string()).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            info!(event = "bridge.call_held", mcp_req_id = %mcp_id, session = %session.session_id, tool = %normalized_name);
            let hold_start = Instant::now();
            // FIX-TOOL-ROUNDTRIP: surface the held MCP tool call to the client
            // stream. Previously this path only held the call and waited for
            // /_bridge/resolve, but the client never received a tool_calls
            // chunk (and had no way to learn the mcp_id), so the turn hung.
            let tool_call_id = crate::openai::TOOL_CALL_ID_GENERATOR.lock().unwrap_or_else(|e| e.into_inner()).generate();
            registry.bridge.emit_tool_call_event(
                &session.session_id,
                serde_json::json!({
                    "type": "tool_calls",
                    "calls": [{
                        "id": tool_call_id.clone(),
                        "type": "function",
                        "function": {
                            "name": normalized_name.clone(),
                            "arguments": _args.to_string()
                        }
                    }]
                }),
            );
            match registry.bridge.hold_tool_call(
                mcp_id.clone(),
                session.session_id.clone(),
                None,
                Some(tool_call_id),
                normalized_name.clone(),
                registry.bridge_config.call_ttl_secs,
            ).await {
                Ok(res) => {
                    crate::metrics::init_metrics().observe_tool_wait(hold_start.elapsed().as_millis() as u64);
                    serde_json::json!({
                        "content": [{ "type": "text", "text": res.content.to_string() }],
                        "isError": res.is_error
                    })
                }
                Err(e) => {
                // Handle Windows os error 5 / PermissionDenied with clear JSON instead of raw crash.
                let e_str = e.to_string();
                let is_permission_denied = e_str.contains("PermissionDenied")
                    || e_str.contains("os error 5")
                    || e_str.contains("access denied");
                let error_msg = if is_permission_denied {
                    format!("Read-folder access denied: {}", e_str)
                } else {
                    e_str
                };
                serde_json::json!({
                    "content": [{ "type": "text", "text": error_msg }],
                    "isError": true
                })
            }
            }
        }
        "resources/list" | "prompts/list" => serde_json::json!({ "items": [] }),
        _ => {
            let err = serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" } });
            return Json(err).into_response();
        }
    };

    let resp = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
    Json(resp).into_response()
}

async fn bridge_mcp_delete(
    State(registry): State<Arc<ServiceRegistry>>,
    Path(session_id): Path<String>,
) -> axum::http::StatusCode {
    // Idempotent teardown: drop the session and wake any held tools/call.
    registry.bridge.remove_session(&session_id).await;
    axum::http::StatusCode::OK
}

async fn bridge_resolve(
    State(registry): State<Arc<ServiceRegistry>>,
    Path(call_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::http::StatusCode;

    // Same browser-origin hardening as the MCP endpoint.
    if headers.get("origin").is_some() {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error":"origin not allowed"}))).into_response();
    }

    // A held call is bound to the session that issued it; only that session's
    // bearer token may resolve it.
    let pending_session_id = registry.bridge.pending_session_id(&call_id).await;
    let session = match pending_session_id.as_deref() {
        Some(session_id) => registry.bridge.get_session(session_id).await,
        None => None,
    };
    let session = match session {
        Some(session) => session,
        None => {
            if pending_session_id.is_some() {
                // FIX-HOLD-ORPHAN: issuing session is gone (e.g. client
                // disconnected mid-hold and the session was torn down).
                // Drop the orphaned pending entry and answer honestly
                // instead of a misleading already-resolved.
                let _ = registry.bridge.resolve_tool_call(&call_id, crate::bridge::ToolResult {
                    tool_call_id: call_id.clone(),
                    name: String::new(),
                    content: serde_json::json!({}),
                    is_error: true,
                }).await;
                tracing::warn!(event = "bridge.resolve.session_gone", call_id = %call_id, "tool result arrived after issuing session was removed");
                return (StatusCode::NOT_FOUND, Json(serde_json::json!({
                    "resolved": false,
                    "error": { "code": "session_gone" }
                }))).into_response();
            }
            tracing::warn!(event = "bridge.resolve.already_resolved", call_id = %call_id, "tool result for unknown or already-resolved call");
            return (StatusCode::NOT_FOUND, Json(serde_json::json!({
                "resolved": false,
                "error": { "code": "tool_already_resolved" }
            }))).into_response()
        }
    };

    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if !crate::bridge::BridgeServer::validate_token(&session, token) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"invalid token"}))).into_response();
    }

    let content = body.get("content").cloned().unwrap_or(serde_json::json!({}));
    let is_error = body.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
    let res = crate::bridge::ToolResult {
        tool_call_id: call_id.clone(),
        name: body.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        content,
        is_error,
    };
    let run_id_opt = registry.bridge.resolve_tool_call(&call_id, res).await;
    if run_id_opt.is_none() {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({
            "resolved": false,
            "error": { "code": "tool_already_resolved" }
        }))).into_response();
    }
    Json(serde_json::json!({ "resolved": true, "run_id": run_id_opt.flatten() })).into_response()
}





// stream idle timeout is plumbed from DefaultsConfig.stream_idle_timeout_secs
// (env AGENTGATE_STREAM_IDLE_TIMEOUT_SECS overrides) via ServiceRegistry.stream_idle_timeout.

#[cfg(test)]
mod auto_session_id_tests {
    use super::{derive_auto_session_id, master_http_failover_plan, should_record_model_pin};
    use crate::types::{ChatMessage, MessageRole};

    fn msg(role: MessageRole, content: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: Some(content.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn pin_recorded_on_disconnect_after_output() {
        // Clean ending always records.
        assert!(should_record_model_pin(true, false, 0, 0));
        // ACP pattern: client disconnects after tool_calls delivered
        // (usage error recorded) — pin must still record.
        assert!(should_record_model_pin(false, true, 0, 0));
        // Tokens consumed but stream errored afterwards — still an
        // effective (working) model for this session.
        assert!(should_record_model_pin(false, false, 120, 40));
        assert!(should_record_model_pin(false, false, 0, 5));
        // Nothing produced and stream errored: do not pin a model that
        // never demonstrably worked.
        assert!(!should_record_model_pin(false, false, 0, 0));
    }

    #[test]
    fn same_conversation_later_turns_match() {
        // Turn 1: system + first user. Turn 2/3 append assistant/tool/user —
        // the id must not change (choice A).
        let turn1 = vec![
            msg(MessageRole::System, "you are helpful"),
            msg(MessageRole::User, "fix the login bug"),
        ];
        let turn2 = vec![
            msg(MessageRole::System, "you are helpful"),
            msg(MessageRole::User, "fix the login bug"),
            msg(MessageRole::Assistant, "looking into it"),
            msg(MessageRole::User, "and add a test"),
        ];
        let turn3 = vec![
            msg(MessageRole::System, "you are helpful"),
            msg(MessageRole::User, "fix the login bug"),
            msg(MessageRole::Assistant, "adding test"),
            msg(MessageRole::Tool, "1 passed"),
            msg(MessageRole::User, "now commit it"),
        ];
        let id1 = derive_auto_session_id("aggate", None, &turn1);
        assert!(id1.starts_with("auto:"));
        assert_eq!(id1, derive_auto_session_id("aggate", None, &turn2));
        assert_eq!(id1, derive_auto_session_id("aggate", None, &turn3));
    }

    #[test]
    fn different_opening_differs_but_model_switch_keeps_session() {
        let a = vec![msg(MessageRole::User, "hello")];
        let b = vec![msg(MessageRole::User, "hallo")];
        assert_ne!(
            derive_auto_session_id("aggate", None, &a),
            derive_auto_session_id("aggate", None, &b)
        );
        // Model switch must not change session id (continuity across failover/reroute).
        assert_eq!(
            derive_auto_session_id("aggate", None, &a),
            derive_auto_session_id("opencode/muse-ember-1.1-free", None, &a)
        );
        // Same system prompt must not collapse different chats.
        let c1 = vec![
            msg(MessageRole::System, "shared system"),
            msg(MessageRole::User, "chat one"),
        ];
        let c2 = vec![
            msg(MessageRole::System, "shared system"),
            msg(MessageRole::User, "chat two"),
        ];
        assert_ne!(
            derive_auto_session_id("aggate", None, &c1),
            derive_auto_session_id("aggate", None, &c2)
        );
    }

    #[test]
    fn master_http_failover_plan_matrix() {
        // http mode + resolved provider → master executes HTTP failover.
        assert_eq!(
            master_http_failover_plan("http", Some("9router".into()), "9router/free-forever"),
            Some(("9router".to_string(), "9router/free-forever".to_string()))
        );
        // Case/whitespace tolerant; empty model derives "{pid}/free-forever".
        assert_eq!(
            master_http_failover_plan(" HTTP ", Some("9router".into()), "  "),
            Some(("9router".to_string(), "9router/free-forever".to_string()))
        );
        // No HTTP provider available → legacy worker degrade.
        assert_eq!(master_http_failover_plan("http", None, "9router/free-forever"), None);
        // Legacy modes never plan HTTP execution.
        assert_eq!(master_http_failover_plan("", Some("9router".into()), "x"), None);
        assert_eq!(master_http_failover_plan("node", Some("9router".into()), "x"), None);
    }

    #[test]
    fn empty_and_system_only_do_not_panic() {
        let empty = derive_auto_session_id("m", None, &[]);
        assert_eq!(empty, derive_auto_session_id("m", None, &[]));
        let sys_only = vec![msg(MessageRole::System, "s")];
        assert_eq!(
            derive_auto_session_id("m", None, &sys_only),
            derive_auto_session_id("m", None, &sys_only)
        );
        assert_ne!(empty, derive_auto_session_id("m", None, &sys_only));
    }
}

#[cfg(test)]
mod tool_limit_tests {
    use super::validate_tool_count;

    #[test]
    fn tool_count_uses_configured_ceiling() {
        // 129 tools must pass when the operator raises max_tools above 128.
        assert!(validate_tool_count(129, 256).is_ok());
        assert!(validate_tool_count(256, 256).is_ok());
    }

    #[test]
    fn tool_count_fail_closed_with_actionable_message() {
        let err = validate_tool_count(129, 128).unwrap_err();
        assert!(err.starts_with("too_many_tools (129 > 128"));
        assert!(err.contains("max_tools"));
        assert!(validate_tool_count(128, 128).is_ok());
    }
}

#[cfg(test)]
mod sse_tool_arg_chunking_tests {
    use super::utf8_chunks;

    #[test]
    fn utf8_chunks_never_split_multibyte_char_at_boundary() {
        // Regression for ExecCommand/code truncation: a 512-byte raw chunk
        // boundary landed inside '€' (3 bytes), and from_utf8(...).unwrap_or("")
        // dropped that chunk silently.
        let prefix = "a".repeat(511);
        let suffix = "b".repeat(20);
        let args = format!("{prefix}€{suffix}");
        assert_eq!("€".len(), 3);
        assert!(args.as_bytes().len() > 512);

        let chunks = utf8_chunks(&args, 512);
        assert!(!chunks.is_empty());
        for c in &chunks {
            assert!(c.len() <= 512, "chunk exceeds max bytes: {}", c.len());
            assert!(std::str::from_utf8(c.as_bytes()).is_ok());
        }
        let joined: String = chunks.concat();
        assert_eq!(joined, args, "arguments must round-trip without loss");
        assert!(joined.contains('€'));
    }

    #[test]
    fn utf8_chunks_handles_exact_boundary_and_empty() {
        assert!(utf8_chunks("", 512).is_empty());
        let s = "abc";
        assert_eq!(utf8_chunks(s, 512), vec!["abc"]);
        let s = "a".repeat(512);
        let chunks = utf8_chunks(&s, 512);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 512);
        let s = "a".repeat(513);
        let chunks = utf8_chunks(&s, 512);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 512);
        assert_eq!(chunks[1].len(), 1);
    }
}

#[cfg(test)]
mod windows_path_warning_tests {
    use super::{find_windows_abs_path, warn_windows_path_on_non_windows_gateway};

    #[test]
    fn detects_drive_letter_paths() {
        assert_eq!(find_windows_abs_path(r#"{"path":"C:\Users\EDN\file.txt"}"#).as_deref(), Some(r"C:\Users\EDN\file.txt"));
        assert_eq!(find_windows_abs_path(r#"{"path":"D:/work/repo"}"#).as_deref(), Some("D:/work/repo"));
    }

    #[test]
    fn detects_unc_paths() {
        assert_eq!(find_windows_abs_path(r#"\\server\share\dir"#).as_deref(), Some(r"\\server\share\dir"));
        assert_eq!(find_windows_abs_path("//server/share/dir").as_deref(), Some("//server/share/dir"));
    }

    #[test]
    fn ignores_linux_paths() {
        assert!(find_windows_abs_path(r#"{"path":"/home/user/file.txt"}"#).is_none());
        assert!(find_windows_abs_path(r#"{"cmd":"ls -la /tmp"}"#).is_none());
        assert!(find_windows_abs_path("no path here").is_none());
    }

    #[test]
    fn warn_does_not_mutate_args() {
        let original = r#"{"command":"type C:\\Users\\EDN\\secret.txt"}"#.to_string();
        let mut args = original.clone();
        warn_windows_path_on_non_windows_gateway("ExecCommand", &args);
        // Function takes &str and has no way to mutate; this asserts the value is unchanged.
        assert_eq!(args, original);
        let _ = &mut args;
    }

    #[test]
    fn first_token_retry_matrix() {
        assert_eq!(
            super::first_token_retry_model("opencode", "opencode/iceman-free", 0).as_deref(),
            Some("opencode/9router/free-forever")
        );
        assert_eq!(
            super::first_token_retry_model("opencode", "opencode/9router/free-forever", 0).as_deref(),
            Some("opencode/9router/free-forever")
        );
        assert_eq!(super::first_token_retry_model("opencode", "opencode/iceman-free", 1), None);
        assert_eq!(super::first_token_retry_model("ollama", "llama3", 0), None);
    }
}







/// Model to retry with after a first-token timeout on a streaming call, or
/// None when no retry should happen (already retried, or a non-opencode
/// provider whose configured cold-load budget is respected as-is). On retry
/// the hung CLI stream is dropped (killing its child) and a fresh stream is
/// started: free-forever unless already there, where a fresh spawn clears
/// transient startup hangs.
fn first_token_retry_model(provider_id: &str, attempt_model: &str, retries_done: u32) -> Option<String> {
    if retries_done > 0 || provider_id != "opencode" {
        return None;
    }
    if attempt_model.contains("free-forever") || attempt_model.contains("free_forever") {
        Some(attempt_model.to_string())
    } else {
        Some("opencode/9router/free-forever".to_string())
    }
}

fn cluster_auth_ok(headers: &HeaderMap, cfg: &crate::config::Config) -> bool {
    // If no tokens configured, allow (local/dev). In production set tokens.
    let join = cfg.cluster.join_token.as_deref().unwrap_or("").trim();
    let node = cfg.cluster.node_auth_token.as_deref().unwrap_or("").trim();
    if join.is_empty() && node.is_empty() { return true; }
    let auth = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    let token = auth.strip_prefix("Bearer ").unwrap_or("").trim();
    if token.is_empty() { return false; }
    (!join.is_empty() && token == join) || (!node.is_empty() && token == node)
}

fn portal_or_cluster_auth_ok(headers: &HeaderMap, cfg: &crate::config::Config) -> (bool, bool) {
    // Returns (authed, needs_csrf)
    if let Some(session_data) = crate::portal::get_session_data_from_headers(headers) {
        if session_data.scopes.iter().any(|s| s == "admin" || s == "*") {
            return (true, true);
        }
    }
    if cluster_auth_ok(headers, cfg) {
        return (true, false);
    }
    (false, false)
}

fn auth_update_all(headers: &HeaderMap, cfg: &crate::config::Config) -> Result<(), AppError> {
    let (ok, needs_csrf) = portal_or_cluster_auth_ok(headers, cfg);
    if !ok {
        return Err(AppError::Unauthorized);
    }
    if needs_csrf && !is_csrf_ok(headers) {
        return Err(AppError::Forbidden("Invalid CSRF token".to_string()));
    }
    Ok(())
}

// ── Portal dashboard handlers (§3–§7) ────────────────────────────────────────

/// Serve the embedded single-file portal SPA (see web/portal.html).
async fn portal_index() -> impl IntoResponse {
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::response::Html(include_str!("../web/portal.html")),
    )
}

fn portal_request_is_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

/// POST /auth/login — exchange an admin API key for a bounded portal session.
async fn auth_login(
    State(_registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(body): Json<JsonValue>,
) -> Result<impl IntoResponse, AppError> {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let body_key = body.get("api_key").and_then(|v| v.as_str()).map(str::trim);
    let token = bearer.or(body_key).unwrap_or("");
    if token.is_empty() || !crate::portal::validate_login_token(token) {
        return Err(AppError::Unauthorized);
    }
    let session_id = crate::portal::new_session(token.to_string());
    let cookie = crate::portal::set_portal_cookie(&session_id, portal_request_is_https(&headers));
    let mode = crate::portal::auth_mode_string(&crate::portal::auth_mode_for_token(token)).to_string();
    Ok((
        [(axum::http::header::SET_COOKIE, cookie)],
        Json(serde_json::json!({"ok": true, "auth_mode": mode})),
    ))
}

/// POST /auth/logout — drop the server-side session and clear the cookie.
async fn auth_logout(headers: HeaderMap) -> impl IntoResponse {
    if let Some(sid) = crate::portal::portal_session_id_from_headers(&headers) {
        crate::portal::delete_session(&sid);
    }
    (
        [(axum::http::header::SET_COOKIE, crate::portal::delete_portal_cookie(portal_request_is_https(&headers)))],
        Json(serde_json::json!({"ok": true})),
    )
}

/// GET /auth/me — session summary for the portal UI.
async fn auth_me(headers: HeaderMap) -> Result<Json<serde_json::Value>, AppError> {
    let session = crate::portal::get_session_data_from_headers(&headers).ok_or(AppError::Unauthorized)?;
    Ok(Json(serde_json::json!({
        "session_id": session.session_id,
        "auth_mode": crate::portal::auth_mode_string(&session.auth_mode),
        "scopes": session.scopes,
        "expires_at": session.expires_at,
    })))
}

/// GET /internal/cluster/events — SSE feed for the animated traffic view.
/// Sends a `node-snapshot` immediately, then routing/update events, with a
/// keep-alive comment every 15s so proxies do not idle out the connection.
async fn cluster_events_sse(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
) -> Result<Sse<impl futures::Stream<Item = Result<axum::response::sse::Event, axum::Error>>>, AppError> {
    let cfg = registry.config.read().await.clone();
    let (authed, _csrf) = portal_or_cluster_auth_ok(&headers, &cfg);
    if !authed {
        return Err(AppError::Unauthorized);
    }
    let nodes = registry.cluster.list_nodes().await;
    let snapshot = serde_json::json!({
        "event": "node-snapshot",
        "ts": chrono::Utc::now().to_rfc3339(),
        "nodes": nodes,
    });
    let mut rx = crate::portal::subscribe_events();
    let stream = async_stream::stream! {
        // All frames are sent as default `message` events with the frame kind
        // inside the JSON payload (`event`), so a plain `EventSource.onmessage`
        // handler receives every frame — named SSE events would never reach it.
        yield Ok::<_, axum::Error>(
            axum::response::sse::Event::default()
                .json_data(snapshot)
                .unwrap_or_else(|_| axum::response::sse::Event::default().comment("snapshot-serialize-failed")),
        );
        let mut keepalive = tokio::time::interval(Duration::from_secs(15));
        keepalive.tick().await; // consume the immediate first tick
        loop {
            tokio::select! {
                recv = rx.recv() => match recv {
                    Ok(event) => {
                        yield Ok(axum::response::sse::Event::default()
                            .json_data(event)
                            .unwrap_or_else(|_| axum::response::sse::Event::default().comment("event-serialize-failed")));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(lagged = n, "portal sse receiver lagged; asking client to resync");
                        yield Ok(axum::response::sse::Event::default()
                            .json_data(serde_json::json!({
                                "event": "resync",
                                "ts": chrono::Utc::now().to_rfc3339(),
                            }))
                            .unwrap_or_else(|_| axum::response::sse::Event::default().comment("resync-serialize-failed")));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = keepalive.tick() => {
                    yield Ok(axum::response::sse::Event::default().comment("keep-alive"));
                }
            }
        }
    };
    Ok(Sse::new(stream))
}

fn pick_artifact<'a>(
    artifacts: &'a std::collections::HashMap<String, String>,
    platform: &str,
) -> Option<&'a String> {
    let p = platform.to_ascii_lowercase();
    let want = if p.contains("win") { "win" } else { "linux" };
    // Prefer exact-ish keys (`windows_x64`, `linux-x86_64`), fall back to a
    // bare platform key (`windows`, `linux`).
    artifacts
        .iter()
        .find(|(k, _)| k.to_ascii_lowercase().contains(want))
        .map(|(_, v)| v)
}

/// A version may only ever name a direct child of the release dir: same
/// charset rule as `GET /admin/releases/:version`, plus no dot segments.
fn valid_release_version(v: &str) -> bool {
    !v.is_empty()
        && !v.starts_with('.')
        && !v.contains("..")
        && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
}

/// Load update artifacts from disk. Searches `[cluster] release_dir` then
/// `[cluster] version_dir` (versi-update dir) for each artifact so a `.md`
/// marker in versi-update works even when binaries live in release_dir (or
/// alongside). Same `<version>` / `<version>.exe` naming as
/// `GET /admin/releases/:version`. A bare `<version>.md` descriptor alone is
/// NOT updatable (no binary to push).
fn load_disk_artifacts(
    cfg: &crate::config::Config,
    version: &str,
) -> Result<std::collections::HashMap<String, String>, AppError> {
    if !valid_release_version(version) {
        return Err(AppError::BadRequest(format!("invalid version: {version}")));
    }
    let mut dirs: Vec<String> = Vec::new();
    for cand in [&cfg.cluster.version_dir, &cfg.cluster.release_dir] {
        if let Some(d) = cand {
            let t = d.trim();
            if !t.is_empty() && !dirs.iter().any(|x| x == t) {
                dirs.push(t.to_string());
            }
        }
    }
    // Default dir for node-ai versi-update workflow when not configured.
    if dirs.is_empty() {
        for d in ["/project-ai/agentgate/versi-update", "/opt/agentgate/versi-update"] {
            if std::path::Path::new(d).is_dir() {
                dirs.push(d.to_string());
                break;
            }
        }
    }
    if dirs.is_empty() {
        return Err(AppError::BadRequest(
            "no artifacts uploaded and no [cluster] release_dir/version_dir configured on the master".to_string(),
        ));
    }
    use base64::Engine as _;
    let mut artifacts: std::collections::HashMap<String, String> = Default::default();
    for (key, filename) in [("linux_x86_64", version.to_string()), ("windows_x64", format!("{version}.exe"))] {
        for dir in &dirs {
            let path = std::path::Path::new(dir).join(&filename);
            if path.is_file() {
                let bytes = std::fs::read(&path)
                    .map_err(|e| AppError::ProviderError(format!("read release artifact {}: {e}", path.display())))?;
                if !bytes.is_empty() {
                    let sha = crate::cluster::sha256_hex(&bytes);
                    info!(event = "cluster.update_all.disk_artifact", version = %version, artifact = %filename, dir = %dir, size_bytes = bytes.len(), sha256 = %sha, "loaded release artifact from disk for update-all");
                    artifacts.insert(key.to_string(), base64::engine::general_purpose::STANDARD.encode(bytes));
                    break;
                }
            }
        }
    }
    if artifacts.is_empty() {
        return Err(AppError::BadRequest(format!(
            "no binary for version {version} in {} (expected files `{version}` and/or `{version}.exe`; a .md descriptor alone cannot be pushed) — add the binary there or upload it in the portal",
            dirs.join(", ")
        )));
    }
    Ok(artifacts)
}

#[cfg(test)]
mod release_version_tests {
    use super::valid_release_version;
    #[test]
    fn plain_versions_pass_and_traversal_fails() {
        assert!(valid_release_version("0.3.82"));
        assert!(!valid_release_version(""));
        assert!(!valid_release_version(".."));
        assert!(!valid_release_version("../0.3.82"));
        assert!(!valid_release_version("0.3.82/exe"));
        assert!(!valid_release_version(".hidden"));
    }
}

/// Master-side orchestration for "update all nodes" (§7).
///
/// Accepts both wire formats:
///   * JSON `{version, artifacts:{platform: base64}}` (portal one-click
///     update: per-platform artifact so Windows gets the .exe). `artifacts`
///     may be omitted/empty: the master then loads `<version>` /
///     `<version>.exe` from `[cluster] release_dir`/`version_dir` on disk
///     (the portal "versi-update" flow — drop files, pick version, click).
///   * raw binary body + `x-update-version`/`x-update-sha256` headers
///     (scripted pushes, one binary for every node)
///
/// Runs sequentially in the background; progress streams over
/// `GET /internal/cluster/events` as `update.progress` / `update.done`.
async fn cluster_master_update_all(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    if cfg.cluster.mode != "master" {
        return Err(AppError::ProviderError(
            "update-all accepted only on master".to_string(),
        ));
    }
    auth_update_all(&headers, &cfg)?;

    let is_json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("json"))
        .unwrap_or_else(|| body.first() == Some(&b'{'));

    let (run_version, artifacts, raw_binary) = if is_json {
        let req: UpdateAllRequest = serde_json::from_slice(&body)
            .map_err(|e| AppError::BadRequest(format!("invalid update-all JSON: {e}")))?;
        let version = req.version.trim().to_string();
        if version.is_empty() {
            return Err(AppError::BadRequest("missing version".to_string()));
        }
        let mut artifacts = req.artifacts.unwrap_or_default();
        if artifacts.is_empty() {
            // One-click path: no browser upload, master loads `<version>` /
            // `<version>.exe` from release_dir/version_dir on disk.
            artifacts = load_disk_artifacts(&cfg, &version)?;
        }
        (version, artifacts, None)
    } else {
        let version = headers
            .get("x-update-version")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_string();
        if version.is_empty() {
            return Err(AppError::BadRequest(
                "missing x-update-version header".to_string(),
            ));
        }
        if body.is_empty() {
            return Err(AppError::BadRequest("empty binary body".to_string()));
        }
        (version, std::collections::HashMap::new(), Some(body))
    };

    let all = registry.cluster.list_nodes().await;
    let targets: Vec<crate::cluster::NodeRecord> = all
        .into_iter()
        .filter(|n| n.id != cfg.cluster.node_id && n.id != cfg.cluster.master.self_node_id)
        .collect();
    if targets.is_empty() {
        return Err(AppError::BadRequest("no eligible nodes to update".to_string()));
    }
    let total = targets.len();
    let registry_clone = registry.clone();
    let cfg_clone = cfg.clone();
    crate::portal::reset_update_all_cancel();
    let task_version = run_version.clone();
    tokio::spawn(async move {
        for (i, node) in targets.iter().enumerate() {
            let idx = i + 1;
            let done_progress = idx as f32 / total.max(1) as f32;
            let start_progress = (idx - 1) as f32 / total.max(1) as f32;
            let emit = |state: String, p: f32| {
                crate::portal::emit_update_progress(&crate::portal::UpdateProgress {
                    run_version: task_version.clone(),
                    node_id: node.id.clone(),
                    index: idx,
                    total,
                    state,
                    progress: p,
                });
            };
            if crate::portal::is_update_all_cancelled() {
                emit("cancelled".to_string(), start_progress);
                continue;
            }
            if node.version.as_deref() == Some(task_version.as_str()) {
                emit("skipped".to_string(), done_progress);
                continue;
            }
            let bytes = if let Some(raw) = &raw_binary {
                Some(raw.to_vec())
            } else {
                let platform = node
                    .platform
                    .clone()
                    .unwrap_or_else(|| std::env::consts::OS.to_string());
                match pick_artifact(&artifacts, &platform) {
                    Some(b64) => {
                        use base64::Engine as _;
                        base64::engine::general_purpose::STANDARD
                            .decode(b64.trim())
                            .ok()
                            .filter(|b| !b.is_empty())
                    }
                    None => None,
                }
            };
            let Some(bytes) = bytes else {
                let platform = node.platform.clone().unwrap_or_default();
                emit(
                    format!("failed: no usable artifact for platform {platform}"),
                    done_progress,
                );
                continue;
            };
            emit("draining".to_string(), start_progress);
            match master_push_one(&registry_clone, &cfg_clone, &node.id, &task_version, bytes).await {
                Ok((state, msg)) => {
                    info!(event = "cluster.update_all.node", node_id = %node.id, state = %state, message = %msg, "update-all node finished");
                    emit(state, done_progress);
                }
                Err(e) => emit(format!("failed: {e}"), done_progress),
            }
        }
        crate::portal::emit_cluster_event(serde_json::json!({
            "event": "update.done",
            "ts": chrono::Utc::now().to_rfc3339(),
            "run_version": task_version,
            "total": total,
        }));
    });
    Ok(Json(serde_json::json!({
        "ok": true,
        "message": "update-all initiated",
        "run_version": run_version,
        "total_nodes": total,
    })))
}

/// POST /internal/cluster/update-all/cancel — cooperative cancel between nodes.
async fn cluster_master_update_all_cancel(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    if cfg.cluster.mode != "master" {
        return Err(AppError::ProviderError("update-all cancel accepted only on master".to_string()));
    }
    auth_update_all(&headers, &cfg)?;
    crate::portal::cancel_update_all();
    Ok(Json(serde_json::json!({"ok": true, "cancelled": true})))
}

/// Push one node's binary and wait for it to come back on `version`.
/// Returns (state, message): state is "ok" or "manual_action_required"
/// (Windows staging `.new` needs an operator/launcher swap + restart).
async fn master_push_one(
    registry: &Arc<ServiceRegistry>,
    cfg: &crate::config::Config,
    node_id: &str,
    version: &str,
    bytes: Vec<u8>,
) -> Result<(String, String), String> {
    let sha = crate::cluster::sha256_hex(&bytes);
    let before = cluster_drain_wait_idle(registry, node_id, 120)
        .await
        .map_err(|e| format!("drain failed: {e}"))?;
    let is_windows = before
        .platform
        .as_deref()
        .map(|p| p.to_ascii_lowercase().contains("win"))
        .unwrap_or(false);
    let token = crate::cluster::cluster_bearer_token(cfg);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| format!("update client error: {e}"))?;
    let mut rb = client
        .post(format!("{}/internal/cluster/update-binary", before.url.trim_end_matches('/')))
        .header("x-update-version", version)
        .header("x-update-sha256", &sha)
        .body(reqwest::Body::from(bytes));
    if let Some(t) = &token {
        rb = rb.bearer_auth(t);
    }
    match rb.send().await {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => {
            let st = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            registry.cluster.set_drained(node_id, false).await;
            return Err(format!("node rejected update: HTTP {st} {}", txt.chars().take(300).collect::<String>()));
        }
        Err(e) => {
            registry.cluster.set_drained(node_id, false).await;
            return Err(format!("update call failed: {e}; node undrained"));
        }
    }
    if is_windows {
        registry.cluster.set_drained(node_id, false).await;
        return Ok((
            "manual_action_required".to_string(),
            "binary staged as <exe>.new; swap it and restart the NSSM service".to_string(),
        ));
    }
    match cluster_wait_node_version(registry, node_id, |v| v == Some(version), 90).await {
        Some(rec) => {
            registry.cluster.set_drained(node_id, false).await;
            info!(event="cluster.node.binary_updated", node_id=%node_id, version=?rec.version, "node rejoined with new version; undrained");
            Ok(("ok".to_string(), format!("node rejoined on {}", rec.version.unwrap_or_default())))
        }
        None => {
            registry.cluster.set_drained(node_id, false).await;
            Err(format!("node did not rejoin on {version} within 90s"))
        }
    }
}

async fn cluster_join(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(req): Json<crate::cluster::JoinRequest>,
) -> Result<Json<crate::cluster::JoinResponse>, AppError> {
    let cfg = registry.config.read().await.clone();
    if cfg.cluster.mode != "master" {
        return Err(AppError::ProviderError("cluster join accepted only on master".to_string()));
    }
    if !cluster_auth_ok(&headers, &cfg) {
        return Err(AppError::ProviderError("unauthorized cluster join".to_string()));
    }
    if cfg.cluster.tailscale_only && !(crate::cluster::is_tailscale_url(&req.url) || crate::cluster::is_loopback_url(&req.url)) {
        return Err(AppError::ProviderError("tailscale_only: node url must be tailscale/loopback".to_string()));
    }
    let rec = registry.cluster.upsert_node(req).await;
    info!(event="cluster.join", node_id=%rec.id, url=%rec.url, "node joined");
    Ok(Json(crate::cluster::JoinResponse {
        ok: true,
        master_node_id: cfg.cluster.master.self_node_id.clone(),
        heartbeat_interval_secs: 10,
    }))
}

async fn cluster_heartbeat(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(req): Json<crate::cluster::HeartbeatRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    if cfg.cluster.mode != "master" {
        return Err(AppError::ProviderError("cluster heartbeat accepted only on master".to_string()));
    }
    if !cluster_auth_ok(&headers, &cfg) {
        return Err(AppError::ProviderError("unauthorized cluster heartbeat".to_string()));
    }
    let ok = registry.cluster.heartbeat(req.clone()).await;
    if !ok {
        return Err(AppError::ProviderError("unknown node; re-join required".to_string()));
    }
    Ok(Json(serde_json::json!({"ok": true, "node_id": req.id})))
}

async fn cluster_nodes(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    if cfg.cluster.mode == "master" {
        let (authed, _csrf) = portal_or_cluster_auth_ok(&headers, &cfg);
        if !authed {
            return Err(AppError::Unauthorized);
        }
    }
    let nodes = registry.cluster.list_nodes().await;
    Ok(Json(serde_json::json!({"mode": cfg.cluster.mode, "node_id": cfg.cluster.node_id, "nodes": nodes})))
}

async fn cluster_drain_node(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    if cfg.cluster.mode != "master" {
        return Err(AppError::ProviderError("cluster drain accepted only on master".to_string()));
    }
    auth_update_all(&headers, &cfg)?;
    let ok = registry.cluster.set_drained(&id, true).await;
    if !ok { return Err(AppError::ProviderError("unknown node".to_string())); }
    info!(event="cluster.node.drained", node_id=%id);
    Ok(Json(serde_json::json!({"ok": true, "id": id, "drained": true})))
}

async fn cluster_enable_node(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    if cfg.cluster.mode != "master" {
        return Err(AppError::ProviderError("cluster enable accepted only on master".to_string()));
    }
    auth_update_all(&headers, &cfg)?;
    let ok = registry.cluster.set_drained(&id, false).await;
    if !ok { return Err(AppError::ProviderError("unknown node".to_string())); }
    info!(event="cluster.node.enabled", node_id=%id);
    Ok(Json(serde_json::json!({"ok": true, "id": id, "drained": false})))
}

async fn cluster_status(
    State(registry): State<Arc<ServiceRegistry>>,
) -> Result<Json<crate::cluster::ClusterStatus>, AppError> {
    Ok(Json(registry.cluster.status().await))
}

/// FIX-CLUSTER-MODEL-PROPAGATION: receive a model-disabled notice.
/// - Worker (mode=node): applies it to local quota state (unless it
///   originated here) and does not forward further.
/// - Master: records it and broadcasts to every other node so all nodes
///   stop selecting the model without each failing once first.
async fn cluster_model_disabled(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Json(req): Json<crate::cluster::ModelDisabledNotice>,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    if !cluster_auth_ok(&headers, &cfg) {
        return Err(AppError::ProviderError("unauthorized".to_string()));
    }
    let mode = cfg.cluster.mode.clone();
    let origin = req.origin_node_id.clone();
    let changed = registry.cluster.record_model_disabled(req.clone()).await;
    // Per-node model state: a quota/no-route failure only affects the node
    // that hit it. The master records it on that node's record (so routing
    // can steer the model to nodes where it is still active) instead of
    // broadcasting the disable to every node. Each node disables the model
    // locally when it hits the error itself.
    info!(event="cluster.model_disabled", model=%req.model, reason=%req.reason, origin=?origin, changed=changed, mode=%mode, "model-disabled notice recorded for node");
    Ok(Json(serde_json::json!({"ok": true, "changed": changed})))
}

fn cluster_header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(|s| s.trim())
}

fn binary_update_error(e: String) -> AppError {
    if e.starts_with("sha256 mismatch")
        || e.contains("version check failed")
        || e.starts_with("empty binary body")
        || e.starts_with("missing expected")
    {
        AppError::BadRequest(e)
    } else {
        AppError::ProviderError(e)
    }
}

fn binary_update_gate(headers: &HeaderMap, cfg: &crate::config::Config) -> Result<(), AppError> {
    if !crate::cluster::binary_updates_allowed(cfg) {
        return Err(AppError::Forbidden(
            "binary update not enabled on this node (set cluster.join_token/node_auth_token, or cluster.allow_binary_update = true)".to_string(),
        ));
    }
    if !cluster_auth_ok(headers, cfg) {
        return Err(AppError::Unauthorized);
    }
    Ok(())
}

/// Node-side: receive a pushed binary (raw body + x-update-version +
/// x-update-sha256 headers), verify, backup, swap/stage, schedule restart.
async fn cluster_update_binary(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    binary_update_gate(&headers, &cfg)?;
    let version = cluster_header_str(&headers, "x-update-version").unwrap_or("").to_string();
    if version.is_empty() {
        return Err(AppError::BadRequest("missing x-update-version header".to_string()));
    }
    let sha = cluster_header_str(&headers, "x-update-sha256").unwrap_or("").to_string();
    if sha.is_empty() {
        return Err(AppError::BadRequest("missing x-update-sha256 header".to_string()));
    }
    let outcome = crate::cluster::perform_binary_update(&body, &version, &sha)
        .await
        .map_err(binary_update_error)?;
    info!(event="cluster.binary_updated", node_id=%cfg.cluster.node_id, version=%outcome.version, status=%outcome.status, backup=?outcome.backup_path, restart_scheduled=outcome.restart_scheduled, "binary updated via master push");
    Ok(Json(serde_json::json!({
        "ok": true,
        "status": outcome.status,
        "version": outcome.version,
        "sha256": outcome.sha256,
        "backup_path": outcome.backup_path,
        "restart_scheduled": outcome.restart_scheduled,
        "node_id": cfg.cluster.node_id,
    })))
}

/// Node-side: roll back to the newest `<exe>.bak-<version>` backup.
async fn cluster_rollback_binary(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    binary_update_gate(&headers, &cfg)?;
    let outcome = crate::cluster::perform_binary_rollback()
        .await
        .map_err(binary_update_error)?;
    info!(event="cluster.binary_rolled_back", node_id=%cfg.cluster.node_id, version=%outcome.version, status=%outcome.status, "binary rolled back via master push");
    Ok(Json(serde_json::json!({
        "ok": true,
        "status": outcome.status,
        "version": outcome.version,
        "sha256": outcome.sha256,
        "backup_path": outcome.backup_path,
        "restart_scheduled": outcome.restart_scheduled,
        "node_id": cfg.cluster.node_id,
    })))
}

async fn cluster_find_node(registry: &Arc<ServiceRegistry>, id: &str) -> Option<crate::cluster::NodeRecord> {
    registry.cluster.list_nodes().await.into_iter().find(|n| n.id == id)
}

/// Drain the node and wait until its reported inflight reaches 0.
/// On timeout the node is left drained and a Conflict is returned.
async fn cluster_drain_wait_idle(
    registry: &Arc<ServiceRegistry>,
    id: &str,
    timeout_secs: u64,
) -> Result<crate::cluster::NodeRecord, AppError> {
    let rec = cluster_find_node(registry, id).await
        .ok_or_else(|| AppError::NotFound(format!("unknown node {id}")))?;
    registry.cluster.set_drained(id, true).await;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut cur = rec;
    loop {
        if cur.inflight == 0 {
            return Ok(cur);
        }
        if Instant::now() >= deadline {
            return Err(AppError::Conflict(format!(
                "node {id} did not drain (inflight={}) within {timeout_secs}s; left drained",
                cur.inflight
            )));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        cur = cluster_find_node(registry, id).await
            .ok_or_else(|| AppError::NotFound(format!("unknown node {id}")))?;
    }
}

async fn cluster_wait_node_version(
    registry: &Arc<ServiceRegistry>,
    id: &str,
    accept: impl Fn(Option<&str>) -> bool,
    timeout_secs: u64,
) -> Option<crate::cluster::NodeRecord> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        if let Some(n) = cluster_find_node(registry, id).await {
            if n.healthy && accept(n.version.as_deref()) {
                return Some(n);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn cluster_master_gate(
    headers: &HeaderMap,
    cfg: &crate::config::Config,
    id: &str,
) -> Result<(), AppError> {
    if cfg.cluster.mode != "master" {
        return Err(AppError::ProviderError("cluster binary update accepted only on master".to_string()));
    }
    auth_update_all(headers, cfg)?;
    if id == cfg.cluster.node_id || id == cfg.cluster.master.self_node_id {
        return Err(AppError::BadRequest(
            "self-update via cluster is not supported; update the master binary directly and restart its service".to_string(),
        ));
    }
    Ok(())
}

/// Master-side orchestration: drain -> wait idle -> push binary to the node
/// -> wait for rejoin with the expected version -> undrain.
async fn cluster_master_update_binary(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    cluster_master_gate(&headers, &cfg, &id)?;
    let version = cluster_header_str(&headers, "x-update-version").unwrap_or("").to_string();
    if version.is_empty() {
        return Err(AppError::BadRequest("missing x-update-version header".to_string()));
    }
    if body.is_empty() {
        return Err(AppError::BadRequest("empty binary body".to_string()));
    }
    let sha = crate::cluster::sha256_hex(&body);
    if let Some(caller_sha) = cluster_header_str(&headers, "x-update-sha256") {
        if !caller_sha.is_empty() && !sha.eq_ignore_ascii_case(caller_sha) {
            return Err(AppError::BadRequest(format!("sha256 mismatch: header {caller_sha}, body {sha}")));
        }
    }
    let before = cluster_drain_wait_idle(&registry, &id, 120).await?;
    if cfg.cluster.tailscale_only
        && !(crate::cluster::is_tailscale_url(&before.url) || crate::cluster::is_loopback_url(&before.url))
    {
        registry.cluster.set_drained(&id, false).await;
        return Err(AppError::Forbidden("tailscale_only: node url must be tailscale/loopback".to_string()));
    }
    let previous_version = before.version.clone();
    let token = crate::cluster::cluster_bearer_token(&cfg);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| AppError::ProviderError(format!("cluster update client error: {e}")))?;
    let mut rb = client
        .post(format!("{}/internal/cluster/update-binary", before.url.trim_end_matches('/')))
        .header("x-update-version", &version)
        .header("x-update-sha256", &sha)
        .body(reqwest::Body::from(body.clone()));
    if let Some(t) = &token {
        rb = rb.bearer_auth(t);
    }
    let push_result = rb.send().await;
    match push_result {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => {
            let st = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            registry.cluster.set_drained(&id, false).await;
            return Err(AppError::ProviderError(format!(
                "node {id} rejected binary update: HTTP {st} {}",
                txt.chars().take(300).collect::<String>()
            )));
        }
        Err(e) => {
            registry.cluster.set_drained(&id, false).await;
            return Err(AppError::ProviderError(format!("push binary to node {id} failed: {e}; node undrained")));
        }
    }
    info!(event="cluster.node.binary_pushed", node_id=%id, version=%version, "binary pushed, waiting for node to rejoin with new version");
    match cluster_wait_node_version(&registry, &id, |v| v == Some(version.as_str()), 90).await {
        Some(rec) => {
            registry.cluster.set_drained(&id, false).await;
            info!(event="cluster.node.binary_updated", node_id=%id, version=%version, "node rejoined with new version; undrained");
            Ok(Json(serde_json::json!({
                "ok": true,
                "status": "updated",
                "node_id": id,
                "version": rec.version,
                "previous_version": previous_version,
            })))
        }
        None => Err(AppError::Conflict(format!(
            "binary pushed to {id} but node did not rejoin with version {version} within 90s; node left drained — check the node service/logs (rollback: POST /internal/cluster/nodes/{id}/rollback-binary)"
        ))),
    }
}

/// Master-side rollback orchestration: drain -> wait idle -> node rollback
/// -> wait for rejoin with a different version -> undrain.
async fn cluster_master_rollback_binary(
    State(registry): State<Arc<ServiceRegistry>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let cfg = registry.config.read().await.clone();
    cluster_master_gate(&headers, &cfg, &id)?;
    let before = cluster_drain_wait_idle(&registry, &id, 120).await?;
    let previous_version = before.version.clone();
    let token = crate::cluster::cluster_bearer_token(&cfg);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| AppError::ProviderError(format!("cluster rollback client error: {e}")))?;
    let mut rb = client.post(format!("{}/internal/cluster/rollback-binary", before.url.trim_end_matches('/')));
    if let Some(t) = &token {
        rb = rb.bearer_auth(t);
    }
    match rb.send().await {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => {
            let st = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            registry.cluster.set_drained(&id, false).await;
            return Err(AppError::ProviderError(format!(
                "node {id} rejected rollback: HTTP {st} {}",
                txt.chars().take(300).collect::<String>()
            )));
        }
        Err(e) => {
            registry.cluster.set_drained(&id, false).await;
            return Err(AppError::ProviderError(format!("rollback call to node {id} failed: {e}; node undrained")));
        }
    }
    let prev_ref = previous_version.clone();
    match cluster_wait_node_version(&registry, &id, |v| v != prev_ref.as_deref(), 90).await {
        Some(rec) => {
            registry.cluster.set_drained(&id, false).await;
            info!(event="cluster.node.binary_rolled_back", node_id=%id, version=?rec.version, "node rejoined after rollback; undrained");
            Ok(Json(serde_json::json!({
                "ok": true,
                "status": "rolled_back",
                "node_id": id,
                "version": rec.version,
                "previous_version": previous_version,
            })))
        }
        None => Err(AppError::Conflict(format!(
            "rollback pushed to {id} but node did not rejoin with a different version within 90s; node left drained — check the node service/logs"
        ))),
    }
}


async fn proxy_chat_to_node(
    _registry: &Arc<ServiceRegistry>,
    headers: &HeaderMap,
    request: &ChatCompletionRequest,
    target: &crate::cluster::NodeRecord,
    allow_local_failover: bool,
) -> Result<axum::response::Response, AppError> {
    let url = format!("{}/v1/chat/completions", target.url.trim_end_matches('/'));
    let is_stream = request.stream.unwrap_or(false);
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10));
    // Non-stream: bound total wait (provider timeout is ~60s; allow some overhead).
    // Stream: avoid total timeout (SSE can run long); rely on node-side timeouts.
    if !is_stream {
        builder = builder.timeout(std::time::Duration::from_secs(90));
    }
    let client = builder
        .build()
        .map_err(|e| AppError::ProviderError(format!("cluster proxy client error: {e}")))?;

    let mut rb = client.post(url).json(request).header("x-agentgate-forwarded", "1");
    if allow_local_failover {
        rb = rb.header("x-agentgate-allow-failover", "1");
    }
    if let Some(auth) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        rb = rb.header(axum::http::header::AUTHORIZATION, auth);
    }
    if let Some(sid) = request.session_id.as_deref() {
        rb = rb.header("x-session-id", sid);
    }

    let resp = rb.send().await.map_err(|e| AppError::ProviderError(format!("cluster proxy request failed: {e}")))?;
    let status = resp.status();
    let ct = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let mut builder = axum::response::Response::builder().status(status.as_u16());
    if !ct.is_empty() {
        builder = builder.header(axum::http::header::CONTENT_TYPE, ct);
    }
    builder = builder.header("x-agentgate-node", target.id.clone());

    if is_stream {
        // Pre-commit buffer: inspect initial stream chunks before committing to client.
        // If a quota/provider error pattern is detected before any meaningful bytes,
        // return Err(ProviderError) so master loop excludes node and retries elsewhere.
        use futures_util::StreamExt;
        const BUFFER_CAP: usize = 16 * 1024;
        const TIMEOUT_SECS: u64 = 30;
        let mut buf: Vec<u8> = Vec::with_capacity(BUFFER_CAP);
        let mut stream = resp.bytes_stream();
        let mut found_meaningful = false;
        // Total buffer deadline (not per-chunk): keepalives must not
        // hold the client hostage indefinitely.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(TIMEOUT_SECS);

        // Pull initial chunks until meaningful event, quota error, cap, or deadline.
        while buf.len() < BUFFER_CAP {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                tracing::warn!(event="cluster.stream.prefix_timeout", node_id=%target.id, "stream prefix deadline reached, falling back to passthrough");
                break;
            }
            let chunk = tokio::time::timeout(remaining, stream.next()).await;
            match chunk {
                Ok(Some(Ok(bytes))) => {
                    buf.extend_from_slice(&bytes);
                    match classify_stream_prefix(&buf) {
                        StreamPrefix::QuotaError => {
                            // Quota error before any meaningful flush -> retry elsewhere.
                            crate::portal::emit_cluster_event(serde_json::json!({
                                "event": "precommit-reject",
                                "ts": chrono::Utc::now().to_rfc3339(),
                                "node_id": target.id,
                                "target": target.id,
                                "model": request.model,
                                "reason": "quota error in stream prefix",
                            }));
                            return Err(AppError::ProviderError(format!(
                                "quota error detected in stream prefix from node {}",
                                target.id
                            )));
                        }
                        StreamPrefix::Meaningful => {
                            found_meaningful = true;
                            break;
                        }
                        StreamPrefix::KeepaliveOnly => continue,
                    }
                }
                Ok(Some(Err(e))) => {
                    // Stream error mid-prefix: fall back to passthrough with buffered bytes.
                    tracing::warn!(event="cluster.stream.prefix_error", node_id=%target.id, error=%e, "stream prefix read error, falling back to passthrough");
                    break;
                }
                Ok(None) => {
                    // Stream ended during prefix phase (empty body).
                    break;
                }
                Err(_timeout) => {
                    // Timeout -> fall back to passthrough with whatever buffered.
                    tracing::warn!(event="cluster.stream.prefix_timeout", node_id=%target.id, "stream prefix timeout, falling back to passthrough");
                    break;
                }
            }
        }

        if found_meaningful {
            // Flush buffered bytes then chain the rest of the stream unchanged.
            let buffered = axum::body::Body::from_stream(futures_util::stream::once(async move {
                Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(&buf))
            }).chain(stream.map(|chunk| {
                chunk.map(|b| axum::body::Bytes::from(b.to_vec()))
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
            })));
            return builder.body(buffered).map_err(|e| AppError::ProviderError(format!("cluster proxy body build failed: {e}")));
        }

        // Timeout or cap reached without meaningful event -> passthrough buffered + rest (today's behavior).
        let body = axum::body::Body::from_stream(futures_util::stream::once(async move {
            Ok::<_, std::io::Error>(axum::body::Bytes::copy_from_slice(&buf))
        }).chain(stream.map(|chunk| {
            chunk.map(|b| axum::body::Bytes::from(b.to_vec()))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
        })));
        builder.body(body).map_err(|e| AppError::ProviderError(format!("cluster proxy body build failed: {e}")))
    } else {
        // Non-stream passthrough unchanged.
        use futures_util::StreamExt;
        let stream = resp.bytes_stream().map(|chunk| {
            chunk
                .map(|b| axum::body::Bytes::from(b.to_vec()))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
        });
        let body = axum::body::Body::from_stream(stream);
        builder.body(body).map_err(|e| AppError::ProviderError(format!("cluster proxy body build failed: {e}")))
    }
}
