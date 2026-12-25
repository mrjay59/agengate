use crate::bridge::ToolSchema;
use crate::permission::ClientToolsPolicy;
use crate::provider::ProviderResponse;
use crate::types::{ChatCompletionRequest, Message, MessageRole, ToolCall, FunctionCall};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;

/// Tool choice handling per OpenAI spec
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolChoice {
    None,
    Auto,
    Required,
    Function { name: String },
}

impl Default for ToolChoice {
    fn default() -> Self {
        ToolChoice::Auto
    }
}

impl ToolChoice {
    /// Parse from request tool_choice field
    pub fn from_value(value: Option<serde_json::Value>) -> Result<Self> {
        match value {
            None => Ok(ToolChoice::Auto),
            Some(v) => {
                if v.is_string() {
                    match v.as_str() {
                        Some("none") => Ok(ToolChoice::None),
                        Some("auto") => Ok(ToolChoice::Auto),
                        Some("required") => Ok(ToolChoice::Required),
                        Some(s) => Ok(ToolChoice::Function { name: s.to_string() }),
                        None => Ok(ToolChoice::Auto),
                    }
                } else if v.is_object() {
                    // {"type": "function", "function": {"name": "..."}}
                    if let Some(t) = v.get("type").and_then(|x| x.as_str()) {
                        if t == "function" {
                            if let Some(name) = v.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()) {
                                return Ok(ToolChoice::Function { name: name.to_string() });
                            }
                        }
                    }
                    Ok(ToolChoice::Auto)
                } else {
                    Ok(ToolChoice::Auto)
                }
            }
        }
    }

    /// Check if tool calling is allowed
    pub fn allows_tools(&self) -> bool {
        !matches!(self, ToolChoice::None)
    }

    /// Check if a specific function is required
    pub fn requires_function(&self, name: &str) -> bool {
        matches!(self, ToolChoice::Function { name: n } if n == name)
    }
}

/// Validate tool schema against OpenAI function calling format
pub fn validate_tool_schema(schema: &ToolSchema) -> Result<()> {
    // Check name
    if schema.name.is_empty() {
        return Err(anyhow!("Tool name cannot be empty"));
    }
    if schema.name.len() > 64 {
        return Err(anyhow!("Tool name exceeds 64 characters"));
    }
    if !schema.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(anyhow!("Tool name contains invalid characters"));
    }

    // Check parameters is valid JSON schema
    if !schema.parameters.is_object() {
        return Err(anyhow!("Tool parameters must be an object"));
    }

    // Check required fields
    if let Some(props) = schema.parameters.get("properties") {
        if !props.is_object() {
            return Err(anyhow!("Tool parameters.properties must be an object"));
        }
    }

    Ok(())
}

/// Convert agentgate ToolSchema to OpenAI function format (for tools array)
pub fn tool_schema_to_openai(schema: &ToolSchema) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": schema.name,
            "description": schema.description,
            "parameters": schema.parameters
        }
    })
}

/// Convert ToolSchema to ToolDefinition for OpenAI API
pub fn tool_schema_to_tool_definition(schema: &ToolSchema) -> crate::types::ToolDefinition {
    crate::types::ToolDefinition {
        r#type: "function".to_string(),
        function: crate::types::FunctionDefinition {
            name: schema.name.clone(),
            description: Some(schema.description.clone()),
            parameters: Some(schema.parameters.clone()),
        },
    }
}

/// Convert Vec<ToolSchema> to Vec<ToolDefinition>
pub fn tool_schemas_to_tool_definitions(schemas: &[ToolSchema]) -> Vec<crate::types::ToolDefinition> {
    schemas.iter().map(tool_schema_to_tool_definition).collect()
}

/// Process request tools based on client tools policy
pub fn process_request_tools(
    request: &mut ChatCompletionRequest,
    agentgate_tools: Vec<ToolSchema>,
    policy: ClientToolsPolicy,
) {
    match policy {
        ClientToolsPolicy::Bridge => {
            // Replace with agentgate tools
            request.tools = Some(tool_schemas_to_tool_definitions(&agentgate_tools));
        }
        ClientToolsPolicy::Passthrough => {
            // Keep client tools if provided, otherwise use agentgate
            if request.tools.is_none() {
                request.tools = Some(tool_schemas_to_tool_definitions(&agentgate_tools));
            }
        }
        ClientToolsPolicy::Ignore => {
            // Always use agentgate tools
            request.tools = Some(tool_schemas_to_tool_definitions(&agentgate_tools));
        }
        ClientToolsPolicy::Reject => {
            // Fail-closed: client tool escalation is not allowed; use agentgate tools.
            request.tools = Some(tool_schemas_to_tool_definitions(&agentgate_tools));
        }
    }

    // Validate tool_choice if tools are present
    if let Some(ref tools) = request.tools {
        if !tools.is_empty() {
            request.tool_choice = Some(serde_json::json!({ "type": "function", "function": { "name": "auto" }}));
        }
    }
}

/// Extract tool calls from assistant message content
/// Supports both native tool_calls and text-based formats
pub fn extract_tool_calls(message: &Message) -> Vec<ToolCall> {
    if let Some(ref tool_calls) = message.tool_calls {
        return tool_calls.clone();
    }

    // Try to parse from content (for models that output JSON in text)
    if let Some(content) = message.content.as_deref().filter(|c| !c.is_empty()) {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(content) {
            if let Some(arr) = parsed.as_array() {
                return arr.iter().filter_map(|v| {
                    if let (Some(name), Some(args)) = (
                        v.get("name").and_then(|n| n.as_str()),
                        v.get("arguments"),
                    ) {
                        Some(ToolCall {
                            id: TOOL_CALL_ID_GENERATOR.lock().unwrap_or_else(|e| e.into_inner()).generate(),
                            r#type: "function".to_string(),
                            function: FunctionCall {
                                name: name.to_string(),
                                arguments: args.to_string(),
                            },
                        })
                    } else {
                        None
                    }
                }).collect();
            }
        }
    }

    vec![]
}

/// Build tool result message for OpenAI format
pub fn build_tool_result_message(
    tool_call_id: String,
    name: String,
    content: String,
) -> Message {
    Message {
        role: MessageRole::Tool,
        content: Some(content),
        tool_call_id: Some(tool_call_id),
        name: Some(name),
        tool_calls: None,
        reasoning_content: None,
    }
}

/// Apply tool_choice constraint to available tools
pub fn filter_tools_by_choice(
    tools: Vec<ToolSchema>,
    choice: &ToolChoice,
) -> Vec<ToolSchema> {
    match choice {
        ToolChoice::None => vec![],
        ToolChoice::Function { name } => {
            tools.into_iter().filter(|t| t.name == *name).collect()
        }
        ToolChoice::Auto | ToolChoice::Required => tools,
    }
}

/// Extract tool calls from ProviderResponse (stub)
pub fn extract_tool_calls_from_provider_response(_resp: &ProviderResponse) -> Vec<ToolCall> {
    vec![]
}

/// Generator for unique tool_call_id
/// Format: call_ + 16 hex (8 hex run_id + 2 batch + 2 index + 4 random)
pub struct ToolCallIdGenerator {
    run_id: u64,
    batch: u8,
    index: u8,
    #[allow(dead_code)]
    counter: AtomicU64,
    prefix: String,
}

impl ToolCallIdGenerator {
    pub fn new(run_id: u64, prefix: impl Into<String>) -> Self {
        Self {
            run_id,
            batch: 0,
            index: 0,
            counter: AtomicU64::new(0),
            prefix: prefix.into(),
        }
    }

    pub fn new_batch(run_id: u64, batch: u8, prefix: impl Into<String>) -> Self {
        Self {
            run_id,
            batch,
            index: 0,
            counter: AtomicU64::new(0),
            prefix: prefix.into(),
        }
    }

    pub fn generate(&mut self) -> String {
        let index = self.index;
        self.index = self.index.wrapping_add(1);

        // 8 hex run_id + 2 hex batch + 2 hex index + 4 hex random
        let random_suffix: u16 = (self.counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) as u16;
        format!("{}_{:08x}{:02x}{:02x}{:04x}", self.prefix, self.run_id & 0xFFFFFFFF, self.batch, index, random_suffix)
    }

    /// Generate batch of IDs
    pub fn generate_batch(&mut self, n: usize) -> Vec<String> {
        (0..n).map(|_| self.generate()).collect()
    }
}

impl Default for ToolCallIdGenerator {
    fn default() -> Self {
        Self::new(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0),
            "call",
        )
    }
}

