use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MessageRole {
    #[serde(rename = "system")]
    System,
    #[default]
    #[serde(rename = "user")]
    User,
    #[serde(rename = "assistant")]
    Assistant,
    #[serde(rename = "tool")]
    Tool,
}

impl MessageRole {
    pub fn from_string(s: &str) -> Self {
        match s {
            "system" => Self::System,
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "tool" => Self::Tool,
            _ => Self::User,
        }
    }
}

impl std::fmt::Display for MessageRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::System => write!(f, "system"),
            Self::User => write!(f, "user"),
            Self::Assistant => write!(f, "assistant"),
            Self::Tool => write!(f, "tool"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ChatMessage {
    pub role: MessageRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ChatMessage {
    pub fn text(role: &str, text: &str) -> Self {
        Self {
            role: MessageRole::from_string(role),
            content: Some(text.to_string()),
            ..Default::default()
        }
    }
}

pub type Message = ChatMessage;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RuntimeContext {
    pub host_os: String,
    pub workspace_root: String,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_workdir: Option<String>,
    pub node_id: String,
    pub mode: String,
    pub log_hint: String,
}

impl Message {
    pub fn tool_result(tool_call_id: String, name: String, content: String) -> Self {
        Self {
            role: MessageRole::Tool,
            content: Some(content),
            tool_call_id: Some(tool_call_id),
            name: Some(name),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    /// Internal: Agentgate run_id for continuation/park correlation (PR-S4). Not part of OpenAI API.
    #[serde(skip)]
    pub agentgate_run_id: Option<String>,
    /// Internal: Whether the client deliberately asked for multi-turn context via
    /// explicit tool results in the history (`Resume`/`Replay`/`NewChatOnly`).
    #[serde(skip)]
    pub agentgate_multi_turn: bool,
    /// Internal: force a fresh CLI session (do not resume stored --session). Used on model reroute/quota failover.
    #[serde(skip)]
    pub agentgate_force_fresh_cli_session: bool,
    /// Internal: this request arrived via the cluster master proxy
    /// (`x-agentgate-forwarded` header). Quota/unavailable errors surface to
    /// the master for cross-node retry instead of degrading locally.
    #[serde(skip)]
    pub agentgate_from_cluster: bool,
    /// Internal: master final attempt (`x-agentgate-allow-failover` header):
    /// local free-forever failover is allowed again.
    #[serde(skip)]
    pub agentgate_allow_local_failover: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
    /// `reasoning_effort: "low" | "medium" | "high"` (OpenAI style).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// `reasoning: { "exclude": true, "effort": ..., "max_tokens": ... }` (OpenRouter style).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<serde_json::Value>,
    /// `thinking: { "type": "enabled", "budget_tokens": N }` (Anthropic style).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<serde_json::Value>,
    /// `think: true | false | "low" | "medium" | "high"` (Ollama style).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub think: Option<serde_json::Value>,
    /// `parallel_tool_calls: true | false` (OpenAI style). When `false`, the
    /// bridge only issues one tool call per batch (spec §10.3 serial mode).
    /// `None` = default (true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// Optional session ID for persistent CLI sessions (keep_alive mode).
    /// When provided with a provider that has keep_alive enabled, the same CLI process
    /// is reused across requests with the same session_id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// OpenAI-compatible user field; used as session fallback when session_id is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Client-advertised MCP servers (AionUI/client-side). Merged into bridge-injected
    /// opencode config only when bridge.allow_client_mcp is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "mcpServers")]
    pub mcp_servers: Option<HashMap<String, serde_json::Value>>,
    /// Optional workspace/cwd hint from client (AionUI). Used for runtime_context injection.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "workspace", alias = "workspaceRoot", alias = "workspace_root")]
    pub workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "cwd", alias = "working_directory", alias = "workingDirectory")]
    pub cwd: Option<String>,
    /// Internal: Set by `call_provider_native_with` when a native provider call
    /// (e.g. Ollama HTTP proxy) already returned output that may represent a
    /// multi-turn chain with tool results. Reprocesses this turn and re-issues
    /// an additional request carrying the updated history before returning to
    /// the caller (added to satisfy "the agent may not skip logical turns").
    #[serde(skip)]
    pub agentgate_native_tail_reprocess: bool,
    /// Internal: CLI-specific conversation session id captured from tool-call
    /// responses, used to resume the same CLI conversation on subsequent turns.
    #[serde(skip)]
    pub cli_session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub r#type: String,
    pub function: FunctionDefinition,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Session ID for persistent CLI sessions (keep_alive mode).
    /// Returned when a new session is created or when reusing an existing session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    pub index: u32,
    pub message: ChatMessage,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionChunk {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub choices: Vec<ChatCompletionChunkChoice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionChunkChoice {
    pub index: u32,
    pub delta: ChatCompletionChunkDelta,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChatCompletionChunkDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallChunk>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallChunk {
    pub index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<FunctionCallChunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCallChunk {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

// Re-export ToolCall/FunctionCall from reasoning for backward compatibility
pub use crate::reasoning::event::{ToolCall, FunctionCall};

// Management API
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddProviderRequest {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub provider_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddKeyRequest {
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddMcpRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    /// OpenAI-compatible field (always `"model"`).
    #[serde(default = "default_model_object")]
    pub object: String,
    /// OpenAI-compatible field (unix timestamp; 0 when unknown).
    #[serde(default)]
    pub created: u64,
    /// OpenAI-compatible field (provider/owner identifier).
    #[serde(default)]
    pub owned_by: String,
    /// AgentGate display name (kept for compatibility).
    #[serde(default)]
    pub name: String,
    /// AgentGate provider id (kept for compatibility).
    #[serde(default)]
    pub provider: String,
}

fn default_model_object() -> String {
    "model".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsResponse {
    pub object: String,
    pub data: Vec<Model>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub provider_kind: String,
    pub base_url: Option<String>,
    pub enabled: bool,
    pub bin: String,
    pub models: Vec<String>,
    pub is_available: bool,
    pub last_checked: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyRequest {
    pub path: String,
    pub method: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddSkillRequest {
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateAllRequest {
    pub version: String,
    pub artifacts: Option<std::collections::HashMap<String, String>>,
}





