//! Admin handlers for providers, models/combos, proxies and pools.
//!
//! All handlers require an admin-scoped key (`AGENTGATE_ADMIN_API_KEYS` or
//! `AGENTGATE_ADMIN_API_KEY`, comma separated) and never return secrets.
//! Legacy `/admin/provider`, `/admin/key` and `/admin/proxy` aliases are wired
//! in `api.rs` with `Deprecation` response headers.

use crate::gateway::proxy::{self, ProxyEndpoint, ProxyOutcome};
use crate::provider::combo::{self, ComboError, FallbackCondition};
use crate::service::ExecutionMode;
use crate::gateway::store::{
    GatewayError, GatewayProvider, GatewayState, ModelRecord, PoolConfig, ProxyConfig,
};
use crate::gateway::state;
use crate::service::ServiceRegistry;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEPRECATION_HEADER: &str = "deprecation";
const DEPRECATION_VALUE: &str = "true";

/// Admin scope check. Fail closed: when no admin key is configured, access is
/// denied unless `AGENTGATE_ADMIN_ALLOW_NO_AUTH=1` is explicitly set for local
/// development.
pub fn authorize(headers: &HeaderMap) -> Result<(), Response> {
    let raw = std::env::var("AGENTGATE_ADMIN_API_KEYS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("AGENTGATE_ADMIN_API_KEY").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| std::env::var("AGENTGATE_ADMIN_KEY").ok().filter(|v| !v.trim().is_empty()));

    let keys: Vec<String> = match raw {
        Some(value) => value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect(),
        None => Vec::new(),
    };
    // Also accept static bootstrap keys configured under `[auth] admin_keys`.
    // Keystore middleware already treats these as admin-scoped; keep the
    // gateway admin plane consistent with the key lifecycle plane.
    let keys = if keys.is_empty() {
        crate::keystore::keystore()
            .map(|s| s.admin_keys().to_vec())
            .unwrap_or_default()
    } else {
        keys
    };
    let provided = headers
        .get("x-agentgate-admin-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_string)
        })
        .unwrap_or_default();

    // Portal-originated admin calls carry only the HttpOnly `ag_portal` cookie.
    // The JS frontend cannot read the underlying token, so a live portal session
    // whose scopes contain admin or * authenticates these calls directly.
    // CSRF for cookie-authenticated mutations is enforced by the router middleware
    // in `main.rs`. Fails closed: session without admin scope falls through to
    // the Bearer/env checks below.
    if provided.is_empty() {
        if let Some(session_data) = crate::portal::get_session_data_from_headers(headers) {
            if session_data.scopes.iter().any(|s| s == "*" || s == "admin") {
                return Ok(());
            }
        }
    }

    if keys.is_empty() {
        let dev_allowed = std::env::var("AGENTGATE_ADMIN_ALLOW_NO_AUTH")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        if dev_allowed {
            tracing::warn!(event = "admin.auth.dev_open", "Admin API is open (AGENTGATE_ADMIN_ALLOW_NO_AUTH=1)");
            return Ok(());
        }
        return Err(error_response(
            StatusCode::FORBIDDEN,
            "admin_scope_required",
            "Set AGENTGATE_ADMIN_API_KEYS to enable the admin API",
        ));
    }
    if keys.iter().any(|key| constant_time_eq(key.as_bytes(), provided.as_bytes())) {
        Ok(())
    } else {
        Err(error_response(StatusCode::UNAUTHORIZED, "unauthorized", "Invalid admin key"))
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() { return false; }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) { diff |= x ^ y; }
    diff == 0
}

pub fn deprecation_headers(response: &mut Response, new_path: &str) {
    if let Ok(value) = HeaderValue::from_str(new_path) {
        response.headers_mut().insert(DEPRECATION_HEADER, HeaderValue::from_static(DEPRECATION_VALUE));
        response.headers_mut().insert("x-agentgate-deprecated-for", value);
    }
}

pub fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(serde_json::json!({
        "error": { "code": code, "message": message, "type": "invalid_request_error" }
    }))).into_response()
}

fn gateway_error(error: GatewayError) -> Response {
    match error {
        GatewayError::NotFound(message) => error_response(StatusCode::NOT_FOUND, "not_found", &message),
        GatewayError::Invalid { field, message } => {
            error_response(StatusCode::BAD_REQUEST, "invalid_request", &format!("{}: {}", field, message))
        }
        GatewayError::Conflict(message) => error_response(StatusCode::CONFLICT, "conflict", &message),
        GatewayError::AllProxiesUnhealthy => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, "all_proxies_unhealthy", "all proxy endpoints are banned")
        }
        other => error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", &other.to_string()),
    }
}

fn ok(value: Value) -> Response { (StatusCode::OK, Json(value)).into_response() }