/// Thread-safe global generator (wrapped in Mutex for mutable generate)
use std::sync::Mutex;
pub static TOOL_CALL_ID_GENERATOR: std::sync::LazyLock<Mutex<ToolCallIdGenerator>> =
    std::sync::LazyLock::new(|| Mutex::new(ToolCallIdGenerator::default()));

/// NameMap for tool name aliasing per spec
/// budget = max_len - prefix_len, alias format: t{NN}_{sanitized}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NameMap {
    /// Mapping from original tool name to alias
    pub aliases: HashMap<String, String>,
    /// Reverse mapping from alias to original name
    pub reverse: HashMap<String, String>,
    /// Next available index for t{NN} format
    next_index: usize,
    /// Maximum length for OpenAI (64 chars)
    max_len: usize,
    /// Prefix for alias (e.g., "t")
    prefix: String,
}

impl NameMap {
    pub fn new(max_len: usize, prefix: impl Into<String>) -> Self {
        let prefix = prefix.into();
        let _budget = max_len.saturating_sub(prefix.len() + 3); // "tNN_" prefix
        Self {
            aliases: HashMap::new(),
            reverse: HashMap::new(),
            next_index: 0,
            max_len,
            prefix,
        }
    }

    /// Get or create alias for a tool name
    pub fn get_or_create(&mut self, name: &str) -> String {
        if let Some(alias) = self.aliases.get(name) {
            return alias.clone();
        }

        let sanitized = crate::bridge::sanitize_tool_name(name);
        let alias = format!("{}{:02}_{}", self.prefix, self.next_index, sanitized);

        // Ensure within max_len budget
        let alias = if alias.len() > self.max_len {
            let budget = self.max_len.saturating_sub(self.prefix.len() + 3);
            format!("{}{:02}_{}", self.prefix, self.next_index, &sanitized[..budget.min(sanitized.len())])
        } else {
            alias
        };

        self.aliases.insert(name.to_string(), alias.clone());
        self.reverse.insert(alias.clone(), name.to_string());
        self.next_index += 1;
        alias
    }

    /// Get original name from alias
    pub fn resolve(&self, alias: &str) -> Option<&str> {
        self.reverse.get(alias).map(|s| s.as_str())
    }

    /// Get all aliases
    pub fn aliases(&self) -> &HashMap<String, String> {
        &self.aliases
    }

    /// Build tool definitions with aliases applied
    pub fn apply_to_tools(&self, tools: &[ToolSchema]) -> Vec<serde_json::Value> {
        tools.iter().map(|s| {
            let alias = self.aliases.get(&s.name).cloned().unwrap_or_else(|| s.name.clone());
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": alias,
                    "description": s.description,
                    "parameters": s.parameters
                }
            })
        }).collect()
    }

    /// Build reverse map for tool call resolution
    pub fn build_reverse_map(&self) -> HashMap<String, String> {
        self.reverse.clone()
    }
}

/// Schema normalization profile
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchemaProfile {
    /// Permissive: allow additionalProperties, no strict validation
    Permissive,
    /// Strict Gemini: additionalProperties: false, strict required fields
    StrictGemini,
    /// Default OpenAI: additionalProperties: false
    OpenAI,
}

impl Default for SchemaProfile {
    fn default() -> Self {
        SchemaProfile::OpenAI
    }
}

/// Normalize tool schema according to profile
pub fn normalize_schema(schema: &ToolSchema, profile: SchemaProfile) -> ToolSchema {
    let mut normalized = schema.clone();
    // Spec §8.2: root inputSchema must be {"type":"object"}
    if !normalized.parameters.is_object() {
        normalized.parameters = serde_json::json!({"type":"object","properties":{}});
    } else {
        if normalized.parameters.get("type").and_then(|v| v.as_str()) != Some("object") {
            normalized.parameters["type"] = serde_json::json!("object");
        }
        if normalized.parameters.get("properties").is_none() {
            normalized.parameters["properties"] = serde_json::json!({});
        }
        // remove $schema
        if let Some(obj) = normalized.parameters.as_object_mut() {
            obj.remove("$schema");
        }
    }

    match profile {
        SchemaProfile::Permissive => {
            // Keep as-is, add additionalProperties: true if object
            if let Some(props) = normalized.parameters.get_mut("properties") {
                if let Some(obj) = props.as_object_mut() {
                    for (_, prop) in obj.iter_mut() {
                        if let Some(prop_obj) = prop.as_object_mut() {
                            prop_obj.remove("additionalProperties");
                            // Add permissive additionalProperties
                            prop_obj.insert("additionalProperties".to_string(), serde_json::json!(true));
                        }
                    }
                }
            }
        }
        SchemaProfile::StrictGemini => {
            // Enforce additionalProperties: false and required fields
            if let Some(props) = normalized.parameters.get_mut("properties") {
                if let Some(obj) = props.as_object_mut() {
                    for (_, prop) in obj.iter_mut() {
                        if let Some(prop_obj) = prop.as_object_mut() {
                            prop_obj.insert("additionalProperties".to_string(), serde_json::json!(false));
                        }
                    }
                }
            }
            // Ensure required array exists
            if normalized.parameters.get("required").is_none() {
                if let Some(props) = normalized.parameters.get("properties") {
                    if let Some(obj) = props.as_object() {
                        let required: Vec<String> = obj.keys().cloned().collect();
                        normalized.parameters["required"] = serde_json::json!(required);
                    }
                }
            }
        }
        SchemaProfile::OpenAI => {
            // Standard OpenAI: additionalProperties: false
            if let Some(props) = normalized.parameters.get_mut("properties") {
                if let Some(obj) = props.as_object_mut() {
                    for (_, prop) in obj.iter_mut() {
                        if let Some(prop_obj) = prop.as_object_mut() {
                            prop_obj.insert("additionalProperties".to_string(), serde_json::json!(false));
                        }
                    }
                }
            }
        }
    }

    normalized
}
// ===========================================================================
// OpenAI-safe tool name aliasing (spec §8)
// ===========================================================================

/// Whether `name` matches the OpenAI tool function name constraints
/// (^[A-Za-z0-9_-]{1,64}$).
pub fn is_openai_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Deterministic alias for a tool name. Valid OpenAI names pass through
/// unchanged; invalid ones become `t{index:02}_<sanitized>` (<= 64 chars).
/// The same input sequence always produces the same mapping, so the alias can
/// be recomputed on both sides (bridge registration and response emission).
pub fn openai_name_alias(name: &str, index: usize) -> String {
    if is_openai_tool_name(name) {
        return name.to_string();
    }
    let sanitized = crate::bridge::sanitize_tool_name(name);
    let prefix = format!("t{:02}_", index);
    let budget = 64usize.saturating_sub(prefix.len());
    let trimmed: String = sanitized.chars().take(budget).collect();
    format!("{}{}", prefix, trimmed)
}

/// Unquote a JS string literal (single or double quoted). Unquoted tokens
/// (e.g. shorthand object keys like `path`) are returned as-is.
fn unquote_js_string_literal(s: &str) -> Option<String> {
    let s = s.trim();
    if s.len() < 2 { return None; }
    let first = s.as_bytes()[0] as char;
    if first != '"' && first != '\'' { return Some(s.to_string()); }
    if !s.ends_with(first) { return None; }
    let inner = &s[1..s.len() - 1];
    if first == '\'' { return Some(inner.to_string()); }
    // double-quoted: process escapes
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' { out.push(c); continue; }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some(other) => { out.push('\\'); out.push(other); }
            None => { out.push('\\'); }
        }
    }
    Some(out)
}

/// Coerce a JS value token (JSON, JS literal, or unquoted shorthand) to serde_json::Value.
fn coerce_js_value_token(v: &str) -> Option<serde_json::Value> {
    let v = v.trim();
    if let Ok(x) = serde_json::from_str::<serde_json::Value>(v) { return Some(x); }
    match unquote_js_string_literal(v)? {
        s if s == "true" => return Some(serde_json::Value::Bool(true)),
        s if s == "false" => return Some(serde_json::Value::Bool(false)),
        s if s == "null" => return Some(serde_json::Value::Null),
        s => return Some(serde_json::Value::String(s)),
    }
}

