//! P0-1: prove that `BridgeCliProvider` registers its MCP session with the
//! shared `BridgeServer` so `/_bridge/mcp/{session_id}` is reachable with the
//! session token (previously the endpoint always returned 404).

use agentgate::api::api;
use agentgate::bridge::ToolSchema;
use agentgate::config::ProviderConfig;
use agentgate::provider::BridgeCliProvider;
use agentgate::service::ServiceRegistry;
use agentgate::types::{ChatMessage, FunctionCall, MessageRole, ToolCall};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use std::sync::Arc;
use tower::util::ServiceExt;

fn provider_config() -> ProviderConfig {
    ProviderConfig {
        id: "gemini".to_string(),
        bin: Some("gemini".to_string()),
        ..Default::default()
    }
}

fn demo_tools() -> Vec<ToolSchema> {
    vec![ToolSchema {
        name: "demo".to_string(),
        description: "demo tool".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        provider: "gemini".to_string(),
        workspace: "default".to_string(),
    }]
}

async fn rpc(
    app: axum::Router,
    session_id: &str,
    token: &str,
    method: &str,
) -> (StatusCode, String) {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": {}
    });
    let req = Request::builder()
        .uri(format!("/_bridge/mcp/{}", session_id))
        .method("POST")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", token))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn bridge_cli_provider_registers_reachable_session() {
    let registry = Arc::new(ServiceRegistry::new());
    let provider = BridgeCliProvider::with_bridge(provider_config(), Some(registry.bridge.clone()), None, None, None)
        .expect("gemini bridge provider");

    let (session_id, token) = provider
        .register_session(demo_tools())
        .await
        .expect("session registered");

    // The server must know the exact id/token handed to the adapter.
    let stored = registry
        .bridge
        .get_session(&session_id)
        .await
        .expect("session exists in BridgeServer");
    assert_eq!(stored.token, token);

    let app = api().with_state(registry.clone());

    let (status, body) = rpc(app.clone(), &session_id, &token, "initialize").await;
    assert_eq!(status, StatusCode::OK, "initialize body: {}", body);
    assert!(body.contains("protocolVersion"), "body: {}", body);

    let (status, body) = rpc(app.clone(), &session_id, &token, "tools/list").await;
    assert_eq!(status, StatusCode::OK, "tools/list body: {}", body);
    assert!(body.contains("demo"), "body: {}", body);

    // Wrong token must still be rejected.
    let (status, _) = rpc(app, &session_id, "wrong-token", "tools/list").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Teardown removes the session (subsequent requests 404).
    assert!(registry.bridge.remove_session(&session_id).await);
    let app = api().with_state(registry.clone());
    let (status, _) = rpc(app, &session_id, &token, "tools/list").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bridge_cli_provider_without_bridge_returns_none() {
    let provider = BridgeCliProvider::with_bridge(provider_config(), None, None, None, None).expect("factory");
    assert!(provider.register_session(demo_tools()).await.is_none());
}

#[test]
fn build_cli_provider_selects_bridge_for_opencode() {
    let cfg = ProviderConfig {
        id: "opencode".to_string(),
        bin: Some("opencode".to_string()),
        bridge: true,
        ..Default::default()
    };
    let provider = agentgate::provider::build_cli_provider(&cfg, None, None, None, None);
    assert_eq!(provider.id(), "opencode");
    assert!(provider.is_bridge());
}

#[test]
fn build_cli_provider_honours_bridge_false() {
    let cfg = ProviderConfig {
        id: "opencode".to_string(),
        bin: Some("opencode".to_string()),
        bridge: false,
        ..Default::default()
    };
    let provider = agentgate::provider::build_cli_provider(&cfg, None, None, None, None);
    assert_eq!(provider.id(), "opencode");
    assert!(!provider.is_bridge());
}

#[test]
fn build_cli_provider_falls_back_for_unknown_agent() {
    let cfg = ProviderConfig {
        id: "custom".to_string(),
        bin: Some("custom".to_string()),
        bridge: true,
        ..Default::default()
    };
    let provider = agentgate::provider::build_cli_provider(&cfg, None, None, None, None);
    assert!(!provider.is_bridge());
}