fn merge_patch<T: Serialize + DeserializeOwned>(current: &T, patch: &Value) -> Result<T, GatewayError> {
    let mut base = serde_json::to_value(current)?;
    merge_values(&mut base, patch);
    serde_json::from_value(base).map_err(GatewayError::Json)
}

fn merge_values(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                match base_map.get_mut(key) {
                    Some(existing) => merge_values(existing, value),
                    None => { base_map.insert(key.clone(), value.clone()); }
                }
            }
        }
        (base, patch) => { *base = patch.clone(); }
    }
}

fn body_object(body: Value) -> Result<Map<String, Value>, GatewayError> {
    body.as_object()
        .cloned()
        .ok_or_else(|| GatewayError::invalid("body", "expected a JSON object"))
}

fn require_string(body: &Map<String, Value>, key: &str) -> Result<String, GatewayError> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| GatewayError::invalid(key, "required non-empty string"))
}

fn from_body<T: DeserializeOwned>(body: Value) -> Result<T, GatewayError> {
    serde_json::from_value(body).map_err(GatewayError::Json)
}

fn log_admin(action: &str, detail: &str) {
    tracing::info!(event = "admin.action", action, detail, "Admin action");
}

/// Map a combo record to the runtime registry's model.
///
/// `max_attempts` is clamped to the candidate count (the registry rejects
/// larger values) and unknown fallback conditions are reported to the admin
/// caller instead of being silently dropped.
fn to_runtime_combo(record: &ModelRecord) -> Result<combo::ComboModel, Response> {
    use crate::gateway::store::ComboCandidate as StoreCandidate;
    let map_candidate = |candidate: &StoreCandidate| combo::ComboCandidate {
        model: candidate.model.clone(),
        provider: None,
        mode: None,
        weight: candidate.weight.max(1),
    };
    let mut fallback_on = Vec::new();
    for condition in &record.fallback_on {
        match FallbackCondition::from_str(condition) {
            Some(parsed) => fallback_on.push(parsed),
            None => {
                return Err(error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    &format!("unknown fallback condition: {}", condition),
                ));
            }
        }
    }
    Ok(combo::ComboModel {
        id: record.id.clone(),
        enabled: record.enabled,
        strategy: record.strategy.clone().unwrap_or_else(|| "fallback".to_string()),
        candidates: record.candidates.iter().map(map_candidate).collect(),
        fallback_on,
        max_attempts: record.max_attempts.min(record.candidates.len()).max(1),
    })
}

fn combo_error(error: ComboError) -> Response {
    let status = match error {
        ComboError::NotFound(_) => StatusCode::NOT_FOUND,
        ComboError::AlreadyExists(_) => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    };
    error_response(status, "invalid_combo", &error.to_string())
}

/// Resolver used by combo validation. Models in the gateway catalog carry
/// their execution mode; unregistered CLI-style ids are treated as CLI so
/// ordinary opencode models can be used as candidates.
async fn combo_mode_resolver() -> impl Fn(&str) -> Option<ExecutionMode> {
    let doc = state().document().await;
    let modes: std::collections::HashMap<String, ExecutionMode> = doc
        .models
        .iter()
        .map(|(id, record)| {
            let mode = if record.mode.eq_ignore_ascii_case("http") {
                ExecutionMode::Http
            } else {
                ExecutionMode::Cli
            };
            (id.clone(), mode)
        })
        .collect();
    move |model: &str| {
        modes.get(model).copied().or_else(|| {
            if model.trim().is_empty() { None } else { Some(ExecutionMode::Cli) }
        })
    }
}

// ---- providers -----------------------------------------------------------

fn merge_provider_list(gateway: Vec<Value>, config: &[crate::config::ProviderConfig]) -> Vec<Value> {
    let mut providers = gateway;
    let mut ids: std::collections::HashSet<String> = providers
        .iter()
        .filter_map(|p| p.get("id").and_then(|v| v.as_str()).map(String::from))
        .collect();

    for cfg in config {
        if ids.contains(&cfg.id) {
            continue;
        }
        let mode = if cfg.provider_type.contains("http") || cfg.mode == "http" {
            "http"
        } else {
            "cli"
        };
        // Normalisasi: 'type' → mode (http/cli) untuk UI card branch; 'provider_kind' ← raw provider_type asli
        let entry = serde_json::json!({
            "id": cfg.id,
            "name": cfg.id,
            "type": mode,                          // <-- normalisasi (http/cli)
            "mode": mode,
            "provider_kind": cfg.provider_type,   // <-- asli, dipakai untuk ref/discovery
            "enabled": cfg.enabled,               // <-- dari config, bukan hardcoded true
            "base_url": cfg.base_url,
            "auth_type": cfg.auth_type,
            "api_key_env": cfg.api_key_env.as_deref(),
            "default_model": cfg.default_model,
            "models": cfg.models,
            "bin": cfg.bin.as_deref(),
            "transport": cfg.transport.as_deref(),
            "source": "config"
        });
        providers.push(entry);
        ids.insert(cfg.id.clone());
    }
    // Alias untuk entry gateway (state list): source="gateway" + type normalisasi ke mode (http/cli)
    // agar kartu UI portal bisa branch pada type==='http'/ 'cli' secara konsisten.
    for p in &mut providers {
        if p.get("source").and_then(|v| v.as_str()) == Some("gateway") || p.get("source").is_none() {
            // Ini entry gateway (state), bukan config
            if let Some(obj) = p.as_object_mut() {
                let mode = obj
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        if let Some(k) = obj.get("provider_kind").or_else(|| obj.get("kind")).and_then(|v| v.as_str()) {
                            Some(if k.contains("http") { "http".to_string() } else { "cli".to_string() })
                        } else {
                            None
                        }
                    });
                if let Some(m) = mode {
                    obj.insert("type".to_string(), Value::String(m));
                }
                obj.insert("source".to_string(), Value::String("gateway".to_string()));
            }
        }
    }
    providers
}