/// Coerce a JS object literal `{ key: value, ... }` (unquoted keys, JS
/// literals, single-quoted strings) into a serde_json::Value.
/// Best-effort: parts without a `key: value` shape are skipped.
fn coerce_js_arg_object(raw: &str) -> Option<serde_json::Value> {
    let s = raw.trim();
    if s.len() < 2 || !s.starts_with('{') || !s.ends_with('}') { return None; }
    let inner = &s[1..s.len() - 1];
    let mut obj = serde_json::Map::new();
    // split top-level commas (respecting strings and nesting)
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut depth: i32 = 0;
    let mut in_str: Option<char> = None;
    let mut esc = false;
    for ch in inner.chars() {
        match in_str {
            Some(q) => {
                cur.push(ch);
                if esc { esc = false; }
                else if ch == '\\' { esc = true; }
                else if ch == q { in_str = None; }
            }
            None => {
                match ch {
                    '"' | '\'' => { in_str = Some(ch); cur.push(ch); }
                    '{' | '[' => { depth += 1; cur.push(ch); }
                    '}' | ']' => { depth -= 1; cur.push(ch); }
                    ',' if depth == 0 => { parts.push(cur.trim().to_string()); cur.clear(); }
                    _ => cur.push(ch),
                }
            }
        }
    }
    if !cur.trim().is_empty() { parts.push(cur.trim().to_string()); }
    for part in parts {
        let part = part.trim();
        if part.is_empty() { continue; }
        let colon = match part.find(':') { Some(c) => c, None => continue };
        let key = unquote_js_string_literal(part[..colon].trim())?.to_string();
        let val = coerce_js_value_token(&part[colon + 1..])?;
        obj.insert(key, val);
    }
    Some(serde_json::Value::Object(obj))
}

