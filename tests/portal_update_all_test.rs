//! Portal auth (login/logout/me), CSRF guard, and update-all orchestrator.
//!
//! Uses `agentgate::api::api()` with a real `ServiceRegistry`, plus
//! `agentgate::portal::install_event_sender` to seed the cluster event bus
//! so `GET /internal/cluster/events` can be exercised via SSE.

use agentgate::api::api;
use agentgate::config::Config;
use agentgate::portal::{install_event_sender, new_session, delete_session};
use agentgate::service::ServiceRegistry;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use std::sync::Arc;
use std::time::Duration;
use tower::util::ServiceExt;

fn cfg_default() -> Config {
    let mut c = Config::default();
    c.cluster.mode = "master".to_string();
    c.cluster.node_id = "master1".to_string();
    c
}

async fn app_with(cfg: Config) -> axum::Router {
    let reg = Arc::new(ServiceRegistry::new());
    *reg.config.write().await = cfg;
    api().with_state(reg)
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>, HeaderMap) {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(k, v);
    }
    let req = b.body(Body::from(body)).expect("build request");
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("read body");
    (status, bytes.to_vec(), resp_headers)
}

fn set_cookie_header(hdrs: &HeaderMap) -> Option<String> {
    hdrs.get("set-cookie").and_then(|v| v.to_str().ok()).map(|s| s.to_string())
}

/// Extract the raw `ag_portal=<sid>` value from a Set-Cookie header.
fn portal_session_value(set_cookie: &str) -> Option<String> {
    set_cookie
        .split(';')
        .map(str::trim)
        .find(|c| c.starts_with("ag_portal="))
        .map(|c| c.trim_start_matches("ag_portal=").to_string())
}