pub async fn list_providers(headers: HeaderMap, State(registry): State<Arc<ServiceRegistry>>) -> Response {
    if let Err(response) = authorize(&headers) {
        return response;
    }
    let gateway_providers: Vec<Value> = state().list_providers().await.iter().map(|p| p.public_value()).collect();
    let config = registry.config.read().await;
    let merged = merge_provider_list(gateway_providers, &config.provider);
    ok(Value::Array(merged))
}

/// FIX-9ROUTER-CATALOG: group upstream model ids by their first path
/// segment (the "provider prefix" in 9router catalogs, e.g. `cf/...`,
/// `nvidia/...`). Bare ids without '/' form single-model groups named
/// by the id itself. Sorted by model count desc, then prefix asc.
fn group_model_ids(ids: Vec<String>) -> Vec<Value> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for id in ids {
        if id.trim().is_empty() {
            continue;
        }
        let key = id.split('/').next().unwrap_or(&id).to_string();
        groups.entry(key).or_default().push(id);
    }
    let mut out: Vec<Value> = groups
        .into_iter()
        .map(|(prefix, models)| {
            serde_json::json!({ "prefix": prefix, "count": models.len(), "models": models })
        })
        .collect();
    out.sort_by(|a, b| {
        let ca = a.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        let cb = b.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        cb.cmp(&ca).then_with(|| {
            let pa = a.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
            let pb = b.get("prefix").and_then(|v| v.as_str()).unwrap_or("");
            pa.cmp(pb)
        })
    });
    out
}

/// Proxy the 9router model catalog for the portal "Add from 9router"
/// picker. The upstream key is read server-side from the environment
/// (`NINEROUTER_API_KEY`, provided by the node env file) and is never
/// returned to the client. Base URL defaults to the local 9router
/// container on master (`http://127.0.0.1:20128/v1`), overridable via
/// `NINEROUTER_BASE_URL` (e.g. the hosted aggregator).
pub async fn ninerouter_catalog(headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&headers) {
        return response;
    }
    let base = std::env::var("NINEROUTER_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:20128/v1".to_string());
    let url = format!("{}/models", base.trim_end_matches('/'));
    let key = std::env::var("NINEROUTER_API_KEY").unwrap_or_default();
    let mut req = reqwest::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(15));
    if !key.trim().is_empty() {
        req = req.header("Authorization", format!("Bearer {}", key.trim()));
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return gateway_error(GatewayError::invalid(
                "9router_catalog",
                format!("fetch failed for {base}: {e}"),
            ))
        }
    };
    if !resp.status().is_success() {
        let status = resp.status();
        return gateway_error(GatewayError::invalid(
            "9router_catalog",
            format!("upstream returned {status}; set NINEROUTER_API_KEY / NINEROUTER_BASE_URL on this node"),
        ));
    }
    let body: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return gateway_error(GatewayError::invalid(
                "9router_catalog",
                format!("upstream invalid JSON: {e}"),
            ))
        }
    };
    let items = body.get("data").cloned().unwrap_or(body);
    let ids: Vec<String> = items
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let total = ids.len();
    ok(serde_json::json!({
        "base_url": base,
        "total": total,
        "groups": group_model_ids(ids),
    }))
}

pub async fn get_provider(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    match state().get_provider(&id).await {
        Some(provider) => ok(provider.public_value()),
        None => gateway_error(GatewayError::NotFound(format!("provider {}", id))),
    }
}

pub async fn add_provider(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let id = match require_string(&body_object(body.clone()).unwrap_or_default(), "id") {
        Ok(id) => id,
        Err(e) => return gateway_error(e),
    };
    let provider: GatewayProvider = match from_body(body) {
        Ok(provider) => provider,
        Err(e) => return gateway_error(e),
    };
    match state().upsert_provider(provider).await {
        Ok(saved) => {
            log_admin("provider.upsert", &id);
            ok(saved.public_value())
        }
        Err(e) => gateway_error(e),
    }
}