/// Try to salvage a single MCP/tool call from JS CodeMode text.
/// Returns (tool_name, arguments_json) when a simple single call is detected.
pub fn salvage_js_tool_call(s: &str) -> Option<(String, String)> {
    let t = s.trim();
    // Reject obvious multi-call / complex scripts
    let lower = t.to_lowercase();
    if lower.contains("promise.all(") || lower.contains("await Promise.all") { return None; }
    let tool_calls_count = lower.matches("tools.").count() + lower.matches("tools[").count();
    if tool_calls_count != 1 { return None; }

    // Find tools.<ns>.<name>(  or tools["ns"]["name"]( or mixed
    // Capture the final tool name and the argument object.
    let re_like = |s: &str| -> Option<(String, String)> {
        // locate "tools"
        let idx = s.find("tools")?;
        let rest = &s[idx + 5..];
        // parse segments like .name or ["name"] or ['name']
        let mut segs: Vec<String> = Vec::new();
        let mut i = 0usize;
        let bytes = rest.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'.' {
                i += 1;
                let start = i;
                while i < bytes.len() && (bytes[i] as char).is_ascii_alphanumeric() || (i < bytes.len() && (bytes[i] == b'_' || bytes[i] == b'-')) {
                    // handle _ -
                    if (bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-' { i += 1; } else { break; }
                }
                if i > start { segs.push(rest[start..i].to_string()); continue; }
                break;
            } else if bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && (bytes[i] as char).is_whitespace() { i += 1; }
                if i >= bytes.len() { break; }
                let q = bytes[i] as char;
                if q == '"' || q == '\'' {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && bytes[i] as char != q { i += 1; }
                    if i > start { segs.push(rest[start..i].to_string()); }
                    if i < bytes.len() { i += 1; } // closing quote
                    while i < bytes.len() && (bytes[i] as char).is_whitespace() { i += 1; }
                    if i < bytes.len() && bytes[i] == b']' { i += 1; continue; }
                }
                break;
            } else if (bytes[i] as char).is_whitespace() {
                i += 1; continue;
            } else {
                break;
            }
        }
        if segs.is_empty() { return None; }
        let tool_name = segs.last()?.clone();
        // find first '(' after segments
        let after = &rest[i..];
        let paren = after.find('(')?;
        let args_start = i + paren + 1;
        let args_rest = &rest[args_start..];
        // extract balanced (...) content
        let mut depth = 1i32;
        let mut in_str: Option<char> = None;
        let mut esc = false;
        let mut end = None;
        for (ci, ch) in args_rest.char_indices() {
            if esc { esc = false; continue; }
            if let Some(q) = in_str {
                if ch == '\\' { esc = true; continue; }
                if ch == q { in_str = None; }
                continue;
            }
            if ch == '"' || ch == '\'' || ch == '`' { in_str = Some(ch); continue; }
            if ch == '(' { depth += 1; }
            if ch == ')' { depth -= 1; if depth == 0 { end = Some(ci); break; } }
        }
        let args_raw = args_rest[..end?].trim();
        if args_raw.is_empty() { return Some((tool_name, "{}".to_string())); }
        // if it looks like JSON object, return as-is
        if args_raw.starts_with('{') {
            // try to parse as JSON; if fails, coerce JS shorthand ({path: "x"})
            if serde_json::from_str::<serde_json::Value>(args_raw).is_ok() {
                return Some((tool_name, args_raw.to_string()));
            }
            // best-effort: coerce JS object literal ({path: "x"}) to JSON
            if let Some(obj) = coerce_js_arg_object(args_raw) {
                if let Ok(json) = serde_json::to_string(&obj) {
                    return Some((tool_name, json));
                }
            }
            return None;
        }
        None
    };

    re_like(t)
}
/// Parse a plain JSON tool-call object emitted as text by some models.
/// Accepts {"name":"Read","arguments":{...}} or {"tool":"Read","args":{...}} etc.
pub fn parse_json_text_tool_call(text: &str) -> Option<(String, String)> {
    let t = text.trim();
    if t.is_empty() { return None; }
    fn normalize_invalid_json_escapes(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 8);
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.peek().copied() {
                    Some('"') | Some('\\') | Some('/') | Some('b') | Some('f') | Some('n') | Some('r') | Some('t') | Some('u') => {
                        out.push('\\');
                    }
                    Some(_) | None => {
                        out.push('\\');
                        out.push('\\');
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }
    let try_parse = |s: &str| -> Option<(String, String)> {
        let v: serde_json::Value = serde_json::from_str(s).ok()
            .or_else(|| serde_json::from_str::<serde_json::Value>(&normalize_invalid_json_escapes(s)).ok())?;
        let obj = v.as_object()?;
        let name = obj.get("name").or_else(|| obj.get("tool")).or_else(|| obj.get("function").and_then(|f| f.get("name")).or_else(|| obj.get("function")))?;
        let name = match name { serde_json::Value::String(s) => s.trim().to_string(), _ => return None };
        if name.is_empty() || name.len() > 200 { return None; }
        // require a tool-call-ish key to avoid parsing arbitrary JSON objects
        let has_args_key = obj.contains_key("arguments") || obj.contains_key("args") || obj.contains_key("parameters") || obj.contains_key("input") || (obj.contains_key("function") && obj.contains_key("name"));
        let has_name_key = obj.contains_key("name") || obj.contains_key("tool") || (obj.contains_key("function") && (obj.contains_key("arguments") || obj.get("function").and_then(|f| f.get("name")).is_some()));
        if !has_name_key || (!has_args_key && !obj.contains_key("tool")) { return None; }
        let args_val = obj.get("arguments").or_else(|| obj.get("args")).or_else(|| obj.get("parameters")).or_else(|| obj.get("input")).or_else(|| obj.get("function").and_then(|f| f.get("arguments")));
        let args = match args_val {
            Some(serde_json::Value::String(s)) => {
                if serde_json::from_str::<serde_json::Value>(s).is_ok() { s.clone() }
                else if let Ok(fixed) = serde_json::from_str::<serde_json::Value>(&normalize_invalid_json_escapes(s)) { serde_json::to_string(&fixed).ok()? }
                else { serde_json::to_string(&serde_json::Value::String(s.clone())).ok()? }
            }
            Some(v @ serde_json::Value::Object(_)) => serde_json::to_string(v).ok()?,
            Some(serde_json::Value::Null) | None => "{}".to_string(),
            Some(other) => serde_json::to_string(other).ok()?,
        };
        Some((name, args))
    };

    if let Some(r) = try_parse(t) { return Some(r); }

    // Fallback: extract the last JSON object that looks like a tool call.
    let mut i = 0usize;
    let mut last: Option<(String, String)> = None;
    while i < t.len() {
        if t.as_bytes()[i] == b'{' {
            let mut depth = 0i32;
            let mut end = None;
            let mut in_str = false;
            let mut esc = false;
            for (j, ch) in t[i..].char_indices() {
                if in_str {
                    if esc { esc = false; continue; }
                    if ch == '\\' { esc = true; continue; }
                    if ch == '"' { in_str = false; }
                    continue;
                }
                match ch {
                    '"' => in_str = true,
                    '{' => depth += 1,
                    '}' => { depth -= 1; if depth == 0 { end = Some(i + j + ch.len_utf8()); break; } }
                    _ => {}
                }
            }
            if let Some(e) = end {
                let cand = &t[i..e];
                if let Some(r) = try_parse(cand) { last = Some(r); }
                i = e;
                continue;
            }
        }
        i += 1;
    }
    // Only accept extracted JSON if the remaining text looks like a tool-call echo (short/marker-y)
    // to avoid hijacking normal responses that happen to contain a JSON example.
    if let Some((ref name, _)) = last {
        let lower = t.to_lowercase();
        let looks_like_echo = lower.contains("[next step]")
            || lower.contains("[check existing")
            || lower.contains(&format!("[{}]", name.to_lowercase()))
            || t.lines().count() <= 4;
        if looks_like_echo { return last; }
    }
    None
}

/// Parse pseudo-XML tool_call text emitted by some models.
/// Supports: <tool_call><function=ExecCommand><parameter=cmd>...</parameter></function></tool_call>
pub fn parse_pseudo_xml_tool_call(text: &str) -> Option<(String, String)> {
    let t = text.trim();
    let low = t.to_lowercase();
    if !low.contains("<tool_call") || !low.contains("<function") { return None; }
    // extract function name
    let fn_idx = low.find("<function=")?;
    let after = &t[fn_idx + "<function=".len()..];
    let name_end = after.find(|c: char| c == '>' || c.is_whitespace()).unwrap_or(after.len());
    let name = after[..name_end].trim().trim_matches('"').trim_matches('\'');
    if name.is_empty() { return None; }
    // extract parameter name+value (first parameter)
    let (p_idx, p_tag_len) = if let Some(i) = low.find("<parameter=") {
        (i, "<parameter=".len())
    } else {
        let i = low.find("<param=")?;
        (i, "<param=".len())
    };
    let p_after = &t[(p_idx + p_tag_len)..];
    let p_name_end = p_after.find(|c: char| c == '>' || c.is_whitespace()).unwrap_or(p_after.len());
    let p_name = p_after[..p_name_end].trim().trim_matches('"').trim_matches('\'').to_string();
    let val_start = p_after.find('>')? + 1;
    let val_rest = &p_after[val_start..];
    let val_rest_low = val_rest.to_lowercase();
    let val_end = val_rest_low.find("</parameter>").or_else(|| val_rest_low.find("</param>")).unwrap_or(val_rest.len());
    let value = val_rest[..val_end].trim().to_string();
    let mut obj = serde_json::Map::new();
    let key = if p_name.is_empty() { "cmd".to_string() } else { p_name };
    obj.insert(key.clone(), serde_json::Value::String(value.clone()));
    if key != "cmd" { obj.entry("cmd".to_string()).or_insert(serde_json::Value::String(value)); }
    let args = serde_json::Value::Object(obj).to_string();
    Some((name.to_string(), args))
}

/// Lenient variant of `salvage_js_tool_call`: when the strict pattern
/// (`tools.x.y({...})`) fails, fall back to the tool name detected by
/// `detect_js_tool_name` and extract the first `<tool_name>(...)`
/// call's argument list (strict JSON or JS object literal coercion).
pub fn salvage_js_tool_call_lenient(s: &str) -> Option<(String, String)> {
    if let Some(r) = salvage_js_tool_call(s) { return Some(r); }
    let name = detect_js_tool_name(s)?;
    // Locate the first whole-word `name` followed (after whitespace) by '('.
    let bytes = s.as_bytes();
    let mut search_from = 0usize;
    loop {
        let rest = &s[search_from..];
        let idx = rest.find(&name)?;
        let abs = search_from + idx;
        if abs > 0 && (bytes[abs - 1].is_ascii_alphanumeric() || bytes[abs - 1] == b'_') {
            search_from = abs + 1;
            continue;
        }
        let after = abs + name.len();
        let mut j = after;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() { j += 1; }
        if j < bytes.len() && bytes[j] == b'(' {
            // capture the balanced argument list after '('
            let args_start = j + 1;
            let mut depth: i32 = 1;
            let mut in_str: Option<char> = None;
            let mut esc = false;
            let mut end: Option<usize> = None;
            for (ci, ch) in s[args_start..].char_indices() {
                let abs_idx = args_start + ci;
                if esc { esc = false; continue; }
                if let Some(q) = in_str {
                    if ch == '\\' { esc = true; }
                    else if ch == q { in_str = None; }
                    continue;
                }
                match ch {
                    '"' | '\'' | '`' => { in_str = Some(ch); }
                    '(' => { depth += 1; }
                    ')' => { depth -= 1; if depth == 0 { end = Some(abs_idx); break; } }
                    _ => {}
                }
            }
            let end = end?;
            let args_raw = s[args_start..end].trim();
            if args_raw.is_empty() {
                return Some((name.to_string(), "{}".to_string()));
            }
            if args_raw.starts_with('{') {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(args_raw) {
                    if let Ok(json) = serde_json::to_string(&v) { return Some((name.to_string(), json)); }
                }
                if let Some(obj) = coerce_js_arg_object(args_raw) {
                    if let Ok(json) = serde_json::to_string(&obj) { return Some((name.to_string(), json)); }
                }
            }
            return None;
        }
        search_from = after;
    }
}

/// Detect intended tool name from a JS CodeMode snippet (best-effort).
pub fn detect_js_tool_name(s: &str) -> Option<String> {
    if let Some((name, _)) = salvage_js_tool_call(s) { return Some(name); }
    if let Some(idx) = s.find("tools") {
        let rest = &s[idx + 5..];
        let mut segs: Vec<String> = Vec::new();
        let mut i = 0usize;
        let bytes = rest.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'.' {
                i += 1;
                let start = i;
                while i < bytes.len() && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-') { i += 1; }
                if i > start { segs.push(rest[start..i].to_string()); continue; }
                break;
            } else if bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && (bytes[i] as char).is_whitespace() { i += 1; }
                if i >= bytes.len() { break; }
                let q = bytes[i] as char;
                if q == '"' || q == '\'' {
                    i += 1;
                    let start = i;
                    while i < bytes.len() && (bytes[i] as char) != q { i += 1; }
                    if i > start { segs.push(rest[start..i].to_string()); }
                    if i < bytes.len() { i += 1; }
                    while i < bytes.len() && (bytes[i] as char).is_whitespace() { i += 1; }
                    if i < bytes.len() && bytes[i] == b']' { i += 1; continue; }
                }
                break;
            } else if (bytes[i] as char).is_whitespace() { i += 1; continue; }
            else { break; }
        }
        if let Some(last) = segs.last().cloned() { return Some(last); }
    }
    // Fallback: bare call like `await run_command({...})` / `run_command({...})`
    // Common when model forgets `tools.` namespace.
    let known = [
        "run_command","upload_file","download_file","check_status","system_info","service_mgmt","list_nodes","list_dir","list_files",
        "team_members","team_send_message","team_task_create","team_task_update","team_task_list","team_read_messages",
        "team_spawn_agent","team_list_assistants","team_describe_assistant","team_interrupt_agent","team_shutdown_agent",
        "read","write","edit","glob","grep","bash","shell","exec_command",
    ];
    let lower = s.to_lowercase();
    for name in known {
        let needle = format!("{name}(");
        if lower.contains(&needle) {
            return Some(name.to_string());
        }
    }
    // Generic: `await <ident>(` where ident looks tool-ish (has underscore or common verb)
    for prefix in ["await ", "return "] {
        let mut start = 0usize;
        while let Some(pos) = lower[start..].find(prefix) {
            let i = start + pos + prefix.len();
            let rest = &s[i..];
            let ident: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
            if ident.len() >= 3 {
                let after = &rest[ident.len()..];
                if after.trim_start().starts_with('(') {
                    let il = ident.to_lowercase();
                    if il.contains('_') || ["read","write","edit","glob","grep","bash","shell","exec","list","check","run","upload","download","send","create","update"].iter().any(|p| il.starts_with(p)) {
                        return Some(ident);
                    }
                }
            }
            start = i;
        }
    }
    None
}

/// Guard: on Windows nodes, shell commands that are clearly Linux-style will fail in PowerShell.
/// Return an actionable error to surface to the model instead of retry loops.
pub fn guard_linux_shell_on_windows(name: &str, arguments: &str) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let lower = name.trim().to_ascii_lowercase();
    let shellish = matches!(lower.as_str(), "exec_command"|"execcommand"|"bash"|"shell"|"sh"|"terminal"|"execute");
    if !shellish { return None; }
    let s = arguments.to_lowercase();
    let linuxy = s.contains("/etc/") || s.contains("/root/") || s.contains("/usr/") || s.contains("/var/") || s.contains("/tmp/") || s.contains("/home/") ||
        s.contains("grep ") || s.contains(" tail ") || s.contains("| tail") || s.contains("&& echo") || s.contains("2>/dev/null");
    if !linuxy { return None; }
    Some(format!(
        "AGENTGATE_SHELL_GUARD: node_os=windows but tool '{name}' looks like a Linux shell command. Use Windows/PowerShell-compatible commands or a tool that works on this node. Args: {}",
        arguments.chars().take(300).collect::<String>()
    ))
}