#[test]
fn render_conversation_keeps_roles_tool_calls_and_results() {
    use agentgate::types::{ChatMessage, FunctionCall, MessageRole, ToolCall};

    let messages = vec![
        ChatMessage::text("system", "kamu asisten"),
        ChatMessage::text("user", "buat file hello.txt"),
        ChatMessage {
            role: MessageRole::Assistant,
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                r#type: "function".to_string(),
                function: FunctionCall {
                    name: "write_file".to_string(),
                    arguments: r#"{"path":"hello.txt"}"#.to_string(),
                },
            }]),
            ..Default::default()
        },
        ChatMessage::tool_result(
            "call_1".to_string(),
            "write_file".to_string(),
            "OK: 4 bytes".to_string(),
        ),
    ];

    let rendered = agentgate::provider::render_conversation(&messages, None, None, None);
    // FIX-SYSTEM-FORWARD: system messages are forwarded clipped and pinned
    // at the top of the rendered prompt (previously stripped entirely).
    assert!(rendered.contains("[system]\nkamu asisten"));
    assert!(rendered.contains("[user]"));
    assert!(rendered.contains("name=write_file"));
    assert!(rendered.contains(r#"{"path":"hello.txt"}"#));
    assert!(rendered.contains("[tool result id=call_1"));
    assert!(rendered.contains("OK: 4 bytes"));
}

fn render_tu(id: &str, name: &str, args: &str) -> ChatMessage {
    ChatMessage {
        role: MessageRole::Assistant,
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: id.to_string(),
            r#type: "function".to_string(),
            function: FunctionCall {
                name: name.to_string(),
                arguments: args.to_string(),
            },
        }]),
        ..Default::default()
    }
}

fn render_tr(id: &str, name: &str, out: &str) -> ChatMessage {
    ChatMessage::tool_result(id.to_string(), name.to_string(), out.to_string())
}