pub async fn update_provider(headers: HeaderMap, Path(id): Path<String>, Json(patch): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let store: Arc<GatewayState> = state();
    let current = match store.get_provider(&id).await {
        Some(provider) => provider,
        None => return gateway_error(GatewayError::NotFound(format!("provider {}", id))),
    };
    let updated: GatewayProvider = match merge_patch(&current, &patch) {
        Ok(provider) => provider,
        Err(e) => return gateway_error(e),
    };
    match store.upsert_provider(updated).await {
        Ok(saved) => { log_admin("provider.patch", &id); ok(saved.public_value()) }
        Err(e) => gateway_error(e),
    }
}

pub async fn delete_provider(headers: HeaderMap, Path(id): Path<String>, Query(params): Query<BTreeMap<String, String>>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let store = state();
    let hard = params.get("hard").map(|v| v == "1" || v.eq_ignore_ascii_case("true")).unwrap_or(false);
    if hard {
        match store.delete_provider(&id).await {
            Ok(()) => { log_admin("provider.delete", &id); ok(serde_json::json!({"status":"ok","deleted":id})) }
            Err(e) => gateway_error(e),
        }
    } else {
        let current = match store.get_provider(&id).await {
            Some(provider) => provider,
            None => return gateway_error(GatewayError::NotFound(format!("provider {}", id))),
        };
        let mut disabled = current.clone();
        disabled.enabled = false;
        match store.upsert_provider(disabled).await {
            Ok(_) => { log_admin("provider.disable", &id); ok(serde_json::json!({"status":"ok","disabled":id})) }
            Err(e) => gateway_error(e),
        }
    }
}

/// Strip the trailing `/test` segment from a wildcard-captured id.
///
/// The admin detail routes use `/admin/<kind>/*id` so ids containing `/`
/// (e.g. `agg/nvidia/<model>`) are addressable. Axum 0.7 cannot register
/// `*id` together with a separate `:id/test` route, so the `/test` action
/// shares the wildcard route and `id` arrives as `"<id>/test"`.
fn strip_test_suffix(id: &str) -> &str {
    id.strip_suffix("/test").unwrap_or(id)
}

/// Smoke test for a provider: HTTP `/models` probe or CLI availability check.
pub async fn test_provider(
    headers: HeaderMap,
    State(registry): State<Arc<ServiceRegistry>>,
    Path(raw_id): Path<String>,
) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let id = strip_test_suffix(&raw_id).to_string();
    let provider = match state().get_provider(&id).await {
        Some(provider) => provider,
        None => return gateway_error(GatewayError::NotFound(format!("provider {}", id))),
    };
    let started = Instant::now();
    let (status, detail) = if provider.mode == "http" {
        match probe_http_provider(&provider).await {
            Ok((status_code, latency)) => {
                (if status_code.is_success() { "ok" } else { "error" },
                 serde_json::json!({"http_status": status_code.as_u16(), "latency_ms": latency.as_millis()}))
            }
            Err(message) => ("error", serde_json::json!({"message": message})),
        }
    } else {
        let available = registry.is_provider_available(&id).await;
        (if available { "ok" } else { "error" }, serde_json::json!({"cli_available": available}))
    };
    log_admin("provider.test", &id);
    ok(serde_json::json!({
        "id": id,
        "status": status,
        "detail": detail,
        "elapsed_ms": started.elapsed().as_millis(),
        "base_url": provider.base_url,
    }))
}

async fn probe_http_provider(provider: &GatewayProvider) -> Result<(reqwest::StatusCode, Duration), String> {
    let base = provider.base_url.as_ref().ok_or("base_url is not configured")?;
    let path = provider.models_path.as_deref().unwrap_or("/models");
    let url = format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/'));
    crate::gateway::store::validate_http_url(&url, provider.allow_private_base_url).map_err(|e| e.to_string())?;
    let key = provider
        .api_key
        .clone()
        .or_else(|| provider.api_key_env.as_ref().and_then(|name| std::env::var(name).ok()))
        .unwrap_or_default();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| e.to_string())?;
    let mut request = client.get(&url);
    if !key.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", key));
    }
    let started = Instant::now();
    let response = request.send().await.map_err(|e| format!("upstream unreachable: {}", e))?;
    Ok((response.status(), started.elapsed()))
}

// ---- release artifacts ----------------------------------------------------