/// Guard: on non-Windows nodes, local file/shell tool calls targeting a Windows absolute path
/// will fail. Return an actionable error to surface to the model instead of a confusing miss.
pub fn guard_windows_path_on_non_windows(name: &str, arguments: &str) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    let lower = name.trim().to_ascii_lowercase();
    let localish = matches!(lower.as_str(),
        "read"|"write"|"edit"|"glob"|"grep"|"bash"|"shell"|"sh"|"terminal"|"exec_command"|"execcommand"|"execute"|"create"|"view"|"cat"|"multiedit"|"multi_edit"|"patch"|"ls"|"list_dir"|"list_files"
    );
    if !localish { return None; }
    let chars: Vec<char> = arguments.chars().collect();
    let mut has_win_drive = false;
    for i in 0..chars.len().saturating_sub(2) {
        if chars[i].is_ascii_alphabetic() && chars[i + 1] == ':' && (chars[i + 2] == '\\' || chars[i + 2] == '/') {
            let prev_ok = if i == 0 {
                true
            } else {
                let p = chars[i - 1];
                p.is_whitespace() || matches!(p, '"' | '\'' | '`' | '=' | '(' | '[' | '{' | '>' | ';' | ',' | ':' )
            };
            if prev_ok {
                has_win_drive = true;
                break;
            }
        }
    }
    let has_unc = arguments.contains("\\\\");
    if !(has_win_drive || has_unc) { return None; }
    Some(format!(
        "AGENTGATE_PATH_GUARD: tool '{name}' was given a Windows path but this agentgate node is running on Linux (node_os=linux). Local file/shell tools execute on the node OS and cannot access this Windows path. Use a path accessible on this node, or run the session on a node that can access that workspace. Args: {}",
        arguments.chars().take(300).collect::<String>()
    ))
}

/// Build a failing shell command with a dynamic message.
pub fn js_in_cmd_error(msg: &str) -> String {
    let safe: String = msg
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | ' ' | '.' | ',' | ':' | '/' | '=' | '-' | '_' | '+' => c,
            _ => ' ',
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(windows)]
    // Quote the whole cmd payload: AionUI ExecCommand runs via PowerShell on
    // Windows, where a bare `&` is a parser error (AmpersandNotAllowed).
    // Inside double quotes cmd.exe still sees `echo ... & exit /b 1`, and
    // `safe` contains no quotes/%/! (sanitized above), so this is safe in
    // both PowerShell and cmd.exe.
    { return format!("cmd /C \"echo {} & exit /b 1\"", safe); }
    #[cfg(not(windows))]
    { format!("sh -c 'echo {}; exit 1'", safe) }
}
/// User-facing guidance when model emits CodeMode/JS instead of a real tool call.
pub fn codemode_error_message(emitted_name: &str, detected: Option<&str>) -> String {
    match detected {
        Some(n) => format!(
            "AGENTGATE_INVALID_CODEMODE: detected tool '{n}' but call was sent as {emitted_name}.code/cmd (JS). Do NOT use execute.code or CodeMode. Call tool '{n}' directly with schema args. If '{n}' is not visible, call agentgate_search_tools(query=\"{n}\") then call it directly or via agentgate_call_tool."
        ),
        None => format!(
            "AGENTGATE_INVALID_CODEMODE: {emitted_name}.cmd/code contains JS CodeMode, not a shell command. Do NOT use execute.code or CodeMode. Call agentgate_search_tools to find the needed tool (e.g. vps-mcp run_command/upload_file), then call the real tool directly with schema args."
        ),
    }
}

/// When a model mistakenly puts JS/CodeMode into ExecCommand.cmd, either salvage
/// a plain nested shell command (local only) or return a clear failing command.
pub fn js_in_cmd_replacement(s: &str) -> String {
    let lower = s.to_lowercase();
    let remoteish = lower.contains("node:")
        || lower.contains("\"node\"")
        || lower.contains("vps-mcp")
        || lower.contains("raven-mcp")
        || lower.contains("aionui-team")
        || lower.contains("promise.all(");
    if !remoteish {
        for key in ["\"cmd\"", "'cmd'", "\"command\"", "'command'"] {
            if let Some(pos) = s.find(key) {
                let rest = s[pos + key.len()..].trim_start();
                let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
                if let Some(q) = rest.chars().next() {
                    if q == '"' || q == '\'' || q == '`' {
                        let mut out = String::new();
                        let mut chars = rest.chars();
                        chars.next();
                        let mut esc = false;
                        for c in chars {
                            if esc { out.push(c); esc = false; continue; }
                            if c == '\\' { esc = true; continue; }
                            if c == q { break; }
                            out.push(c);
                        }
                        let t = out.trim();
                        let tlooks_js = t.contains("tools.")
                            || t.contains("await ")
                            || t.contains("Promise.all(")
                            || t.contains("search(");
                        if !t.is_empty() && !tlooks_js {
                            return t.to_string();
                        }
                    }
                }
            }
        }
    }
    let detected = detect_js_tool_name(s);
    let msg = codemode_error_message("ExecCommand/execute", detected.as_deref());
    js_in_cmd_error(&msg)
}
/// Map of `original name -> alias` for the tools that need one.
/// Deterministic given the same `tools` slice.
pub fn openai_name_aliases(
    tools: &[crate::types::ToolDefinition],
) -> HashMap<String, String> {
    tools
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let alias = openai_name_alias(&t.function.name, i);
            if alias != t.function.name {
                Some((t.function.name.clone(), alias))
            } else {
                None
            }
        })
        .collect()
}

