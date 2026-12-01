//! Regresi: model yang quota-disabled TIDAK boleh diteruskan ke opencode CLI.
//! Sesuai kebijakan saat ini, request ke model quota-disabled di-reroute ke
//! `opencode/9router/free-forever` (aggregator, tidak pernah di-disable), jadi
//! CLI boleh dipanggil -- tetapi TIDAK dengan model yang disabled.

use agentgate::api::api;
use agentgate::provider::{CliProvider, ProviderResponse};
use agentgate::reasoning::{FinishReason, RunEvent};
use agentgate::service::ServiceRegistry;
use agentgate::types::ChatCompletionRequest;
use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::sync::mpsc;

/// Provider spy: mencatat model yang dipanggil dan jumlah panggilan.
struct SpyProvider {
    calls: Arc<AtomicUsize>,
    models: Arc<Mutex<Vec<String>>>,
}

impl SpyProvider {
    fn record(&self, model: &str) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.models.lock().unwrap().push(model.to_string());
    }
}

#[async_trait]
impl CliProvider for SpyProvider {
    fn id(&self) -> String { "opencode".into() }
    fn bin(&self) -> Option<String> { Some("opencode".into()) }
    fn models(&self) -> Vec<String> {
        vec![
            "opencode/beam-free".into(),
            "opencode/9router/free-forever".into(),
        ]
    }
    fn is_available(&self) -> bool { true }
    fn set_available(&mut self, _v: bool) {}
    async fn check_available(&self) -> bool { true }
    async fn scan_models(&self) -> Result<Vec<String>, anyhow::Error> { Ok(self.models()) }
    async fn send_chat_completion(
        &self, m: &str, _r: ChatCompletionRequest,
    ) -> Result<ProviderResponse, anyhow::Error> {
        self.record(m);
        Ok(ProviderResponse::Success {
            content: "fallback-ran".into(), reasoning: None, tool_calls: None,
            session_id: None, mcp_session_id: None,
        })
    }
    async fn send_chat_completion_stream(
        &self, m: &str, _r: ChatCompletionRequest, tx: mpsc::Sender<RunEvent>,
    ) -> Result<(), anyhow::Error> {
        self.record(m);
        let _ = tx.send(RunEvent::Text { text: "fallback-ran".into() }).await;
        let _ = tx.send(RunEvent::Done { reason: FinishReason::Stop }).await;
        Ok(())
    }
}

fn registry_with(calls: Arc<AtomicUsize>, models: Arc<Mutex<Vec<String>>>) -> ServiceRegistry {
    let mut registry = ServiceRegistry::new();
    registry.first_token_timeout = std::time::Duration::from_secs(600);
    let _ = calls;
    let _ = models;
    registry
}

fn spy() -> (Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>, SpyProvider) {
    let calls = Arc::new(AtomicUsize::new(0));
    let models = Arc::new(Mutex::new(Vec::new()));
    let provider = SpyProvider { calls: calls.clone(), models: models.clone() };
    (calls, models, provider)
}

fn assert_disabled_model_never_called(models: &Arc<Mutex<Vec<String>>>) {
    let called = models.lock().unwrap().clone();
    assert!(
        !called.iter().any(|m| m == "opencode/beam-free"),
        "quota-disabled model was forwarded to CLI: {called:?}"
    );
}

#[tokio::test]
async fn quota_disabled_non_stream_never_forwards_disabled_model() {
    let (calls, models, provider) = spy();
    let mut registry = registry_with(calls, models.clone());
    registry.register(Box::new(provider)).await;
    registry.mark_model_quota_disabled("opencode", "opencode/beam-free", "quota_exhausted").await;

    let app = api().with_state(Arc::new(registry));
    let body = serde_json::json!({
        "model": "opencode/beam-free",
        "messages": [{ "role": "user", "content": "hi" }],
        "stream": false,
    });
    let req = Request::builder()
        .uri("/v1/chat/completions")
        .method(axum::http::Method::POST)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string())).unwrap();
    let resp: Response = tower::util::ServiceExt::oneshot(app, req).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK, "quota-disabled model should reroute to free-forever");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("fallback-ran"), "expected fallback provider response, got: {text}");
    assert_disabled_model_never_called(&models);
}

#[tokio::test]
async fn quota_disabled_stream_never_forwards_disabled_model() {
    let (calls, models, provider) = spy();
    let mut registry = registry_with(calls, models.clone());
    registry.register(Box::new(provider)).await;
    registry.mark_model_quota_disabled("opencode", "opencode/beam-free", "quota_exhausted").await;

    let app = api().with_state(Arc::new(registry));
    let body = serde_json::json!({
        "model": "opencode/beam-free",
        "messages": [{ "role": "user", "content": "hi" }],
        "stream": true,
    });
    let req = Request::builder()
        .uri("/v1/chat/completions")
        .method(axum::http::Method::POST)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string())).unwrap();
    let resp: Response = tower::util::ServiceExt::oneshot(app, req).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);

    assert!(text.contains("fallback-ran"), "expected fallback provider response, got: {text}");
    assert_disabled_model_never_called(&models);
}

#[tokio::test]
async fn free_forever_is_never_treated_as_quota_disabled() {
    let (calls, models, provider) = spy();
    let mut registry = registry_with(calls, models.clone());
    registry.register(Box::new(provider)).await;
    registry.mark_model_quota_disabled("opencode", "opencode/9router/free-forever", "quota_exhausted").await;

    let app = api().with_state(Arc::new(registry));
    let body = serde_json::json!({
        "model": "opencode/9router/free-forever",
        "messages": [{ "role": "user", "content": "hi" }],
        "stream": false,
    });
    let req = Request::builder()
        .uri("/v1/chat/completions")
        .method(axum::http::Method::POST)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string())).unwrap();
    let resp: Response = tower::util::ServiceExt::oneshot(app, req).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK, "aggregator must stay usable");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("fallback-ran"), "aggregator should still be forwarded, got: {text}");
    let called = models.lock().unwrap().clone();
    assert!(called.contains(&"opencode/9router/free-forever".to_string()), "aggregator not called: {called:?}");
}
