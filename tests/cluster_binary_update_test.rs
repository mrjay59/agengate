//! Master-push binary update: node-side endpoint behavior (auth gate,
//! sha256 verification, backup + swap, rollback) and master-side guards
//! (self-update rejection, unknown node). The node target path is redirected
//! via AGENTGATE_BINARY_PATH to a temp copy so the real binaries are never
//! touched, and the scheduled restart-exit is disabled in that test mode.

use agentgate::api::api;
use agentgate::cluster::sha256_hex;
use agentgate::config::Config;
use agentgate::service::ServiceRegistry;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use std::path::PathBuf;
use std::sync::{Arc, Once};
use tower::util::ServiceExt;

static SETUP: Once = Once::new();

fn parse_version(exe: &str) -> String {
    if let Ok(out) = std::process::Command::new(exe).arg("--version").output() {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if let Some(v) = text
            .split_whitespace()
            .filter(|t| t.contains('.') && t.chars().all(|c| c.is_ascii_digit() || c == '.'))
            .last()
        {
            return v.to_string();
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

/// Returns (target_path, version, bytes_a, bytes_b) where bytes_b is bytes_a
/// plus one trailing overlay byte (still a runnable binary, observably
/// different content for swap assertions).
fn setup() -> (PathBuf, String, Vec<u8>, Vec<u8>) {
    let exe = std::env::var("CARGO_BIN_EXE_agentgate").expect("agentgate bin built for integration tests");
    let bytes_a = std::fs::read(&exe).expect("read agentgate bin");
    let mut bytes_b = bytes_a.clone();
    bytes_b.push(0);
    let version = parse_version(&exe);
    let dir = std::env::temp_dir().join(format!("agentgate-update-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let target = dir.join(if cfg!(windows) { "agentgate.exe" } else { "agentgate" });
    let target_clone = target.clone();
    let initial = bytes_a.clone();
    SETUP.call_once(|| {
        std::env::set_var("AGENTGATE_BINARY_PATH", &target_clone);
        std::fs::write(&target_clone, &initial).expect("seed target binary");
    });
    (target, version, bytes_a, bytes_b)
}

fn cfg_with(mode: &str, token: Option<&str>) -> Config {
    let mut c = Config::default();
    c.cluster.mode = mode.to_string();
    c.cluster.node_id = if mode == "master" { "master1".to_string() } else { "test-node".to_string() };
    c.cluster.join_token = token.map(|s| s.to_string());
    c.cluster.node_auth_token = None;
    c.cluster.allow_binary_update = None;
    c
}

async fn app_with(cfg: Config) -> axum::Router {
    let reg = Arc::new(ServiceRegistry::new());
    *reg.config.write().await = cfg;
    api().with_state(reg)
}

async fn call(
    app: axum::Router,
    method: &str,
    uri: &str,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        b = b.header(k, v);
    }
    let req = b.body(Body::from(body)).expect("build request");
    let resp = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("read body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
async fn node_binary_update_flow() {
    let (target, version, bytes_a, bytes_b) = setup();
    std::fs::write(&target, &bytes_a).expect("reset target to A");

    // 1) Not enabled: no token configured and no explicit opt-in -> 403.
    let app = app_with(cfg_with("node", None)).await;
    let (st, _) = call(
        app,
        "POST",
        "/internal/cluster/update-binary",
        vec![
            ("x-update-version", version.clone()),
            ("x-update-sha256", sha256_hex(&bytes_b)),
        ],
        bytes_b.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(std::fs::read(&target).expect("read target"), bytes_a);

    // 2) Wrong token -> 401.
    let app = app_with(cfg_with("node", Some("secret-token"))).await;
    let (st, _) = call(
        app.clone(),
        "POST",
        "/internal/cluster/update-binary",
        vec![
            ("authorization", "Bearer wrong-token".to_string()),
            ("x-update-version", version.clone()),
            ("x-update-sha256", sha256_hex(&bytes_b)),
        ],
        bytes_b.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(std::fs::read(&target).expect("read target"), bytes_a);

    // 3) Sha256 mismatch -> 400, binary untouched.
    let (st, _) = call(
        app.clone(),
        "POST",
        "/internal/cluster/update-binary",
        vec![
            ("authorization", "Bearer secret-token".to_string()),
            ("x-update-version", version.clone()),
            ("x-update-sha256", "0".repeat(64)),
        ],
        bytes_b.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(std::fs::read(&target).expect("read target"), bytes_a);

    // 4) Happy path: swap lands bytes_b and backs up bytes_a.
    let (st, body) = call(
        app.clone(),
        "POST",
        "/internal/cluster/update-binary",
        vec![
            ("authorization", "Bearer secret-token".to_string()),
            ("x-update-version", version.clone()),
            ("x-update-sha256", sha256_hex(&bytes_b)),
        ],
        bytes_b.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(v["status"], "replaced");
    assert_eq!(v["restart_scheduled"], false, "test mode must not schedule exit");
    assert_eq!(std::fs::read(&target).expect("read target"), bytes_b);
    let backup = std::fs::read_dir(target.parent().expect("parent"))
        .expect("read dir")
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().contains(".bak-"))
        .expect("backup file exists");
    assert_eq!(std::fs::read(backup.path()).expect("read backup"), bytes_a);

    // 5) Rollback swaps the backup (bytes_a) back in.
    let (st, body) = call(
        app,
        "POST",
        "/internal/cluster/rollback-binary",
        vec![("authorization", "Bearer secret-token".to_string())],
        vec![],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "body: {body}");
    let v: serde_json::Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(v["version"], version);
    assert_eq!(std::fs::read(&target).expect("read target"), bytes_a);
}

#[tokio::test]
async fn master_update_rejects_self_and_unknown_nodes() {
    let app = app_with(cfg_with("master", Some("secret-token"))).await;
    let hdrs = |ver: &str| -> Vec<(&'static str, String)> {
        vec![
            ("authorization", "Bearer secret-token".to_string()),
            ("x-update-version", ver.to_string()),
        ]
    };

    // Self-update via cluster is rejected before any push attempt.
    let (st, _) = call(
        app.clone(),
        "POST",
        "/internal/cluster/nodes/master1/update-binary",
        hdrs("0.3.46"),
        vec![1, 2, 3],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Unknown node -> 404.
    let (st, _) = call(
        app.clone(),
        "POST",
        "/internal/cluster/nodes/ghost/update-binary",
        hdrs("0.3.46"),
        vec![1, 2, 3],
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Rollback for unknown node -> 404.
    let (st, _) = call(
        app,
        "POST",
        "/internal/cluster/nodes/ghost/rollback-binary",
        vec![("authorization", "Bearer secret-token".to_string())],
        vec![],
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