/// Serve a release binary from `[cluster] release_dir` (default: same as version_dir).
/// URL: `GET /admin/releases/:version` — returns the platform-specific binary
/// (`<version>.exe` on Windows, `<version>` on Linux) with `Content-Disposition`
/// attachment and sha256 in a header. 404 when version_dir/release_dir unset
/// or artifact missing.
pub async fn release_artifact(
    State(registry): State<Arc<crate::service::ServiceRegistry>>,
    headers: HeaderMap,
    Path(version): Path<String>,
) -> Response {
    if let Err(response) = authorize(&headers) {
        return response;
    }
    let cfg = registry.config.read().await.clone();
    let dir = cfg
        .cluster
        .release_dir
        .or_else(|| cfg.cluster.version_dir.clone())
        .unwrap_or_default();
    if dir.trim().is_empty() {
        return error_response(
            StatusCode::NOT_FOUND,
            "no_releases",
            "no release directory configured ([cluster] release_dir/version_dir)",
        );
    }
    let version = version.trim();
    if version.is_empty()
        || version.starts_with('.')
        || version.contains("..")
        || !version.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_version", "version must be alphanumeric with . - _ only");
    }
    let exe_name = format!("{version}{}", if cfg!(windows) { ".exe" } else { "" });
    let artifact = std::path::Path::new(&dir).join(&exe_name);
    let meta = match std::fs::metadata(&artifact) {
        Ok(m) if m.is_file() => m,
        _ => {
            return error_response(StatusCode::NOT_FOUND, "not_found", &format!("release artifact not found: {}", artifact.display()));
        }
    };
    let bytes = match std::fs::read(&artifact) {
        Ok(b) => b,
        Err(e) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "read_error", &e.to_string());
        }
    };
    let sha = crate::cluster::sha256_hex(&bytes);
    let filename = exe_name;
    let disposition = format!("attachment; filename=\"{}\"", filename);
    let mut resp = match Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Content-Disposition", disposition)
        .header("Content-Length", bytes.len().to_string())
        .header("X-Release-Version", &*version)
        .header("X-Release-SHA256", &*sha)
        .body(axum::body::Body::from(bytes))
    {
        Ok(r) => r,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "build_error", &e.to_string()),
    };
    // Audit log (no bytes logged)
    tracing::info!(event = "admin.release.download", version = version, size_bytes = meta.len().to_string(), "release artifact served");
    resp
}

// ---- models / combos -----------------------------------------------------

pub async fn list_models(headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    ok(Value::Array(state().list_models().await.iter().map(|m| m.public_value()).collect()))
}

pub async fn add_model(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let object = match body_object(body.clone()) { Ok(object) => object, Err(e) => return gateway_error(e) };
    let id = match require_string(&object, "id") { Ok(id) => id, Err(e) => return gateway_error(e) };
    let model: ModelRecord = match from_body(body) { Ok(model) => model, Err(e) => return gateway_error(e) };
    match state().upsert_model(model).await {
        Ok(saved) => { log_admin("model.upsert", &id); ok(saved.public_value()) }
        Err(e) => gateway_error(e),
    }
}

pub async fn get_model(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    match state().get_model(&id).await {
        Some(model) => ok(model.public_value()),
        None => gateway_error(GatewayError::NotFound(format!("model {}", id))),
    }
}

pub async fn update_model(headers: HeaderMap, Path(id): Path<String>, Json(patch): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let store = state();
    let current = match store.get_model(&id).await {
        Some(model) => model,
        None => return gateway_error(GatewayError::NotFound(format!("model {}", id))),
    };
    let updated: ModelRecord = match merge_patch(&current, &patch) { Ok(model) => model, Err(e) => return gateway_error(e) };
    match store.upsert_model(updated).await {
        Ok(saved) => { log_admin("model.patch", &id); ok(saved.public_value()) }
        Err(e) => gateway_error(e),
    }
}

pub async fn delete_model(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    match state().delete_model(&id).await {
        Ok(()) => { log_admin("model.delete", &id); ok(serde_json::json!({"status":"ok","deleted":id})) }
        Err(e) => gateway_error(e),
    }
}

pub async fn list_combos(headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    // The persisted gateway catalog is authoritative; the in-process runtime
    // registry is only a mirror kept in sync by the write handlers.
    let combos: Vec<Value> = state().list_models().await.into_iter()
        .filter(|model| model.is_combo())
        .map(|model| model.public_value())
        .collect();
    ok(Value::Array(combos))
}

pub async fn get_combo(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    match state().get_model(&id).await {
        Some(model) if model.is_combo() => ok(model.public_value()),
        _ => gateway_error(GatewayError::NotFound(format!("combo {}", id))),
    }
}