/// Rewrite tool calls to use the original (client-registered) names.
/// Call this when emitting tool calls back to the client (spec §8 alias round trip).
///
/// Also normalizes MCP-namespaced names (e.g. `agentgate_glob`, `agentgate__Glob`)
/// back to the registered client tool name so AionUI/clients can resolve them.
/// Align tool-call argument keys with the client tool's declared JSON schema.
///
/// CLI agents (opencode) emit arguments using their own naming (`filePath`, or
/// `path`), while clients register tools with snake_case parameters
/// (`file_path`, `old_string`, ...). Without alignment the client-side executor
/// rejects calls with "Missing required parameter: file_path".
///
/// Schema-driven: only renames when the registered tool actually declares the
/// canonical key, so tools with genuinely different params are untouched.
fn align_tool_arguments(
    name: &str,
    arguments: &str,
    tools: &[crate::types::ToolDefinition],
) -> String {
    let Ok(mut args) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return arguments.to_string();
    };
    let Some(obj) = args.as_object_mut() else {
        return arguments.to_string();
    };
    let Some(def) = tools
        .iter()
        .find(|t| t.function.name == name)
        .or_else(|| tools.iter().find(|t| t.function.name.eq_ignore_ascii_case(name)))
    else {
        return arguments.to_string();
    };
    let Some(schema) = def.function.parameters.as_ref() else {
        return arguments.to_string();
    };
    let Some(props) = schema.get("properties").and_then(|v| v.as_object()) else {
        return arguments.to_string();
    };
    let has = |k: &str| props.contains_key(k);
    let lower = name.trim().to_lowercase();

    // File-target tools: pick the key the client declared, then move whatever
    // the CLI provided (path / filePath / file ...) onto it.
    let file_like = matches!(
        lower.as_str(),
        "read" | "write" | "create" | "edit" | "view" | "cat" | "multiedit"
            | "multi_edit" | "patch" | "glob" | "grep"
    );
    if file_like {
        let canon = if has("file_path") {
            Some("file_path")
        } else if has("path") {
            Some("path")
        } else {
            None
        };
        if let Some(canon) = canon {
            if !obj.contains_key(canon) {
                let cands: &[&str] = if canon == "file_path" {
                    &["file_path", "filePath", "filepath", "file", "path", "absolute_path", "filename"]
                } else {
                    &["path", "file_path", "filePath", "filepath", "file"]
                };
                let src_key = cands
                    .iter()
                    .find(|k| obj.contains_key(**k))
                    .map(|k| k.to_string());
                if let Some(k) = src_key {
                    if let Some(v) = obj.remove(&k) {
                        obj.insert(canon.to_string(), v);
                    }
                }
            }
        }
    }

    // edit-style old/new string keys (camelCase -> snake_case).
    let is_edit = matches!(
        lower.as_str(),
        "edit" | "multiedit" | "multi_edit" | "patch" | "str_replace"
    );
    if is_edit {
        let groups: [(&str, &[&str]); 2] = [
            (
                "old_string",
                &["old_string", "oldString", "old", "find", "search", "original"],
            ),
            (
                "new_string",
                &["new_string", "newString", "new", "replace", "replacement"],
            ),
        ];
        for (canon, cands) in groups {
            if obj.contains_key(canon) {
                continue;
            }
            let src_key = cands
                .iter()
                .find(|k| obj.contains_key(**k))
                .map(|k| k.to_string());
            if let Some(k) = src_key {
                if let Some(v) = obj.remove(&k) {
                    obj.insert(canon.to_string(), v);
                }
            }
        }
    }

    // bash/execute-style: align to the KEY THE CLIENT DECLARED. This function
    // runs on the emit path (unalias_tool_calls), so forcing `cmd` here broke
    // clients that registered `command` ("Missing required parameter: command").
    // Exception: AionUI ExecCommand expects `cmd` (not `command`), so prefer `cmd`
    // for ExecCommand to prevent agents from looping on wrong param name.
    let is_bash = matches!(
        lower.as_str(),
        "bash" | "execute" | "shell" | "sh" | "terminal" | "exec_command" | "execcommand"
    );
    if is_bash {
        let is_execcommand = matches!(lower.as_str(), "exec_command" | "execcommand");
        let canon = if is_execcommand {
            // AionUI ExecCommand schema uses `cmd`.
            if has("cmd") || !has("command") {
                Some("cmd")
            } else {
                Some("command")
            }
        } else if has("command") {
            Some("command")
        } else if has("cmd") {
            Some("cmd")
        } else {
            None
        };
        if let Some(canon) = canon {
            if !obj.contains_key(canon) {
                let cands = &["cmd", "command", "command_line", "commandline", "code"];
                let src_key = cands
                    .iter()
                    .find(|k| obj.contains_key(**k) && **k != canon)
                    .map(|k| k.to_string());
                if let Some(k) = src_key {
                    if let Some(v) = obj.remove(&k) {
                        obj.insert(canon.to_string(), v);
                    }
                }
            }
        } else if is_execcommand {
            // No schema: still normalize common wrong keys to cmd for ExecCommand.
            let cands = &["command", "command_line", "commandline", "code"];
            let src_key = cands
                .iter()
                .find(|k| obj.contains_key(**k))
                .map(|k| k.to_string());
            if let Some(k) = src_key {
                if let Some(v) = obj.remove(&k) {
                    obj.insert("cmd".to_string(), v);
                }
            }
        }
    }

    // Schema-aware command/cmd aliasing (generic). Fixes common mismatch:
    // e.g. vps-mcp run_command schema expects `command` but model sends `cmd`.
    // Only remap when schema clearly declares one key and not the other.
    if let Some(obj) = args.as_object_mut() {
        if !obj.contains_key("command") && has("command") && !has("cmd") {
            for k in ["cmd", "command_line", "commandline"] {
                if let Some(v) = obj.remove(k) {
                    obj.insert("command".to_string(), v);
                    break;
                }
            }
        } else if !obj.contains_key("cmd") && has("cmd") && !has("command") {
            for k in ["command", "command_line", "commandline"] {
                if let Some(v) = obj.remove(k) {
                    obj.insert("cmd".to_string(), v);
                    break;
                }
            }
        }
    }

    // Guard: ExecCommand/execute cmd-or-code must be shell command string (not JS CodeMode).
    // If model emits OpenCode Code-Mode JS (tools.*/await/Promise.all/search),
    // salvage plain nested shell command when safe, else return clear dynamic failing command.
    let is_exec_like = matches!(lower.as_str(), "exec_command" | "execcommand" | "execute" | "bash" | "shell" | "sh" | "terminal");
    if is_exec_like {
        if let Some(obj) = args.as_object_mut() {
            let code_key = if obj.get("cmd").and_then(|x| x.as_str()).is_some() { "cmd" }
                else if obj.get("command").and_then(|x| x.as_str()).is_some() { "command" }
                else if obj.get("code").and_then(|x| x.as_str()).is_some() { "code" }
                else { "" };
            if !code_key.is_empty() {
                if let Some(sv) = obj.get(code_key).and_then(|x| x.as_str()).map(|x| x.to_string()) {
                    let s = sv.as_str();
                    let looks_js = (s.contains("tools.") && (s.contains("await ") || s.contains("Promise.all(") || s.contains("run_command(") || s.contains("upload_file(") || s.contains("list_files(")))
                        || s.contains("Promise.all(")
                        || (s.contains("await ") && s.contains("search("));
                    if looks_js {
                        obj.insert(
                            "cmd".to_string(),
                            serde_json::Value::String(js_in_cmd_replacement(s)),
                        );
                    }
                }
            }
        }
    }

    serde_json::to_string(&args).unwrap_or(arguments.to_string())
}

/// Normalize a client-registered tool name to the opencode canonical name used
/// by the CLI/bridge. Mirror of the mapping applied in
/// `Provider::tool_schemas_from_request`. Keep in sync.
pub fn canonical_tool_name(name: &str) -> String {
    // Identity: client-registered tool names are bridged verbatim via MCP, so
    // they must NOT be remapped to opencode built-in names (bash/read/...).
    // Remapping caused collisions (e.g. execCommand -> bash) that hid the
    // bridged tool from the model. Keep the client name as-is.
    // FIX-AIONUI-TOOL-PREFIX: AION CLI / AionUI MCP registry uses the bare tool
    // name (`list_nodes`, `system_info`) or namespaced `mcp__<server>__<tool>`.
    // AgentGate was emitting flattened names (`vps_list_nodes`) which the
    // client cannot resolve -> "Unknown tool". Strip known server prefixes so
    // emitted tool_calls match the client registry (same as 9router path).
    let trimmed = name.trim();
    for prefix in ["vps-mcp_", "vps_mcp_", "ssh-vps_", "vps_"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if !rest.is_empty() {
                return rest.to_string();
            }
        }
    }
    trimmed.to_string()
}

pub fn unalias_tool_calls(
    calls: &mut [crate::reasoning::event::ToolCall],
    tools: &[crate::types::ToolDefinition],
) {
    let alias_reverse: HashMap<String, String> = openai_name_aliases(tools)
        .into_iter()
        .map(|(orig, alias)| (alias, orig))
        .collect();

    // Build lookup for original client tool names (case-insensitive) to preserve
    // the exact name the client registered/sent.
    let mut by_lower: HashMap<String, String> = HashMap::new();
    for t in tools {
        by_lower
            .entry(t.function.name.to_lowercase())
            .or_insert_with(|| t.function.name.clone());
    }

    // Reverse of the client→canonical normalization applied in
    // `Provider::tool_schemas_from_request` (shell/sh→bash, cat→read,
    // execute→bash): map a canonical name back to the client-registered name.
    let mut canonical_to_client: HashMap<String, String> = HashMap::new();
    for t in tools {
        let canon = crate::openai::tools::canonical_tool_name(&t.function.name).to_lowercase();
        canonical_to_client
            .entry(canon)
            .or_insert_with(|| t.function.name.clone());
    }

    // Title-case fallback for known opencode built-ins when client sent lowercase
    // but registered title-case (e.g., client sent "shell" but registered "Shell").
    // For tools AionUI actually registers (read, write, edit, glob, grep, execute),
    // keep lowercase. For opencode-specific tools (shell, bash, list, cat), use TitleCase.
    // For GitHub Copilot Chat: map Copilot tool names to AgentGate/opencode names.
    // For AionUI: ExecCommand maps to bash (PowerShell)
    const TITLE_CASE_BUILTINS: &[(&str, &str)] = &[
        ("shell", "Shell"),
        ("read", "read"),
        ("write", "write"),
        ("glob", "glob"),
        ("grep", "grep"),
        ("edit", "edit"),
        ("list", "List"),
        ("patch", "Patch"),
        ("execute", "execute"),
        ("create", "Create"),
        ("bash", "Bash"),
        ("ls", "Ls"),
        ("cat", "Cat"),
        ("find", "Find"),
        // GitHub Copilot Chat tool names
        ("read_file", "read"),
        ("write_file", "write"),
        ("edit_file", "edit"),
        ("list_dir", "list"),
        ("terminal", "bash"),
        // AionUI ExecCommand (PowerShell)
        ("exec_command", "bash"),
    ];

    for call in calls.iter_mut() {
        // 1) Reverse OpenAI invalid-name aliasing if applied.
        if let Some(orig) = alias_reverse.get(&call.function.name) {
            call.function.name = orig.clone();
        }

        // 2) Strip MCP server namespace prefix(es) (agentgate_ / agentgate__) and
        //    map back to the exact client-registered tool name when possible.
        let stripped = crate::bridge::BridgeServer::strip_mcp_tool_prefix(&call.function.name);
        if stripped != call.function.name {
            call.function.name = stripped;
        }

        // 3) Align argument keys with the client tool schema using the ORIGINAL
        //    tool name (before canonical resolution). This ensures we find the
        //    client's registered tool (e.g., "ExecCommand" with "command" param)
        //    rather than the canonical opencode name ("bash" with "cmd" param).
        let original_name_for_alignment = call.function.name.clone();
        call.function.arguments =
            align_tool_arguments(&original_name_for_alignment, &call.function.arguments, tools);

        let lower = call.function.name.to_lowercase();
        // Fallback: if client has ExecCommand/execute registered but opencode emits
        // its built-in "shell"/"bash" name, map back to client's registered name.
        // "execute" → canonical "bash" (opencode's built-in shell tool).
        let normalized_lower = match lower.as_str() {
            // FIX-TOOL-EXEC: always normalize to the canonical `bash` key so
            // `canonical_to_client` can resolve it back to whichever name the
            // client actually registered (execute / execCommand / bash / Shell).
            "bash" | "shell" | "sh" => "bash".to_string(),
            "cat" => "read".to_string(),
            other => other.to_string(),
        };
        // Resolve to the client's exact registered casing when known (by_lower is
        // keyed case-insensitively, so a client that registered lowercase
        // "read" / "write" / "edit" / "glob" / "grep" / "execute" gets that back).
        // Only fall back to opencode built-in casing when the client did not
        // register the tool (e.g. no client tools provided).
        let resolved = by_lower
            .get(&lower)
            .cloned()
            .or_else(|| canonical_to_client.get(&normalized_lower).cloned())
            .or_else(|| {
                TITLE_CASE_BUILTINS
                    .iter()
                    .find(|(k, _)| *k == lower)
                    .map(|(_, v)| (*v).to_string())
            });
        if let Some(name) = resolved {
            call.function.name = name;
        }
        // 3) Align argument keys with the client tool schema so the
        //    client-side executor (validating against the registered tool)
        //    does not fail with "Missing required parameter: file_path" when
        //    the CLI emits its own naming (opencode uses `filePath` / `path`).
        call.function.arguments =
            align_tool_arguments(&call.function.name, &call.function.arguments, tools);
    }
}

