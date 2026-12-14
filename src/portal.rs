//! Portal session management, cookie handling, and event bus.

use dashmap::DashMap;
use ring::rand::{SecureRandom, SystemRandom};
use std::sync::OnceLock;
use chrono::Utc;
use axum::http::HeaderMap;
use serde::Serialize;

const MAX_SESSIONS: usize = 128;
const SESSION_TTL_SECS: i64 = 12 * 3600; // 12 hours

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PortalAuthMode {
    DevOpen,
    AdminEnv,
    AdminKeystore,
}

pub fn auth_mode_string(mode: &PortalAuthMode) -> &'static str {
    match mode {
        PortalAuthMode::DevOpen => "dev-open",
        PortalAuthMode::AdminEnv => "admin-env",
        PortalAuthMode::AdminKeystore => "admin-keystore",
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PortalSessionData {
    pub session_id: String,
    pub auth_mode: PortalAuthMode,
    pub expires_at: i64,
    #[serde(skip)]
    pub token: String,
    pub scopes: Vec<String>,
}

static PORTAL_SESSIONS: OnceLock<DashMap<String, PortalSessionData>> = OnceLock::new();

pub fn portal_sessions() -> &'static DashMap<String, PortalSessionData> {
    PORTAL_SESSIONS.get_or_init(DashMap::new)
}

// Pure helpers for cap/TTL sweep — usable in tests with local DashMap
fn sweep_map(sessions: &DashMap<String, PortalSessionData>) {
    let now = Utc::now().timestamp();
    sessions.retain(|_, s| s.expires_at >= now);
}

fn enforce_cap(sessions: &DashMap<String, PortalSessionData>) {
    let over = sessions.len().saturating_sub(MAX_SESSIONS);
    if over == 0 { return; }
    let mut entries: Vec<(i64, String)> = sessions.iter().map(|e| (e.expires_at, e.key().clone())).collect();
    entries.sort_by_key(|(expires, _)| *expires); // Sort by expires_at ascending
    for (_, key) in entries.into_iter().take(over) {
        sessions.remove(&key);
    }
}

fn sweep_expired_sessions() {
    let sessions = portal_sessions();
    sweep_map(sessions);
    enforce_cap(sessions);
}

pub fn validate_login_token(token: &str) -> bool {
    if !crate::keystore::auth_enabled() {
        let env_keys = crate::admin::admin_keys_from_env();
        env_keys.is_empty() || env_keys.iter().any(|k| k == token)
    } else if crate::admin::admin_keys_from_env().iter().any(|k| k == token) {
        true
    } else {
        match crate::keystore::keystore() {
            Some(store) => {
                store.admin_keys().iter().any(|k| k == token)
                    || store.authenticate(token).map(|id| id.has_scope("admin")).unwrap_or(false)
            }
            None => false,
        }
    }
}

/// Classify how a login token was accepted (for /auth/me and cookie flags).
pub fn auth_mode_for_token(token: &str) -> PortalAuthMode {
    let env_keys = crate::admin::admin_keys_from_env();
    if !crate::keystore::auth_enabled() && env_keys.is_empty() {
        PortalAuthMode::DevOpen
    } else if env_keys.iter().any(|k| k == token) {
        PortalAuthMode::AdminEnv
    } else {
        PortalAuthMode::AdminKeystore
    }
}

pub fn new_session(admin_token: String) -> String {
    let mut buf = [0u8; 32];
    SystemRandom::new().fill(&mut buf).unwrap();
    let session_id: String = buf.iter().map(|b| format!("{:02x}", b)).collect();
    let now = Utc::now().timestamp();
    let expires_at = now + SESSION_TTL_SECS;

    let auth_mode = auth_mode_for_token(&admin_token);

    let scopes = vec!["admin".to_string(), "*".to_string()];

    let sessions = portal_sessions();
    sessions.insert(session_id.clone(), PortalSessionData {
        session_id: session_id.clone(),
        auth_mode,
        expires_at,
        token: admin_token,
        scopes,
    });
    sweep_map(sessions);
    enforce_cap(sessions);
    session_id
}