pub async fn add_combo(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let mut object = match body_object(body.clone()) { Ok(object) => object, Err(e) => return gateway_error(e) };
    object.insert("kind".to_string(), Value::String("combo".to_string()));
    let id = match require_string(&object, "id") { Ok(id) => id, Err(e) => return gateway_error(e) };
    let record: ModelRecord = match from_body(Value::Object(object)) { Ok(combo) => combo, Err(e) => return gateway_error(e) };
    let runtime_model = match to_runtime_combo(&record) { Ok(model) => model, Err(response) => return response };
    let exists_in_catalog = state().get_model(&id).await.map(|model| model.is_combo()).unwrap_or(false);
    if exists_in_catalog || combo::registry().get(&id).await.is_some() {
        return combo_error(ComboError::AlreadyExists(id));
    }
    let resolver = combo_mode_resolver().await;
    if let Err(e) = combo::registry().validate(&runtime_model, &resolver).await {
        return combo_error(e);
    }
    match state().upsert_model(record.clone()).await {
        Ok(_) => {
            if let Err(e) = combo::registry().create(runtime_model, &resolver).await {
                let _ = state().delete_model(&id).await; // roll back
                return combo_error(e);
            }
            log_admin("combo.create", &id);
            ok(record.public_value())
        }
        Err(e) => gateway_error(e),
    }
}

pub async fn update_combo(headers: HeaderMap, Path(id): Path<String>, Json(patch): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let store = state();
    let current = match store.get_model(&id).await {
        Some(model) if model.is_combo() => model,
        _ => return gateway_error(GatewayError::NotFound(format!("combo {}", id))),
    };
    let updated: ModelRecord = match merge_patch(&current, &patch) { Ok(model) => model, Err(e) => return gateway_error(e) };
    let runtime_model = match to_runtime_combo(&updated) { Ok(model) => model, Err(response) => return response };
    let resolver = combo_mode_resolver().await;
    if let Err(e) = combo::registry().validate(&runtime_model, &resolver).await {
        return combo_error(e);
    }
    match store.upsert_model(updated.clone()).await {
        Ok(_) => {
            if let Err(e) = combo::registry().update(&id, runtime_model, &resolver).await {
                let _ = store.upsert_model(current).await; // roll back
                return combo_error(e);
            }
            log_admin("combo.patch", &id);
            ok(updated.public_value())
        }
        Err(e) => gateway_error(e),
    }
}

pub async fn delete_combo(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    match combo::registry().delete(&id).await {
        Ok(()) => {
            let _ = state().delete_model(&id).await;
            log_admin("combo.delete", &id);
            ok(serde_json::json!({"status":"ok","deleted":id}))
        }
        Err(e) => combo_error(e),
    }
}

/// Optional catalog sync: fetch `/models` from an HTTP provider and store the
/// returned ids as model mappings (best effort, never overwrites enabled state).
pub async fn sync_models(
    headers: HeaderMap,
    Query(params): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let provider_id = match params.get("provider_id") {
        Some(id) => id.clone(),
        None => return error_response(StatusCode::BAD_REQUEST, "invalid_request", "provider_id is required"),
    };
    let provider = match state().get_provider(&provider_id).await {
        Some(provider) => provider,
        None => return gateway_error(GatewayError::NotFound(format!("provider {}", provider_id))),
    };
    let base = match provider.base_url.as_deref() {
        Some(base) => base,
        None => return error_response(StatusCode::BAD_REQUEST, "invalid_request", "provider has no base_url"),
    };
    let path = provider.models_path.as_deref().unwrap_or("/models");
    let url = format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/'));
    if let Err(e) = crate::gateway::store::validate_http_url(&url, provider.allow_private_base_url) { return gateway_error(e); }
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(10)).build() {
        Ok(client) => client,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", &e.to_string()),
    };
    let response = match client.get(&url).send().await {
        Ok(response) => response,
        Err(e) => return error_response(StatusCode::BAD_GATEWAY, "upstream_error", &e.to_string()),
    };
    let payload: Value = match response.json().await {
        Ok(payload) => payload,
        Err(e) => return error_response(StatusCode::BAD_GATEWAY, "upstream_error", &e.to_string()),
    };
    let ids: Vec<String> = payload.get("data")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string)).collect())
        .unwrap_or_default();
    let store = state();
    let mut synced = 0usize;
    for upstream_model in ids {
        let id = format!("{}/{}", provider_id, upstream_model);
        if store.get_model(&id).await.is_some() { continue; }
        let model = ModelRecord {
            id: id.clone(),
            provider_id: Some(provider_id.clone()),
            upstream_model: Some(upstream_model),
            mode: "http".to_string(),
            ..ModelRecord::default()
        };
        if store.upsert_model(model).await.is_ok() { synced += 1; }
    }
    ok(serde_json::json!({"status":"ok","provider_id":provider_id,"synced":synced}))
}

// ---- proxies -------------------------------------------------------------

pub async fn list_proxies(headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    ok(Value::Array(state().list_proxies().await.iter().map(|p| p.public_value()).collect()))
}