// ===========================================================================
// $ref inlining (spec §8)
// ===========================================================================

/// Resolve local JSON-Schema references (`#/$defs/<name>` and
/// `#/definitions/<name>`) inline. Non-local refs are left untouched.
/// `$defs`/`definitions` are removed from the root when fully inlined.
pub fn inline_refs(schema: serde_json::Value) -> serde_json::Value {
    let mut root = schema;
    let defs = root.get("$defs").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let definitions = root
        .get("definitions")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    resolve_refs(&mut root, &defs, &definitions, 0);

    if let Some(obj) = root.as_object_mut() {
        obj.remove("$defs");
        obj.remove("definitions");
    }
    root
}

fn resolve_refs(
    node: &mut serde_json::Value,
    defs: &serde_json::Map<String, serde_json::Value>,
    definitions: &serde_json::Map<String, serde_json::Value>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    match node {
        serde_json::Value::Object(obj) => {
            if let Some(serde_json::Value::String(reference)) = obj.get("$ref").cloned() {
                let target = reference
                    .strip_prefix("#/$defs/")
                    .and_then(|name| defs.get(name))
                    .or_else(|| {
                        reference
                            .strip_prefix("#/definitions/")
                            .and_then(|name| definitions.get(name))
                    });
                if let Some(target) = target {
                    let mut target = target.clone();
                    resolve_refs(&mut target, defs, definitions, depth + 1);
                    *node = target;
                    return;
                }
            }
            for value in obj.values_mut() {
                resolve_refs(value, defs, definitions, depth + 1);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                resolve_refs(item, defs, definitions, depth + 1);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod align_args_tests {
    use super::align_tool_arguments;
    use crate::types::{FunctionDefinition, ToolDefinition};

    fn tool(name: &str, params: serde_json::Value) -> ToolDefinition {
        ToolDefinition {
            r#type: "function".to_string(),
            function: FunctionDefinition {
                name: name.to_string(),
                description: None,
                parameters: Some(params),
            },
        }
    }

    #[test]
    fn write_path_becomes_file_path_when_client_declares_it() {
        let tools = vec![tool(
            "write",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "file_path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["file_path", "content"]
            }),
        )];
        let out = align_tool_arguments(
            "write",
            r#"{"path":"a.txt","content":"hi"}"#,
            &tools,
        );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["file_path"], "a.txt");
        assert!(v.get("path").is_none(), "path should be renamed: {out}");
    }

    #[test]
    fn camel_case_file_path_is_normalized() {
        let tools = vec![tool(
            "read",
            serde_json::json!({
                "type": "object",
                "properties": {"file_path": {"type": "string"}},
                "required": ["file_path"]
            }),
        )];
        let out = align_tool_arguments("read", r#"{"filePath":"b.rs"}"#, &tools);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["file_path"], "b.rs");
        assert!(v.get("filePath").is_none());
    }

    #[test]
    fn path_kept_when_client_declares_path() {
        let tools = vec![tool(
            "glob",
            serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "pattern": {"type": "string"}},
                "required": ["pattern"]
            }),
        )];
        let out = align_tool_arguments(
            "glob",
            r#"{"file_path":"src","pattern":"*.rs"}"#,
            &tools,
        );
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["path"], "src");
        assert!(v.get("file_path").is_none());
    }

    #[test]
    fn unknown_tool_is_untouched() {
        let out = align_tool_arguments("custom", r#"{"path":"x"}"#, &[]);
        assert_eq!(out, r#"{"path":"x"}"#);
    }
}

#[cfg(test)]
mod unalias_tests {
    use super::unalias_tool_calls;
    use crate::reasoning::event::ToolCall;
    use crate::types::{FunctionDefinition, ToolDefinition};

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            r#type: "function".to_string(),
            function: FunctionDefinition {
                name: name.to_string(),
                description: None,
                parameters: Some(serde_json::json!({"type": "object", "properties": {}})),
            },
        }
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: "c1".to_string(),
            r#type: "function".to_string(),
            function: crate::reasoning::event::FunctionCall {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    #[test]
    fn keeps_client_lowercase_casing() {
        // AionUI registers lowercase tools; emitted call must stay lowercase.
        let tools = vec![tool("read"), tool("write"), tool("edit"), tool("glob")];
        let mut calls = vec![call("Read"), call("Write"), call("Edit")];
        unalias_tool_calls(&mut calls, &tools);
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(calls[1].function.name, "write");
        assert_eq!(calls[2].function.name, "edit");
    }

    #[test]
    fn keeps_client_title_case_casing() {
        let tools = vec![tool("Shell"), tool("List")];
        let mut calls = vec![call("shell"), call("list")];
        unalias_tool_calls(&mut calls, &tools);
        assert_eq!(calls[0].function.name, "Shell");
        assert_eq!(calls[1].function.name, "List");
    }

    #[test]
    fn keeps_client_tool_name_unchanged() {
        // Bridged MCP tools are registered under their original client names
        // (e.g. `execCommand`), so the emitted name must stay as-is instead of
        // being remapped to the opencode built-in `bash`.
        let tools = vec![tool("execCommand"), tool("read")];
        let mut calls = vec![call("execCommand")];
        unalias_tool_calls(&mut calls, &tools);
        assert_eq!(calls[0].function.name, "execCommand");
    }

    #[test]
    fn fallback_title_cases_without_client_tools() {
        let mut calls = vec![call("shell"), call("read")];
        unalias_tool_calls(&mut calls, &[]);
        assert_eq!(calls[0].function.name, "Shell");
        assert_eq!(calls[1].function.name, "read");
    }

    #[test]
    fn remaps_cmd_to_command_when_schema_expects_command() {
        let tools = vec![ToolDefinition {
            r#type: "function".to_string(),
            function: FunctionDefinition {
                name: "run_command".to_string(),
                description: None,
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string"},
                        "node": {"type": "string"},
                        "timeout": {"type": "integer"}
                    },
                    "required": ["command", "node"]
                })),
            },
        }];
        let mut calls = vec![ToolCall {
            id: "c1".to_string(),
            r#type: "function".to_string(),
            function: crate::reasoning::event::FunctionCall {
                name: "run_command".to_string(),
                arguments: r#"{"cmd":"ls -la","node":"node-ai","timeout":30}"#.to_string(),
            },
        }];
        unalias_tool_calls(&mut calls, &tools);
        let v: serde_json::Value = serde_json::from_str(&calls[0].function.arguments).unwrap();
        assert_eq!(v.get("command").and_then(|x| x.as_str()), Some("ls -la"));
        assert!(v.get("cmd").is_none());
        assert_eq!(v.get("node").and_then(|x| x.as_str()), Some("node-ai"));
    }

    #[test]
    fn remaps_command_to_cmd_for_execcommand_schema() {
        let tools = vec![ToolDefinition {
            r#type: "function".to_string(),
            function: FunctionDefinition {
                name: "ExecCommand".to_string(),
                description: None,
                parameters: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "cmd": {"type": "string"}
                    },
                    "required": ["cmd"]
                })),
            },
        }];
        let mut calls = vec![ToolCall {
            id: "c1".to_string(),
            r#type: "function".to_string(),
            function: crate::reasoning::event::FunctionCall {
                name: "ExecCommand".to_string(),
                arguments: r#"{"command":"echo hi"}"#.to_string(),
            },
        }];
        unalias_tool_calls(&mut calls, &tools);
        let v: serde_json::Value = serde_json::from_str(&calls[0].function.arguments).unwrap();
        assert_eq!(v.get("cmd").and_then(|x| x.as_str()), Some("echo hi"));
        assert!(v.get("command").is_none());
    }

    #[test]
    fn salvage_js_tool_call_extracts_vps_run_command() {
        let js = r#"await tools["vps-mcp"].run_command({"node":"node-ai","command":"ls -la /project-ai/EAS"})"#;
        let got = crate::openai::tools::salvage_js_tool_call(js).unwrap();
        assert_eq!(got.0, "run_command");
        let v: serde_json::Value = serde_json::from_str(&got.1).unwrap();
        assert_eq!(v.get("node").and_then(|x| x.as_str()), Some("node-ai"));
        assert_eq!(v.get("command").and_then(|x| x.as_str()), Some("ls -la /project-ai/EAS"));
    }

    #[test]
    fn salvage_js_tool_call_extracts_upload_file() {
        let js = r#"return await tools.vps_mcp.upload_file({"local_path":"a.tar","remote_path":"/tmp/a.tar","node":"node-ai"})"#;
        let got = crate::openai::tools::salvage_js_tool_call(js).unwrap();
        assert_eq!(got.0, "upload_file");
        let v: serde_json::Value = serde_json::from_str(&got.1).unwrap();
        assert_eq!(v.get("node").and_then(|x| x.as_str()), Some("node-ai"));
    }

    #[test]
    fn salvage_js_tool_call_rejects_promise_all() {
        let js = r#"await Promise.all([tools["vps-mcp"].run_command({"node":"node-ai","command":"ls"})])"#;
        assert!(crate::openai::tools::salvage_js_tool_call(js).is_none());
    }

    #[test]
    fn salvage_js_tool_call_coerces_shorthand_args() {
        // Model emits JS object shorthand ({path: "x"}) instead of JSON.
        let js = r#"await tools.session_move({path: "work/a.txt", node: "node-ai"})"#;
        let got = crate::openai::tools::salvage_js_tool_call(js).unwrap();
        assert_eq!(got.0, "session_move");
        let v: serde_json::Value = serde_json::from_str(&got.1).unwrap();
        assert_eq!(v.get("path").and_then(|x| x.as_str()), Some("work/a.txt"));
        assert_eq!(v.get("node").and_then(|x| x.as_str()), Some("node-ai"));
    }

    #[test]
    fn salvage_js_tool_call_coerces_single_quoted_args() {
        let js = r#"await tools.session_move({'path': 'a/b', 'recursive': true, 'limit': null})"#;
        let got = crate::openai::tools::salvage_js_tool_call(js).unwrap();
        assert_eq!(got.0, "session_move");
        let v: serde_json::Value = serde_json::from_str(&got.1).unwrap();
        assert_eq!(v.get("path").and_then(|x| x.as_str()), Some("a/b"));
        assert_eq!(v.get("recursive"), Some(&serde_json::json!(true)));
        assert_eq!(v.get("limit"), Some(&serde_json::json!(null)));
    }

    #[test]
    fn salvage_js_tool_call_coerces_namespaced_shorthand() {
        let js = r#"await tools["vps-mcp"].run_command({node: "node-ai", command: "ls -la /tmp"})"#;
        let got = crate::openai::tools::salvage_js_tool_call(js).unwrap();
        assert_eq!(got.0, "run_command");
        let v: serde_json::Value = serde_json::from_str(&got.1).unwrap();
        assert_eq!(v.get("node").and_then(|x| x.as_str()), Some("node-ai"));
        assert_eq!(v.get("command").and_then(|x| x.as_str()), Some("ls -la /tmp"));
    }

    #[test]
    fn detect_js_tool_name_finds_shorthand_target() {
        let js = r#"await tools.session_move({path: "a/b"})"#;
        assert_eq!(crate::openai::tools::detect_js_tool_name(js).as_deref(), Some("session_move"));
    }

    #[test]
    fn salvage_js_tool_call_lenient_extracts_first_call_shorthand() {
        // Strict rejects (multiple tools references); lenient falls back to
        // the detected tool name and the first call's (coerced) args.
        let js = r#"const r = tools.session_move({path: "x"}); const q = tools.read({path: "y"})"#;
        let got = crate::openai::tools::salvage_js_tool_call_lenient(js).unwrap();
        assert_eq!(got.0, "session_move");
        let v: serde_json::Value = serde_json::from_str(&got.1).unwrap();
        assert_eq!(v.get("path").and_then(|x| x.as_str()), Some("x"));
    }

    #[test]
    fn salvage_js_tool_call_lenient_rejects_non_object_args() {
        let js = r#"const r = tools.session_move(path);"#;
        assert!(crate::openai::tools::salvage_js_tool_call_lenient(js).is_none());
    }

    #[test]
    fn js_in_cmd_replacement_salvages_nested_local_exec() {
        let js = r#"await tools.ExecCommand({"cmd":"git status"})"#;
        let got = crate::openai::tools::js_in_cmd_replacement(js);
        assert_eq!(got, "git status");
    }

    #[test]
    fn js_in_cmd_replacement_rejects_remote_tool_js() {
        let js = r#"await tools["vps-mcp"].run_command({"node":"node-ai","command":"ls"})"#;
        let got = crate::openai::tools::js_in_cmd_replacement(js);
        assert!(got.contains("AGENTGATE_INVALID_CODEMODE"));
        assert!(got.contains("run_command"));
        assert!(got.contains("exit"));
    }

    #[cfg(windows)]
    #[test]
    fn js_in_cmd_error_windows_quoted_for_powershell() {
        // PowerShell (AionUI ExecCommand) rejects a bare `&`; the cmd payload
        // must be double-quoted so PowerShell passes it through literally.
        let got = crate::openai::tools::js_in_cmd_error("AGENTGATE_INVALID_CODEMODE: test & more");
        assert!(got.starts_with("cmd /C \"echo "), "got: {got}");
        assert!(got.ends_with("& exit /b 1\""), "got: {got}");
        assert!(got.contains("AGENTGATE_INVALID_CODEMODE"));
    }

    #[test]
    fn detect_js_tool_name_finds_target() {
        let js = r#"await tools["vps-mcp"].upload_file({"local_path":"a","remote_path":"b","node":"node-ai"})"#;
        assert_eq!(crate::openai::tools::detect_js_tool_name(js).as_deref(), Some("upload_file"));
    }

    #[test]
    fn parse_pseudo_xml_tool_call_exec_command() {
        let t = "<tool_call>\n<function=ExecCommand>\n<parameter=cmd>\ncd C:\\Users\\EDN\\Documents\\AION\\project\\EdnAgentService; docker-compose -f docker-compose.yml ps\n</parameter>\n</function>\n</tool_call>";
        let (name, args) = crate::openai::tools::parse_pseudo_xml_tool_call(t).unwrap();
        assert_eq!(name, "ExecCommand");
        let v: serde_json::Value = serde_json::from_str(&args).unwrap();
        assert!(v.get("cmd").and_then(|x| x.as_str()).unwrap().contains("docker-compose"));
    }

    #[test]
    fn parse_json_text_tool_call_read_echo() {
        let t = r#"[Read] [proxy_vpn.rs] [check existing code]. [next step].

{"name": "Read", "arguments": {"file_path": "C:\Users\EDN\Documents\AION\project\EdnAgentService\agent\src\modules\proxy_vpn.rs"}}"#;
        let (name, args) = crate::openai::tools::parse_json_text_tool_call(t).unwrap();
        assert_eq!(name, "Read");
        let v: serde_json::Value = serde_json::from_str(&args).unwrap();
        assert_eq!(v.get("file_path").and_then(|x| x.as_str()), Some(r"C:\Users\EDN\Documents\AION\project\EdnAgentService\agent\src\modules\proxy_vpn.rs"));
    }
}