pub fn delete_session(session_id: &str) {
    portal_sessions().remove(session_id);
}

/// Raw session id from the portal cookie (for logout), no validation.
pub fn portal_session_id_from_headers(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(axum::http::header::COOKIE).and_then(|v| v.to_str().ok())?;
    cookie
        .split(';')
        .map(str::trim)
        .find_map(|c| c.strip_prefix("ag_portal="))
        .map(str::to_string)
}

pub fn get_session_data_from_headers(headers: &HeaderMap) -> Option<PortalSessionData> {
    let cookie_header = headers.get(axum::http::header::COOKIE).and_then(|v| v.to_str().ok())?;
    let Some(session_id) = cookie_header.split(';').map(str::trim).find_map(|c| c.strip_prefix("ag_portal=")) else { return None };

    let now = Utc::now().timestamp();
    let sessions = portal_sessions();
    let expired = if let Some(mut session_data) = sessions.get_mut(session_id) {
        if session_data.expires_at >= now {
            session_data.expires_at = now + SESSION_TTL_SECS;
            return Some(session_data.clone());
        }
        true
    } else {
        false
    };
    if expired {
        sessions.remove(session_id);
    }
    None
}

pub fn portal_session_valid(cookie_header: Option<&str>) -> bool {
    let Some(cookie) = cookie_header else { return false };
    let Some(session_id) = cookie.split(';').map(str::trim).find_map(|c| c.strip_prefix("ag_portal=")) else { return false };
    let now = Utc::now().timestamp();
    let sessions = portal_sessions();
    let valid = if let Some(mut session_data) = sessions.get_mut(session_id) {
        if session_data.expires_at >= now {
            session_data.expires_at = now + SESSION_TTL_SECS;
            return true;
        }
        false
    } else {
        false
    };
    if !valid {
        sessions.remove(session_id);
    }
    valid
}

pub fn set_portal_cookie(session_id: &str, is_https: bool) -> String {
    let secure_flag = if is_https { "; Secure" } else { "" };
    format!("ag_portal={session_id}; HttpOnly; Path=/; SameSite=Strict; Max-Age={SESSION_TTL_SECS}{secure_flag}")
}

pub fn delete_portal_cookie(is_https: bool) -> String {
    let secure_flag = if is_https { "; Secure" } else { "" };
    format!("ag_portal=deleted; HttpOnly; Path=/; SameSite=Strict; Max-Age=0{secure_flag}")
}

pub fn has_portal_session(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(axum::http::header::COOKIE).and_then(|v| v.to_str().ok())?;
    let session_id = cookie.split(';').map(str::trim).find_map(|c| c.strip_prefix("ag_portal="))?;
    let now = Utc::now().timestamp();
    let sessions = portal_sessions();
    let (expired, token) = if let Some(mut data) = sessions.get_mut(session_id) {
        if data.expires_at >= now {
            data.expires_at = now + SESSION_TTL_SECS;
            (false, Some(data.token.clone()))
        } else {
            (true, None)
        }
    } else {
        (false, None)
    };
    if expired {
        sessions.remove(session_id);
    }
    token
}

// ── Event Bus for Cluster SSE Emitter (§5) ───────────────────────────────────

static EVENT_SINK: OnceLock<tokio::sync::broadcast::Sender<serde_json::Value>> = OnceLock::new();

pub fn install_event_sender(tx: tokio::sync::broadcast::Sender<serde_json::Value>) {
    let _ = EVENT_SINK.set(tx);
}

pub fn subscribe_events() -> tokio::sync::broadcast::Receiver<serde_json::Value> {
    EVENT_SINK.get_or_init(|| tokio::sync::broadcast::channel(512).0).subscribe()
}