pub async fn add_proxy(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let object = match body_object(body.clone()) { Ok(object) => object, Err(e) => return gateway_error(e) };
    let id = match require_string(&object, "id") { Ok(id) => id, Err(e) => return gateway_error(e) };
    let proxy: ProxyConfig = match from_body(body) { Ok(proxy) => proxy, Err(e) => return gateway_error(e) };
    match state().upsert_proxy(proxy).await {
        Ok(saved) => { log_admin("proxy.upsert", &id); ok(saved.public_value()) }
        Err(e) => gateway_error(e),
    }
}

pub async fn get_proxy(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    match state().get_proxy(&id).await {
        Some(proxy) => ok(proxy.public_value()),
        None => gateway_error(GatewayError::NotFound(format!("proxy {}", id))),
    }
}

pub async fn update_proxy(headers: HeaderMap, Path(id): Path<String>, Json(patch): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let store = state();
    let current = match store.get_proxy(&id).await {
        Some(proxy) => proxy,
        None => return gateway_error(GatewayError::NotFound(format!("proxy {}", id))),
    };
    let updated: ProxyConfig = match merge_patch(&current, &patch) { Ok(proxy) => proxy, Err(e) => return gateway_error(e) };
    match store.upsert_proxy(updated).await {
        Ok(saved) => { log_admin("proxy.patch", &id); ok(saved.public_value()) }
        Err(e) => gateway_error(e),
    }
}

pub async fn delete_proxy(headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    match state().delete_proxy(&id).await {
        Ok(()) => { log_admin("proxy.delete", &id); ok(serde_json::json!({"status":"ok","deleted":id})) }
        Err(e) => gateway_error(e),
    }
}

/// Smoke test all endpoints of a proxy config through real reqwest proxies.
pub async fn test_proxy(headers: HeaderMap, Path(raw_id): Path<String>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let id = strip_test_suffix(&raw_id).to_string();
    let config = match state().get_proxy(&id).await {
        Some(config) => config,
        None => return gateway_error(GatewayError::NotFound(format!("proxy {}", id))),
    };
    let mut results = Vec::new();
    let target = config.healthcheck_url.clone().unwrap_or_else(|| "https://example.com".to_string());
    for url in config.endpoints() {
        let display = crate::gateway::store::redact_url(&url);
        let outcome = match reqwest::Proxy::all(&url)
            .map_err(|e| e.to_string())
            .and_then(|proxy| reqwest::Client::builder().proxy(proxy).timeout(Duration::from_secs(8)).build().map_err(|e| e.to_string()))
        {
            Ok(client) => {
                let started = Instant::now();
                match client.get(&target).send().await {
                    Ok(response) => {
                        let latency = started.elapsed();
                        let outcome = if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                            ProxyOutcome::Quota
                        } else if response.status().is_server_error() {
                            ProxyOutcome::ServerError
                        } else {
                            ProxyOutcome::Success { latency }
                        };
                        let endpoint = ProxyEndpoint { proxy_id: id.clone(), url: url.clone(), strategy: config.strategy };
                        proxy::report_result(&id, &endpoint, outcome);
                        serde_json::json!({"proxy": display, "status": response.status().as_u16(), "latency_ms": latency.as_millis(), "result": "ok"})
                    }
                    Err(e) => {
                        let endpoint = ProxyEndpoint { proxy_id: id.clone(), url: url.clone(), strategy: config.strategy };
                        proxy::report_result(&id, &endpoint, ProxyOutcome::Timeout);
                        serde_json::json!({"proxy": display, "result": "error", "message": e.to_string()})
                    }
                }
            }
            Err(message) => serde_json::json!({"proxy": display, "result": "error", "message": message}),
        };
        results.push(outcome);
    }
    log_admin("proxy.test", &id);
    ok(serde_json::json!({"id": id, "target": crate::gateway::store::redact_url(&target), "results": results, "health": proxy::health_snapshot(&id).await}))
}

// ---- pools ---------------------------------------------------------------

pub async fn list_pools(headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    ok(Value::Array(state().list_pools().await.iter().map(|p| p.public_value()).collect()))
}

pub async fn put_pool(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let pool: PoolConfig = match from_body(body) { Ok(pool) => pool, Err(e) => return gateway_error(e) };
    let name = pool.name.clone();
    match state().upsert_pool(pool).await {
        Ok(saved) => { log_admin("pool.upsert", &name); ok(saved.public_value()) }
        Err(e) => gateway_error(e),
    }
}

pub async fn put_pool_named(headers: HeaderMap, Path(name): Path<String>, Json(body): Json<Value>) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    let mut object = match body_object(body) { Ok(object) => object, Err(e) => return gateway_error(e) };
    object.insert("name".to_string(), Value::String(name.clone()));
    let pool: PoolConfig = match from_body(Value::Object(object)) { Ok(pool) => pool, Err(e) => return gateway_error(e) };
    match state().upsert_pool(pool).await {
        Ok(saved) => { log_admin("pool.upsert", &name); ok(saved.public_value()) }
        Err(e) => gateway_error(e),
    }
}