#[tokio::test]
async fn portal_auth_login_me_logout_flow() {
    install_event_sender(tokio::sync::broadcast::channel(512).0);
    let app = app_with(cfg_default()).await;

    // ── login: any API key accepted when keystore auth disabled (dev mode) ──
    let (st, _, hdrs) = call(
        &app,
        "POST",
        "/auth/login",
        vec![
            ("content-type", "application/json".to_string()),
            ("x-portal-csrf", "1".to_string()),
        ],
        serde_json::to_vec(&serde_json::json!({"api_key": "dev-test-key"})).unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "login should succeed in dev mode");

    let set_cookie = set_cookie_header(&hdrs).expect("Set-Cookie present");
    let sid = portal_session_value(&set_cookie).expect("ag_portal session in cookie");

    // ── me: valid session returns scope list ─────────────────────────────────
    let (st, body, _) = call(
        &app,
        "GET",
        "/auth/me",
        vec![("cookie", format!("ag_portal={sid}"))],
        vec![],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let me: serde_json::Value = serde_json::from_slice(&body).expect("json me");
    assert_eq!(me["session_id"], sid);
    assert!(me["scopes"].as_array().is_some());

    // ── me: unknown / expired session -> 401 ─────────────────────────────────
    let (st, _, _) = call(
        &app,
        "GET",
        "/auth/me",
        vec![("cookie", "ag_portal=deadbeef".to_string())],
        vec![],
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // ── logout: cookie removed, session gone server-side ─────────────────────
    let (st, _, hdrs) = call(
        &app,
        "POST",
        "/auth/logout",
        vec![
            ("cookie", format!("ag_portal={sid}")),
            ("x-portal-csrf", "1".to_string()),
        ],
        vec![],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let set_cookie_out = set_cookie_header(&hdrs).expect("Set-Cookie to clear");
    assert!(set_cookie_out.contains("ag_portal=deleted"), "cookie must be cleared: {set_cookie_out}");

    // after logout, same session id should no longer be valid
    let (st, _, _) = call(
        &app,
        "GET",
        "/auth/me",
        vec![("cookie", format!("ag_portal={sid}"))],
        vec![],
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "session removed after logout");
}

/// CSRF: `POST /internal/cluster/update-all` with portal session cookie but
/// without `X-Portal-CSRF` header must return 403.
#[tokio::test]
async fn update_all_rejects_missing_csrf_header() {
    install_event_sender(tokio::sync::broadcast::channel(512).0);
    let app = app_with(cfg_default()).await;

    let sid = new_session("dev-csrf-key".into());
    let payload = serde_json::to_vec(&serde_json::json!({
        "version": "9.9.9",
        "artifacts": {"linux_x86_64": "aWQ="}
    }))
    .unwrap();

    // No CSRF header -> 403
    let (st, _, _) = call(
        &app,
        "POST",
        "/internal/cluster/update-all",
        vec![
            ("content-type", "application/json".to_string()),
            ("cookie", format!("ag_portal={sid}")),
        ],
        payload.clone(),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "missing X-Portal-CSRF with portal session must be rejected"
    );

    // With CSRF header -> not 403 (may be 400/200 since no eligible nodes)
    let (st2, _, _) = call(
        &app,
        "POST",
        "/internal/cluster/update-all",
        vec![
            ("content-type", "application/json".to_string()),
            ("cookie", format!("ag_portal={sid}")),
            ("x-portal-csrf", "1".to_string()),
        ],
        payload,
    )
    .await;
    assert_eq!(
        st2,
        StatusCode::BAD_REQUEST,
        "with CSRF header the guard must pass and an empty cluster must 400; got {st2}"
    );

    delete_session(&sid);
}

/// A cluster bearer token (no portal cookie) can drive update-all without CSRF.
#[tokio::test]
async fn update_all_accepts_cluster_bearer_token() {
    install_event_sender(tokio::sync::broadcast::channel(512).0);
    let mut locked = cfg_default();
    locked.cluster.node_auth_token = Some("cluster-test-token".to_string());
    let app = app_with(locked).await;

    let payload = serde_json::to_vec(&serde_json::json!({
        "version": "1.0.0",
        "artifacts": {"linux_x86_64": "aWQ="}
    }))
    .unwrap();

    let (st, _, _) = call(
        &app,
        "POST",
        "/internal/cluster/update-all",
        vec![
            ("content-type", "application/json".to_string()),
            ("authorization", "Bearer cluster-test-token".to_string()),
        ],
        payload,
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "bearer auth must pass without CSRF; empty cluster then 400"
    );
}

/// `POST /internal/cluster/update-all/cancel` flips the cooperative flag.
#[tokio::test]
async fn update_all_cancel_sets_cooperative_flag() {
    install_event_sender(tokio::sync::broadcast::channel(512).0);
    agentgate::portal::reset_update_all_cancel();
    let app = app_with(cfg_default()).await;

    let sid = new_session("dev-cancel-key".into());
    let (st, _, _) = call(
        &app,
        "POST",
        "/internal/cluster/update-all/cancel",
        vec![
            ("cookie", format!("ag_portal={sid}")),
            ("x-portal-csrf", "1".to_string()),
        ],
        vec![],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        agentgate::portal::is_update_all_cancelled(),
        "cancel endpoint must set the cooperative flag"
    );
    agentgate::portal::reset_update_all_cancel();
    delete_session(&sid);
}

/// `GET /internal/cluster/events` returns a valid SSE stream (text/event-stream).
/// The stream is infinite by design, so only the response head and the first
/// frame are read (with a timeout) instead of draining the body.
#[tokio::test]
async fn cluster_events_sse_stream() {
    use futures::StreamExt;

    install_event_sender(tokio::sync::broadcast::channel(512).0);
    let app = app_with(cfg_default()).await;

    let req = Request::builder()
        .method("GET")
        .uri("/internal/cluster/events")
        .body(Body::empty())
        .expect("build request");
    let resp = app.oneshot(req).await.expect("oneshot");
    assert_eq!(resp.status(), StatusCode::OK, "SSE stream must be 200");
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(
        ct.contains("text/event-stream"),
        "SSE content-type expected, got: {ct}"
    );

    // First frame must be the initial node snapshot.
    let mut stream = resp.into_body().into_data_stream();
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("first SSE frame within 2s")
        .expect("stream has a first chunk")
        .expect("first chunk ok");
    let text = String::from_utf8_lossy(&first);
    assert!(
        text.contains("node-snapshot") || text.contains("data:"),
        "first SSE frame should be the node snapshot: {text}"
    );
}

/// Unauthenticated call to `update-all` (no cookie, no cluster token) -> 401.
#[tokio::test]
async fn update_all_requires_auth() {
    install_event_sender(tokio::sync::broadcast::channel(512).0);
    let mut locked = cfg_default();
    locked.cluster.node_auth_token = Some("cluster-test-token".to_string());
    let app = app_with(locked).await;

    let payload = serde_json::to_vec(&serde_json::json!({
        "version": "1.0.0",
        "artifacts": {"linux_x86_64": "aWQ="}
    }))
    .unwrap();

    let (st, _, _) = call(
        &app,
        "POST",
        "/internal/cluster/update-all",
        vec![("content-type", "application/json".to_string())],
        payload,
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "no session and no cluster token must be 401"
    );
}