pub fn emit_cluster_event(event: serde_json::Value) {
    if let Some(tx) = EVENT_SINK.get() {
        let _ = tx.send(event);
    }
}

/// Emit an update-all progress event onto the cluster event bus (§7).
pub fn emit_update_progress(p: &UpdateProgress) {
    emit_cluster_event(serde_json::json!({
        "event": "update-progress",
        "ts": chrono::Utc::now().to_rfc3339(),
        "run_version": p.run_version,
        "node_id": p.node_id,
        "index": p.index,
        "total": p.total,
        "state": p.state,
        "progress": p.progress,
    }));
}

pub fn send_event(event: serde_json::Value) -> axum::response::sse::Event {
    axum::response::sse::Event::default().data(event.to_string())
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateProgress {
    pub run_version: String,
    pub node_id: String,
    pub index: usize,
    pub total: usize,
    pub state: String,
    pub progress: f32,
}

// ── Update-All Orchestrator & Cancel Support (§7) ─────────────────────────────

static UPDATE_ALL_CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn cancel_update_all() {
    UPDATE_ALL_CANCELLED.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn reset_update_all_cancel() {
    UPDATE_ALL_CANCELLED.store(false, std::sync::atomic::Ordering::SeqCst);
}

pub fn is_update_all_cancelled() -> bool {
    UPDATE_ALL_CANCELLED.load(std::sync::atomic::Ordering::SeqCst)
}

static UPDATE_ALL_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn try_begin_update_all() -> bool {
    UPDATE_ALL_RUNNING.compare_exchange(false, true, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst).is_ok()
}

pub fn finish_update_all() {
    UPDATE_ALL_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
}

pub fn is_update_all_running() -> bool {
    UPDATE_ALL_RUNNING.load(std::sync::atomic::Ordering::SeqCst)
}

// ── Login rate limit: 5 failures / 60s / IP (spec §3) ─────────────────────────

const LOGIN_MAX_FAILURES: u32 = 5;
const LOGIN_WINDOW_SECS: i64 = 60;

static LOGIN_FAILURES: OnceLock<DashMap<String, (i64, u32)>> = OnceLock::new();

fn login_failures() -> &'static DashMap<String, (i64, u32)> {
    LOGIN_FAILURES.get_or_init(DashMap::new)
}

fn record_login_failure_map(map: &DashMap<String, (i64, u32)>, ip: &str, now: i64) -> bool {
    match map.get_mut(ip) {
        Some(mut e) => {
            if now - e.0 >= LOGIN_WINDOW_SECS {
                *e = (now, 1);
            } else {
                e.1 += 1;
            }
            e.1 > LOGIN_MAX_FAILURES
        }
        None => {
            map.insert(ip.to_string(), (now, 1));
            false
        }
    }
}

fn login_rate_limited_map(map: &DashMap<String, (i64, u32)>, ip: &str, now: i64) -> bool {
    map.get(ip).map(|e| now - e.0 < LOGIN_WINDOW_SECS && e.1 > LOGIN_MAX_FAILURES).unwrap_or(false)
}

pub fn record_login_failure(ip: &str) -> bool {
    record_login_failure_map(login_failures(), ip, Utc::now().timestamp())
}

pub fn login_rate_limited(ip: &str) -> bool {
    login_rate_limited_map(login_failures(), ip, Utc::now().timestamp())
}

pub fn clear_login_failures(ip: &str) {
    login_failures().remove(ip);
}

// ── CSRF Guard ─────────────────────────────────────────────────────────────────

pub fn is_csrf_ok(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::HeaderName::from_static("x-portal-csrf"))
        .and_then(|v| v.to_str().ok())
        == Some("1")
}