#[test]
fn render_window_snaps_to_latest_user_without_stale_pin() {
    let mut messages = vec![
        ChatMessage::text("user", "[Conversation compacted] summary lama yang panjang sekali"),
        ChatMessage::text("user", "TASK-ALPHA lakukan instalasi awal"),
        render_tu("call_a1", "ExecCommand", r#"{"cmd":"step-a1"}"#),
        render_tr("call_a1", "ExecCommand", "A1-DONE"),
        ChatMessage::text("user", "TASK-BETA lanjutkan verifikasi docker"),
    ];
    for i in 0..14 {
        messages.push(render_tu(
            &format!("call_b{i}"),
            "run_command",
            &format!(r#"{{"command":"step-b{i}"}}"#),
        ));
        messages.push(render_tr(&format!("call_b{i}"), "run_command", &format!("B{i}-DONE")));
    }

    let rendered = agentgate::provider::render_conversation(&messages, Some(24000), None, Some(12));

    // Latest instruction is extended into the window as a normal user block.
    assert!(rendered.contains("[user]\nTASK-BETA"), "latest user instruction must be in-window:\n{rendered}");
    // No stale pin: the latest instruction is protected inside the window,
    // so no [user task] pin of an older instruction is emitted, and the
    // compaction blob is skipped entirely.
    assert!(!rendered.contains("[user task]"), "stale pin must be suppressed when protected in-window:\n{rendered}");
    assert!(!rendered.contains("[Conversation compacted]"));
    // Step continuity for the dropped prefix.
    assert!(rendered.contains("[recent actions before window]"), "recent actions block missing:\n{rendered}");
    assert!(rendered.contains("step-a1"));
    assert!(rendered.contains("A1-DONE"));
    // No orphan tool result: call_b8's call precedes its result.
    let call_pos = rendered.find("step-b8").expect("call_b8 in window");
    let res_pos = rendered.find("B8-DONE").expect("result b8 in window");
    assert!(call_pos < res_pos);
    assert!(rendered.contains("4 earlier messages omitted"), "dropped marker:\n{rendered}");
}

#[test]
fn render_window_never_starts_on_orphan_tool_result() {
    let messages = vec![
        ChatMessage::text("user", "TASK-GAMMA kerjakan urutan"),
        render_tu("call_1", "write_file", r#"{"path":"a.txt"}"#),
        render_tr("call_1", "write_file", "OK1-DONE"),
        render_tu("call_2", "run_command", r#"{"command":"step-c2"}"#),
        render_tr("call_2", "run_command", "OK2-DONE"),
        ChatMessage::text("assistant", "lanjutkan"),
        ChatMessage::text("assistant", "hampir selesai"),
    ];

    // window=3: raw cut would start on call_2's tool result (orphan).
    let rendered = agentgate::provider::render_conversation(&messages, Some(24000), None, Some(3));
    let call_pos = rendered.find("step-c2").expect("call_2 must be included after snap");
    let res_pos = rendered.find("OK2-DONE").expect("result call_2 present");
    assert!(call_pos < res_pos, "tool result must not be orphaned:\n{rendered}");
    assert!(rendered.contains("OK1-DONE"), "extension to latest user keeps earlier exchange:\n{rendered}");
}

#[test]
fn render_respects_budget_with_huge_tool_results() {
    let mut messages = vec![ChatMessage::text("user", "TASK-DELTA proses semua")];
    for i in 0..16 {
        messages.push(render_tu(
            &format!("call_h{i}"),
            "run_command",
            &format!(r#"{{"command":"h{i}"}}"#),
        ));
        let body = format!("H{i}-START {}", "y".repeat(20000));
        messages.push(render_tr(&format!("call_h{i}"), "run_command", &body));
    }

    let rendered = agentgate::provider::render_conversation(&messages, Some(24000), None, Some(12));
    assert!(rendered.len() <= 24000 + 512, "rendered {} exceeds budget", rendered.len());
    assert!(rendered.contains("H15-START"), "newest result must survive");
    assert!(!rendered.contains("H0-START"), "oldest huge result must be dropped");
}

#[test]
fn render_truncates_tool_results_head_tail_with_marker() {
    let body = format!("HEADMARK {} MIDMARK {}", "a".repeat(4000), "b".repeat(20000));
    let body = format!("{body} TAILMARK }}");
    let write_args = format!(r#"{{"path":"big.go","content":"{}"}}"#, "z".repeat(20000));
    let messages = vec![
        ChatMessage::text("user", "perbaiki file big.go"),
        render_tu("call_t1", "Read", r#"{"path":"big.go"}"#),
        render_tr("call_t1", "Read", &body),
        render_tu("call_t2", "Write", &write_args),
    ];

    let rendered = agentgate::provider::render_conversation(&messages, Some(60000), None, None);

    // Tool result: head + tail survive with an explicit middle-truncation
    // marker, so the model can tell the view was cut (not that the file is
    // syntactically broken / missing closing braces).
    assert!(rendered.contains("HEADMARK"), "head preserved");
    assert!(rendered.contains("MIDMARK"), "head region preserved");
    assert!(rendered.contains("TAILMARK"), "tail preserved (closing structure visible)");
    // Tool-call arguments get the same head+tail marker treatment.
    assert!(
        rendered.matches("[truncated").count() >= 2,
        "expected truncation markers on result and arguments:\n{}",
        &rendered[rendered.len().saturating_sub(600)..]
    );
    assert!(rendered.contains("big.go"), "argument head preserved");
}

#[test]
fn render_protects_latest_user_from_budget_eviction() {
    let mut messages = vec![ChatMessage::text("user", "TASK-EPSILON kerjakan langkah ini")];
    for i in 0..10 {
        messages.push(render_tu(
            &format!("call_p{i}"),
            "run_command",
            &format!(r#"{{"command":"p{i}"}}"#),
        ));
        messages.push(render_tr(
            &format!("call_p{i}"),
            "run_command",
            &format!("P{i} {}", "q".repeat(20000)),
        ));
    }
    messages.push(ChatMessage::text("assistant", "lanjut"));

    let rendered = agentgate::provider::render_conversation(&messages, Some(24000), None, Some(12));
    assert!(
        rendered.contains("[user]\nTASK-EPSILON"),
        "latest instruction must survive budget packing:\n{}",
        &rendered[..600.min(rendered.len())]
    );
    assert!(rendered.contains("P9 "), "newest result survives");
    assert!(rendered.len() <= 24000 + 1024, "len {}", rendered.len());
}

#[test]
fn render_annotates_client_cleared_tool_results() {
    let messages = vec![
        ChatMessage::text("user", "baca file data.csv"),
        render_tu("call_c1", "Read", r#"{"path":"data.csv"}"#),
        render_tr("call_c1", "Read", "[Tool result cleared]"),
        ChatMessage::text("assistant", "oke"),
    ];

    let rendered = agentgate::provider::render_conversation(&messages, None, None, None);
    assert!(rendered.contains("[cleared by the client"), "cleared annotation:\n{rendered}");
    assert!(rendered.contains("re-run the tool with a narrower scope"), "recovery guidance:\n{rendered}");
}

#[test]
fn build_cli_provider_selects_bridge_for_ollama_cli_mode() {
    let cfg = ProviderConfig {
        id: "ollama".to_string(),
        bin: None,
        ollama_mode: Some("cli".to_string()),
        ..Default::default()
    };
    let provider = agentgate::provider::build_cli_provider(&cfg, None, None, None, None);
    assert_eq!(provider.id(), "ollama");
    assert!(provider.is_bridge());
}

#[test]
fn build_cli_provider_keeps_ollama_native_by_default() {
    let cfg = ProviderConfig {
        id: "ollama".to_string(),
        bin: None,
        ollama_mode: None,
        ..Default::default()
    };
    let provider = agentgate::provider::build_cli_provider(&cfg, None, None, None, None);
    assert_eq!(provider.id(), "ollama");
    assert!(!provider.is_bridge());
}