/// Admin view of LB/proxy diagnostics (no secrets).
pub async fn gateway_status(headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&headers) { return response; }
    ok(serde_json::json!({
        "pools": Value::Array(state().list_pools().await.iter().map(|p| p.public_value()).collect()),
        "lb": crate::gateway::lb::stats_snapshot(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    // Serialize tests that mutate process env vars; cargo runs tests in parallel.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn authorize_with_valid_portal_admin_cookie_passes() {
        let session_id = crate::portal::new_session("test-admin-token".to_string());
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("ag_portal={session_id}")).unwrap(),
        );
        assert!(authorize(&headers).is_ok());
    }

    #[test]
    fn authorize_with_portal_cookie_no_admin_scope_rejected() {
        let _guard = ENV_LOCK.lock().unwrap();
        // Create a real session (has admin scope), then manually strip the scope
        let session_id = crate::portal::new_session("test-token".to_string());
        crate::portal::portal_sessions().get_mut(&session_id).map(|mut s| {
            s.scopes = vec!["user".to_string()];
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("ag_portal={session_id}")).unwrap(),
        );
        let err = authorize(&headers).unwrap_err();
        assert!(matches!(err.status(), StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED));
    }

    // ponytail: env-mutating cases combined in one test to avoid parallel-test env races.
    #[test]
    fn authorize_no_credentials_403_and_bearer_admin_key_works() {
        let _guard = ENV_LOCK.lock().unwrap();
        let keys = ["AGENTGATE_ADMIN_API_KEYS", "AGENTGATE_ADMIN_API_KEY", "AGENTGATE_ADMIN_KEY", "AGENTGATE_ADMIN_ALLOW_NO_AUTH"];
        let saved: Vec<Option<String>> = keys.iter().map(|k| std::env::var(k).ok()).collect();
        for k in keys {
            std::env::remove_var(k);
        }
        // No credentials + no admin keys configured (keystore empty in test env) => 403 fail-closed.
        let err = authorize(&HeaderMap::new()).unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        // Bearer admin key still works (path unchanged).
        std::env::set_var("AGENTGATE_ADMIN_API_KEYS", "test-bearer-key");
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str("Bearer test-bearer-key").unwrap(),
        );
        assert!(authorize(&headers).is_ok());
        for (k, v) in keys.iter().zip(saved) {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[test]
    fn merge_patch_updates_nested_objects() {
        let mut provider = GatewayProvider::default();
        provider.id = "p1".to_string();
        provider.proxy.mode = crate::gateway::store::ProxyMode::None;
        let patch = serde_json::json!({"proxy": {"mode": "single", "single_url": "http://127.0.0.1:8080"}});
        let updated: GatewayProvider = merge_patch(&provider, &patch).unwrap();
        assert_eq!(updated.id, "p1");
        assert_eq!(updated.proxy.mode, crate::gateway::store::ProxyMode::Single);
        assert_eq!(updated.proxy.single_url.as_deref(), Some("http://127.0.0.1:8080"));
    }

    #[test]
    fn constant_time_eq_is_symmetric() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"short"));
    }

    #[test]
    fn group_model_ids_groups_by_prefix_and_sorts() {
        let ids = vec![
            "cf/w-ai".to_string(),
            "nvidia/nemotron".to_string(),
            "cf/whisper".to_string(),
            "free-forever".to_string(),
            "nvidia/llama".to_string(),
            "kilo-code".to_string(),
            "cf/flux".to_string(),
            "".to_string(),
        ];
        let groups = group_model_ids(ids);
        assert_eq!(groups.len(), 4);
        // largest first (cf: 3), then count desc / prefix asc
        assert_eq!(groups[0]["prefix"], "cf");
        assert_eq!(groups[0]["count"], 3);
        assert_eq!(groups[1]["prefix"], "nvidia");
        assert_eq!(groups[1]["count"], 2);
        // bare ids form single-model groups named by the id itself
        assert_eq!(groups[2]["prefix"], "free-forever");
        assert_eq!(groups[2]["count"], 1);
        assert_eq!(groups[3]["prefix"], "kilo-code");
        assert_eq!(groups[3]["models"][0], "kilo-code");
    }

    #[test]
    fn test_merge_provider_list() {
        let gateway = vec![serde_json::json!({"id": "g1", "mode": "cli"})];
        let config = vec![
            crate::config::ProviderConfig { id: "g1".to_string(), ..Default::default() },
            crate::config::ProviderConfig { id: "c1".to_string(), provider_type: "http_openai_compatible".to_string(), ..Default::default() },
        ];
        let merged = merge_provider_list(gateway, &config);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["id"], "g1");
        assert_eq!(merged[1]["id"], "c1");
        assert_eq!(merged[1]["mode"], "http");
    }
}