pub fn is_csrf_required(headers: &HeaderMap, method: &str, path: &str) -> bool {
    // Spec §3: every cookie-authenticated (portal session) mutating request
    // must carry `X-Portal-CSRF: 1`. Bearer-authenticated calls are exempt.
    let cookie_auth = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .map(|c| c.contains("ag_portal="))
        .unwrap_or(false);
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.starts_with("Bearer "))
        .unwrap_or(false);
    let mutating = matches!(method, "POST" | "PUT" | "PATCH" | "DELETE");
    let scoped = path.starts_with("/admin") || path.starts_with("/internal/cluster") || path.starts_with("/auth");
    cookie_auth && !bearer && mutating && scoped
}



// ── Unit tests (§4) ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    #[test]
    fn session_creation_and_retrieval() {
        let sid = new_session("test-admin-token".to_string());
        let headers = HeaderMap::from_iter([
            (
                axum::http::header::COOKIE,
                axum::http::HeaderValue::from_str(&format!("ag_portal={sid}")).unwrap(),
            ),
        ]);
        let data = get_session_data_from_headers(&headers).expect("session should exist");
        assert_eq!(data.session_id, sid);
        assert_eq!(data.scopes, vec!["admin".to_string(), "*".to_string()]);
    }

    #[test]
    fn session_expiry_removes_session() {
        let sid = new_session("test-token".to_string());
        {
            let sessions = portal_sessions();
            if let Some(mut d) = sessions.get_mut(&sid) {
                d.expires_at = 0;
            }
        }
        let headers = HeaderMap::from_iter([
            (
                axum::http::header::COOKIE,
                axum::http::HeaderValue::from_str(&format!("ag_portal={sid}")).unwrap(),
            ),
        ]);
        assert!(
            get_session_data_from_headers(&headers).is_none(),
            "expired session should not be retrieved"
        );
    }

    #[test]
    fn sweep_removes_expired_sessions() {
        let expired_sid = new_session("expired".to_string());
        let valid_sid = new_session("valid".to_string());
        {
            let sessions = portal_sessions();
            if let Some(mut d) = sessions.get_mut(&expired_sid) {
                d.expires_at = 0;
            }
        }
        sweep_expired_sessions();
        assert!(portal_sessions().get(&expired_sid).is_none());
        assert!(portal_sessions().get(&valid_sid).is_some());
    }

    #[test]
    fn cookie_flags_include_http_only_and_samesite() {
        let cookie = set_portal_cookie("abc123", false);
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Strict"));
        assert!(cookie.contains("Max-Age=43200"));
        assert!(!cookie.contains("Secure"));
    }

    #[test]
    fn cookie_flags_secure_when_https() {
        let cookie = set_portal_cookie("abc123", true);
        assert!(cookie.contains(" Secure"));
        assert!(cookie.contains("HttpOnly"));
    }

    #[test]
    fn delete_cookie_has_max_age_zero() {
        let cookie = delete_portal_cookie(false);
        assert!(cookie.contains("Max-Age=0"));
        assert!(cookie.contains("HttpOnly"));
        assert!(!cookie.contains("Secure"), "plain-http delete must not set Secure");
        assert!(delete_portal_cookie(true).contains("Secure"));
    }

    #[test]
    fn portal_session_valid_rejects_missing_cookie() {
        assert!(!portal_session_valid(None));
    }

    #[test]
    fn portal_session_valid_rejects_unknown_session() {
        let headers = HeaderMap::from_iter([(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str("ag_portal=nonexistent").unwrap(),
        )]);
        let cookie = headers.get(axum::http::header::COOKIE).and_then(|v| v.to_str().ok());
        assert!(!portal_session_valid(cookie));
    }

    #[test]
    fn auth_mode_strings_match_spec() {
        assert_eq!(auth_mode_string(&PortalAuthMode::DevOpen), "dev-open");
        assert_eq!(auth_mode_string(&PortalAuthMode::AdminEnv), "admin-env");
        assert_eq!(auth_mode_string(&PortalAuthMode::AdminKeystore), "admin-keystore");
    }

    #[test]
    fn serialize_update_progress_has_required_fields() {
        let p = UpdateProgress {
            run_version: "0.3.67".to_string(),
            node_id: "node-1".to_string(),
            index: 1,
            total: 3,
            state: "pushing".to_string(),
            progress: 0.5,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"run_version\":\"0.3.67\""));
        assert!(json.contains("\"node_id\":\"node-1\""));
        assert!(json.contains("\"index\":1"));
        assert!(json.contains("\"total\":3"));
        assert!(json.contains("\"state\":\"pushing\""));
        assert!(json.contains("\"progress\":0.5"));
    }

    #[test]
    fn sweep_map_removes_expired_on_local_map() {
        let map: DashMap<String, PortalSessionData> = DashMap::new();
        let now = Utc::now().timestamp();
        let mk = |exp: i64| PortalSessionData {
            session_id: "x".into(),
            auth_mode: PortalAuthMode::DevOpen,
            expires_at: exp,
            token: "t".into(),
            scopes: vec![],
        };
        map.insert("old".into(), mk(now - 1));
        map.insert("new".into(), mk(now + 100));
        sweep_map(&map);
        assert!(map.get("old").is_none());
        assert!(map.get("new").is_some());
    }

    #[test]
    fn cap_evicts_oldest_on_local_map() {
        let map: DashMap<String, PortalSessionData> = DashMap::new();
        let now = Utc::now().timestamp();
        for i in 0..=(MAX_SESSIONS as i64) {
            map.insert(
                format!("k{i}"),
                PortalSessionData {
                    session_id: format!("k{i}"),
                    auth_mode: PortalAuthMode::DevOpen,
                    expires_at: now + i + 2000,
                    token: "t".into(),
                    scopes: vec![],
                },
            );
        }
        enforce_cap(&map);
        assert_eq!(map.len(), MAX_SESSIONS);
        assert!(map.get("k0").is_none(), "oldest (smallest expires_at) evicted first");
        assert!(map.get(&format!("k{MAX_SESSIONS}")).is_some());
    }

    #[test]
    fn login_rate_limit_allows_then_blocks() {
        let map: DashMap<String, (i64, u32)> = DashMap::new();
        let now = Utc::now().timestamp();
        for _ in 0..LOGIN_MAX_FAILURES { assert!(!record_login_failure_map(&map, "1.2.3.4", now)); }
        assert!(record_login_failure_map(&map, "1.2.3.4", now), "6th failure within window exceeds");
        assert!(login_rate_limited_map(&map, "1.2.3.4", now));
        assert!(!login_rate_limited_map(&map, "5.6.7.8", now));
        assert!(!login_rate_limited_map(&map, "1.2.3.4", now + LOGIN_WINDOW_SECS + 1));
    }

    #[test]
    fn csrf_required_rules() {
        let mut h = HeaderMap::new();
        assert!(!is_csrf_required(&h, "POST", "/admin/keys"));
        h.insert(axum::http::header::COOKIE, axum::http::HeaderValue::from_str("ag_portal=abc").unwrap());
        assert!(is_csrf_required(&h, "POST", "/admin/keys"));
        assert!(!is_csrf_required(&h, "GET", "/admin/keys"));
        h.insert(axum::http::header::AUTHORIZATION, axum::http::HeaderValue::from_str("Bearer x").unwrap());
        assert!(!is_csrf_required(&h, "POST", "/admin/keys"), "Bearer calls unaffected");
        assert!(!is_csrf_required(&h, "POST", "/v1/chat/completions"), "out of portal scope");
    }

    #[test]
    fn event_bus_lag_produces_lagged_error() {
        let mut rx = subscribe_events();
        for i in 0..600 {
            emit_cluster_event(serde_json::json!({"event": "t", "i": i}));
        }
        match rx.try_recv() {
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => assert!(n >= 1),
            other => panic!("expected Lagged, got {:?}", other.map(|_| "Ok(value)").unwrap_or("Empty")),
        }
    }
}
