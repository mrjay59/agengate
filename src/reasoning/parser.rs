//! Reasoning parser for CLI output.
//!
//! Tolerant by design: unknown events are ignored, malformed JSON lines are
//! skipped (RS16), CRLF is normalized (RS22), and oversized lines are dropped
//! before parsing so a hostile child cannot exhaust memory.

use crate::reasoning::event::{ActivityKind, FinishReason, RunEvent, ReasoningKind, FunctionCall, ToolCall};
use super::limit::normalize_line_endings;
use std::collections::HashMap;

/// Maximum accepted stdout line (4 MiB).
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

fn is_tool_trace_marker(line: &str) -> bool {
    let t = line.trim_start();
    (t.starts_with("[assistant tool_call") || t.starts_with("[tool_call ") || t.starts_with("[tool call"))
        && t.contains("id=")
        || (t.starts_with("[tool result") || t.starts_with("[tool_result"))
            && (t.contains("id=") || t.contains("name="))
}

fn is_bracket_tool_trace_line(line: &str) -> bool {
    let t = line.trim();
    if !t.starts_with('[') { return false; }
    // Match lines like: [team_task_update {...}] → skipped: task review.
    // or [tool_name {...}] -> ...
    let Some(end) = t.find(']') else { return false; };
    let inside = t[1..end].trim();
    if inside.is_empty() { return false; }
    let mut parts = inside.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    let name_ok = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'));
    if !name_ok { return false; }
    let has_json_args = rest.starts_with('{') || rest.starts_with('[') || rest.contains("\"task_id\"") || rest.contains("\"name\"");
    let has_arrow = t[end+1..].trim_start().starts_with('→') || t[end+1..].trim_start().starts_with("->") || t[end+1..].trim_start().starts_with("skipped") || t[end+1..].trim_start().starts_with("error");
    let known_prefix = name.starts_with("team_") || name.starts_with("opencode_") || name.starts_with("mcp__") || name.contains("tool_call") || name.contains("tool_result");
    (known_prefix && (has_json_args || has_arrow || rest.is_empty())) || (has_json_args && has_arrow)
}

fn extract_function_call(line: &str) -> Option<(&str, &str)> {
    let t = line.trim();
    if t.is_empty() { return None; }
    let paren_idx = t.find('(')?;
    if !t.ends_with(')') {
        return None;
    }
    let name_part = t[..paren_idx].trim();
    let args_part = t[paren_idx + 1..t.len() - 1].trim();
    if name_part.is_empty() || !args_part.starts_with('{') || !args_part.ends_with('}') {
        return None;
    }
    Some((name_part, args_part))
}

fn is_tool_ish_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("read")
        || name.eq_ignore_ascii_case("write")
        || name.eq_ignore_ascii_case("edit")
        || name.eq_ignore_ascii_case("grep")
        || name.eq_ignore_ascii_case("glob")
        || name.eq_ignore_ascii_case("execcommand")
        || name.eq_ignore_ascii_case("exec_command")
        || name.eq_ignore_ascii_case("bash")
        || name.starts_with("team_")
        || name.starts_with("mcp__")
        || name.starts_with("default_api.")
}

/// Bracket-style textual tool call header: `[Edit]`, `[Edit] {...}`.
/// Returns (raw name, optional same-line remainder) when the bracketed
/// token looks like a tool name (tool-ish builtins, agentgate_-namespaced,
/// team_/mcp__/default_api.). Multi-line bodies are handled by callers.
fn bracket_tool_call_start(line: &str) -> Option<(String, Option<String>)> {
    let t = line.trim();
    if !t.starts_with('[') {
        return None;
    }
    let close = t.find(']')?;
    let name = t[1..close].trim();
    if name.is_empty()
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'))
    {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let deprefixed = lower
        .strip_prefix("agentgate__")
        .or_else(|| lower.strip_prefix("agentgate_"))
        .unwrap_or(&lower);
    if !(is_tool_ish_name(name)
        || is_tool_ish_name(deprefixed)
        || lower.starts_with("agentgate_")
        || lower.starts_with("team_")
        || lower.starts_with("mcp__")
        || lower.starts_with("default_api."))
    {
        return None;
    }
    let rest = t[close + 1..].trim();
    Some((name.to_string(), if rest.is_empty() { None } else { Some(rest.to_string()) }))
}

fn is_textual_tool_leak_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() { return false; }
    // Function-call style Name({...}) detection for backstop scrub
    if let Some((name, _args)) = extract_function_call(t) {
        let name_ok = !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'));
        if name_ok {
            // Defense in depth: MCP-namespaced emission (agentgate_Glob({...}),
            // agentgate__Read({...})) must be scrubbed even when the args are
            // malformed and recovery cannot parse them.
            let lower = name.to_ascii_lowercase();
            let deprefixed = lower
                .strip_prefix("agentgate__")
                .or_else(|| lower.strip_prefix("agentgate_"))
                .unwrap_or(&lower);
            // Defense in depth: suppress all agentgate_ prefixed names regardless of tool_ish status.
            // This catches malformed tool calls that try_recover_tool_call() misses.
            if deprefixed.starts_with("agentgate_") || name.to_ascii_lowercase().starts_with("agentgate_") {
                return true;
            }
            let known_tool_ish = is_tool_ish_name(name) || is_tool_ish_name(deprefixed);
            if known_tool_ish {
                return true;
            }
        }
    }
    // Loose fallback when args are malformed: a leading `Name(` for a
    // tool-ish name (incl. agentgate_-namespaced) is still a leak.
    if let Some(paren) = t.find('(') {
        let name = t[..paren].trim();
        let name_ok = !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'));
        if name_ok {
            let lower = name.to_ascii_lowercase();
            let deprefixed = lower
                .strip_prefix("agentgate__")
                .or_else(|| lower.strip_prefix("agentgate_"))
                .unwrap_or(&lower);
            if is_tool_ish_name(name) || is_tool_ish_name(deprefixed) {
                return true;
            }
        }
    }
    // Gemini/code-exec style
    if t.contains("default_api.") && (t.contains("print(") || t.starts_with("print(") || t.starts_with("default_api.")) {
        return true;
    }
    // tool_code / tool_call textual markers
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("tool_code:") || lower.starts_with("tool_call:") || lower.starts_with("function_call:") {
        return true;
    }
    // XML-ish tool blocks emitted as text
    if lower.starts_with("<tool_call") || lower.starts_with("</tool_call")
        || lower.starts_with("<function_call") || lower.starts_with("</function_call")
        || lower.starts_with("<tool_code") || lower.starts_with("</tool_code")
        || lower.starts_with("<tool_result") || lower.starts_with("</tool_result") {
        return true;
    }
    // ReAct-style leaked tool intent
    if (lower.starts_with("action:") || lower.starts_with("action input:")) && (t.contains('{') || t.contains("default_api.") || lower.contains("tool")) {
        return true;
    }
    false
}

fn is_tool_trace_boundary(line: &str) -> bool {
    let t = line.trim();
    t.starts_with("[user]")
        || t.starts_with("[assistant]")
        || t.starts_with("[system]")
        || is_tool_trace_marker(t)
        || is_bracket_tool_trace_line(t)
        || is_textual_tool_leak_line(t)
        || is_raw_tool_call_json_start(t)
}

fn extract_json_tool_name(t: &str) -> Option<&str> {
    let pos = t.find("\"name\"")?;
    let rest = &t[pos + 6..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('"') { return None; }
    let val = &after[1..];
    let endq = val.find('"')?;
    let name = &val[..endq];
    let toolish = !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/'));
    if toolish { Some(name) } else { None }
}

fn is_raw_tool_call_json(line: &str) -> bool {
    let t = line.trim();
    let is_jsonish = (t.starts_with('{') && t.ends_with('}')) || (t.starts_with('[') && t.ends_with(']'));
    if !is_jsonish {
        return false;
    }    // Gemini/code-exec style leaked tool call: [{"tool_code":"print(default_api...)"}]
    if t.contains("\"tool_code\"") {
        return true;
    }
    if t.contains("default_api.") && (t.contains("print(") || t.contains("\"name\"") || t.contains("\"tool\"")) {
        return true;
    }
    let has_args = t.contains("\"parameters\"") || t.contains("\"arguments\"") || t.contains("\"input\"");
    let has_name = t.contains("\"name\"");
    if has_name && has_args && extract_json_tool_name(t).is_some() {
        return true;
    }
    // tool_calls / function_call wrappers
    (t.contains("\"tool_calls\"") || t.contains("\"function_call\"")) && (has_args || has_name)
}

fn is_raw_tool_call_json_start(line: &str) -> bool {
    let t = line.trim();
    if !(t.starts_with('{') || t.starts_with('[')) {
        return false;
    }
    if t.contains("\"tool_code\"") {
        return true;
    }
    if t.contains("default_api.") && (t.contains("print(") || t.contains("\"name\"") || t.contains("\"tool\"")) {
        return true;
    }
    let has_name = t.contains("\"name\"");
    let has_args = t.contains("\"parameters\"") || t.contains("\"arguments\"") || t.contains("\"input\"");
    if has_name && has_args && extract_json_tool_name(t).is_some() {
        return true;
    }
    // common wrapper starts
    if t.starts_with("[{") && has_name && has_args { return true; }
    if t.contains("\"tool_calls\"") && (t.starts_with('{') || t.starts_with('[')) { return true; }
    false
}

fn json_brace_delta(s: &str) -> i32 {
    let mut delta: i32 = 0;
    let mut in_str = false;
    let mut esc = false;
    for ch in s.chars() {
        if in_str {
            if esc { esc = false; continue; }
            if ch == '\\' { esc = true; continue; }
            if ch == '"' { in_str = false; }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' | '[' => delta += 1,
            '}' | ']' => delta -= 1,
            _ => {}
        }
    }
    delta
}

/// Strip leaked tool-trace blocks from model text.
/// Removes trace marker lines and their payload. Stops payload skipping at the next
/// trace marker, role boundary, or when prose-like text appears after payload.
pub(crate) fn scrub_tool_trace_text(text: &str) -> String {
    if !text.contains("[tool_call")
        && !text.contains("[assistant tool_call")
        && !text.contains("[tool result")
        && !text.contains("[tool_result")
        && !text.contains("[tool call")
        && !text.contains("[team_")
        && !text.contains("[opencode_")
        && !text.contains("[mcp__")
        && !text.contains("] →")
        && !text.contains("] ->")
        && !text.contains("\"name\": \"opencode_")
        && !text.contains("\"name\":\"opencode_")
        && !text.contains("\"parameters\"")
        && !text.contains("\"arguments\"")
        && !text.contains("\"tool_calls\"")
        && !text.contains("\"function_call\"")
        && !text.contains("\"tool_code\"")
        && !text.contains("default_api.")
        && !text.lines().any(|l| bracket_tool_call_start(l.trim()).is_some())
    {
        return text.to_string();
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_end_matches(['\n', '\r']).trim();
        if is_textual_tool_leak_line(trimmed) {
            i += 1;
            continue;
        }
        if bracket_tool_call_start(trimmed).is_some() {
            // Bracket-style leaked call ("[Edit]" + JSON payload lines).
            // Skip the marker, the JSON payload (brace-balanced), and an
            // optional trailing ",{...}" reason object line.
            i += 1;
            let mut depth: i32 = 0;
            let mut consumed_any = false;
            while i < lines.len() {
                let lt = lines[i].trim_end_matches(['\n', '\r']).trim();
                if depth == 0 {
                    if lt.starts_with('{') {
                        depth += json_brace_delta(lt);
                        if depth < 0 { depth = 0; }
                        consumed_any = true;
                        i += 1;
                        continue;
                    }
                    if consumed_any && lt.starts_with(",{") {
                        i += 1; // reason trailer object (single line)
                    }
                    break;
                }
                depth += json_brace_delta(lt);
                if depth < 0 { depth = 0; }
                i += 1;
            }
            continue;
        }
        if is_tool_trace_marker(trimmed) || is_bracket_tool_trace_line(trimmed) {
            i += 1;
            // For bracket trace lines (single-line), don't consume following prose.
            if is_bracket_tool_trace_line(trimmed) && !is_tool_trace_marker(trimmed) {
                continue;
            }
            while i < lines.len() {
                let p = lines[i];
                let pt = p.trim_end_matches(['\n', '\r']).trim();
                if is_tool_trace_boundary(pt) || is_textual_tool_leak_line(pt) || is_raw_tool_call_json(pt) || is_raw_tool_call_json_start(pt) {
                    break;
                }
                if !pt.is_empty()
                    && pt.chars().next().map(|c| c.is_alphabetic()).unwrap_or(false)
                    && pt.contains(' ')
                    && !pt.starts_with('{')
                    && !pt.starts_with('[')
                    && !pt.starts_with('<')
                    && !pt.starts_with('/')
                    && !pt.starts_with('*')
                    && !pt.starts_with('#')
                    && !pt.starts_with("```")
                {
                    let prev_empty = i > 0
                        && lines[i - 1]
                            .trim_end_matches(['\n', '\r'])
                            .trim()
                            .is_empty();
                    let looks_like_sentence = pt.ends_with('.')
                        || pt.ends_with(':')
                        || pt.ends_with('?')
                        || pt.starts_with("Let ")
                        || pt.starts_with("Now ")
                        || pt.starts_with("I ")
                        || pt.starts_with("The ")
                        || pt.starts_with("Here ")
                        || pt.starts_with("That");
                    if prev_empty || looks_like_sentence {
                        break;
                    }
                }
                i += 1;
            }
            continue;
        }
        if is_raw_tool_call_json(trimmed) {
            i += 1;
            continue;
        }
        if is_raw_tool_call_json_start(trimmed) {
            // Skip a (possibly multiline) leaked tool-call JSON blob.
            let mut depth: i32 = 0;
            let mut steps = 0usize;
            while i < lines.len() && steps < 4000 {
                let l = lines[i];
                let lt = l.trim_end_matches(['\n', '\r']).trim();
                depth += json_brace_delta(lt);
                i += 1;
                steps += 1;
                if depth <= 0 {
                    break;
                }
                // Safety: stop if we clearly hit normal prose after closing-ish noise.
                if depth == 0 { break; }
            }
            continue;
        }
        // Peek for tool_code/default_api JSON blocks that start with bare '[' or '{'
        if trimmed == "[" || trimmed == "{" || trimmed == "[{" {
            let mut look = i + 1;
            let mut found = false;
            let mut scanned = 0usize;
            while look < lines.len() && scanned < 10 {
                let lt = lines[look].trim_end_matches(['\n', '\r']).trim();
                look += 1;
                if lt.is_empty() { continue; }
                scanned += 1;
                if lt.contains("\"tool_code\"") || (lt.contains("default_api.") && lt.contains("print(")) {
                    found = true;
                    break;
                }
                // keep scanning shallow structural lines
                if lt == "{" || lt == "[" || lt == "}," || lt == "]," || lt.starts_with("\"") {
                    continue;
                }
                break;
            }
            if found {
                let mut depth: i32 = 0;
                let mut steps = 0usize;
                while i < lines.len() && steps < 4000 {
                    let l = lines[i];
                    let lt = l.trim_end_matches(['\n', '\r']).trim();
                    depth += json_brace_delta(lt);
                    i += 1;
                    steps += 1;
                    if depth <= 0 { break; }
                }
                continue;
            }
        }
        out.push_str(line);
        i += 1;
    }
    out
}

/// Parser for reasoning from CLI output.
pub struct ReasoningParser {
    current_block: u32,
    in_reasoning: bool,
    reasoning_kind: ReasoningKind,
    done: bool,
    /// Lowercase tool name → original client-registered name (case-preserving).
    /// Used to restore exact casing after MCP prefix strip (e.g. `glob` → `Glob`).
    tool_by_lower: Option<HashMap<String, String>>,
}

impl ReasoningParser {
    pub fn new() -> Self {
        Self {
            current_block: 0,
            in_reasoning: false,
            reasoning_kind: ReasoningKind::Raw,
            done: false,
            tool_by_lower: None,
        }
    }

    /// Register client-registered tool names for case-preserving lookup.
        pub fn with_client_tools(&mut self, tool_names: impl IntoIterator<Item = String>) {
        let mut map = HashMap::new();
        for name in tool_names {
            map.insert(name.to_lowercase(), name);
        }
        self.tool_by_lower = Some(map);
    }

    // Helper to generate a unique tool call ID
    fn generate_tool_call_id() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    /// Register client-registered tools from ToolDefinition slice.
    pub fn with_client_tool_defs(&mut self, tools: &[crate::types::ToolDefinition]) {
        let mut map = HashMap::new();
        for t in tools {
            let lower = t.function.name.to_lowercase();
            map.insert(lower, t.function.name.clone());
        }
        self.tool_by_lower = Some(map);
    }

    /// Strip MCP prefix and restore original client-registered casing when possible.
    fn resolve_tool_name(&self, name: &str) -> String {
        let stripped = crate::bridge::BridgeServer::strip_mcp_tool_prefix(name);
        let lower = stripped.to_lowercase();
        // If client registered this tool (any casing), use their exact casing.
        // Fallback to title-case only for opencode built-ins client didn't register.
        // Also reverse the client→canonical normalization (execute→bash) so a
        // tool call emitted as "bash" maps back to the client's registered name.
        if let Some(ref map) = self.tool_by_lower {
            if let Some(orig) = map.get(&lower) {
                return orig.clone();
            }
            for (k, v) in map.iter() {
                if crate::openai::tools::canonical_tool_name(k).to_lowercase() == lower {
                    return v.clone();
                }
            }
        }
        // Fallback: title-case known opencode built-ins. Applied when:
        // - no client tool defs provided (tool_by_lower is None), OR
        // - client provided identity mapping (e.g., "shell" → "shell"), OR
        // - client provided no mapping for this tool.
        // For tools AionUI actually registers (read, write, edit, glob, grep, execute),
        // keep lowercase. For opencode-specific tools (shell, bash, list, cat), use TitleCase.
        // For GitHub Copilot Chat: map Copilot tool names to AgentGate/opencode names.
        // For AionUI: ExecCommand maps to bash (PowerShell)
        const TITLE_CASE_BUILTINS: &[(&str, &str)] = &[
            ("shell", "Shell"),
            ("read", "Read"),
            ("write", "Write"),
            ("glob", "Glob"),
            ("grep", "Grep"),
            ("edit", "Edit"),
            ("execute", "Execute"),
            ("list", "List"),
            ("patch", "Patch"),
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
        if let Some(orig) = TITLE_CASE_BUILTINS
            .iter()
            .find(|(k, _)| *k == lower)
            .map(|(_, v)| *v)
        {
            return orig.to_string();
        }
        stripped
    }

    // Tries to recover function-call style tool calls from a plain text line.
    // E.g., `Read({"file_path":"x"})`
    fn try_recover_tool_call(&self, line: &str) -> Option<Vec<RunEvent>> {
        let (tool_name_raw, args_json_str) = extract_function_call(line)?;
        let tool_name_lower = tool_name_raw.to_lowercase();

        // Strip known MCP namespace prefixes (agentgate_ / agentgate__) before
        // lookup so agentgate_Glob({...}) / agentgate__Read({...}) recover to
        // canonical client-registered names (see bridge.rs strip_mcp_tool_prefix).
        let stripped_raw = crate::bridge::BridgeServer::strip_mcp_tool_prefix(tool_name_raw);
        let stripped_lower = stripped_raw.to_lowercase();

        let canonical_tool_name = self
            .tool_by_lower
            .as_ref()
            .and_then(|map| {
                // Try raw name first (existing behavior)
                map.get(&tool_name_lower)
                    // Then try de-prefixed name (agentgate_Glob -> Glob)
                    .or_else(|| map.get(&stripped_lower))
            })
            .cloned()
            .or_else(|| {
                // Fallback: built-in or known-prefixed name
                let is_known_prefix = |n: &str| {
                    matches!(
                        n,
                        "read" | "write" | "edit" | "grep" | "glob" | "execute"
                            | "exec_command" | "bash" | "list" | "patch" | "create"
                            | "ls" | "cat" | "find" | "read_file" | "write_file"
                            | "edit_file" | "list_dir" | "terminal"
                    ) || n.starts_with("team_")
                        || n.starts_with("mcp__")
                        || n.starts_with("default_api.")
                };
                if !is_known_prefix(&tool_name_lower) && !is_known_prefix(&stripped_lower) {
                    return None;
                }
                // Canonical casing: client-registered name if any; else preserve
                // stripped-raw casing (agentgate_Glob -> Glob) rather than
                // resolve_tool_name's TITLE_CASE_BUILTINS lowercase.
                match self.tool_by_lower.as_ref() {
                    Some(_) => Some(self.resolve_tool_name(tool_name_raw)),
                    None => Some(stripped_raw),
                }
            })?;

        // Ensure the arguments are valid JSON
        if !args_json_str.starts_with('{') || !args_json_str.ends_with('}') {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(args_json_str).ok()?;

        // It's a valid, registered tool call
        Some(vec![RunEvent::ToolCalls {
            calls: vec![ToolCall {
                id: Self::generate_tool_call_id(),
                r#type: "function".to_string(),
                function: FunctionCall {
                    name: canonical_tool_name,
                    arguments: args_json_str.to_string(),
                },
            }],
        }])
    }


    pub fn parse_line(&mut self, line: &str) -> Vec<RunEvent> {
        if line.len() > MAX_LINE_BYTES {
            return Vec::new();
        }
        let line_normalized = normalize_line_endings(line);
        let trimmed_line = line_normalized.trim_end_matches(['\r', '\n']).trim();
        if trimmed_line.is_empty() || is_tool_trace_marker(trimmed_line) {
            return Vec::new();
        }

        // Try to recover function-call style tool calls (e.g., Read({"file_path":"x"}))
        if let Some(events) = self.try_recover_tool_call(trimmed_line) {
            return events;
        }

        // If recovery failed, but it looks like a leaked tool call, suppress it.
        // ponytail: this suppresses malformed tool-like lines before text emission;
        // only for single line leaks. Multi-line leaks are handled by scrub_tool_trace_text.
        if is_textual_tool_leak_line(trimmed_line) {
            return Vec::new();
        }

        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed_line) {
            return self.parse_json(&value);
        }
        // A line that looks like JSON but failed to parse is corrupt (RS16):
        // skip it instead of forwarding it as assistant text.
        if trimmed_line.starts_with('{') {
            return Vec::new();
        }

        // Plain text fallback (crosses line boundaries).
        if trimmed_line.starts_with('[') && trimmed_line.contains(']') {
            return self.parse_activity(trimmed_line).into_iter().collect();
        }
        // Ollama CLI inline reasoning markers:
        //   Thinking...
        //   <reasoning>
        //   ...done thinking.
        if trimmed_line.starts_with("Thinking...") {
            return self.ensure_reasoning_start(ReasoningKind::Raw);
        }
        if trimmed_line.contains("done thinking") {
            return self.end_reasoning();
        }
        if self.in_reasoning || trimmed_line.starts_with("<think>") || trimmed_line.starts_with("Thinking:") {
            let mut events = self.ensure_reasoning_start(ReasoningKind::Raw);
            events.push(RunEvent::ReasoningDelta {
                block: self.current_block,
                text: format!("{}\n", trimmed_line),
            });
            return events;
        }

        let mut events = self.end_reasoning();
        // Preserve line boundaries for plain-text CLI output (`ollama run`,
        // `gemini generate`, …). Without the trailing newline, consecutive
        // stdout lines would be concatenated into a single run-on paragraph.
        let text = scrub_tool_trace_text(&format!("{}\n", trimmed_line));
        if !text.is_empty() {
            events.push(RunEvent::Text { text });
        }
        events
    }

    fn parse_json(&mut self, value: &serde_json::Value) -> Vec<RunEvent> {
        // Claude stream-json wraps raw API events in `stream_event.event`.
        if value.get("type").and_then(|v| v.as_str()) == Some("stream_event") {
            if let Some(inner) = value.get("event") {
                return self.parse_claude_event(inner);
            }
            return Vec::new();
        }
        self.parse_claude_event(value)
    }

    fn parse_claude_event(&mut self, value: &serde_json::Value) -> Vec<RunEvent> {
        let event_type = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let block = value
            .get("index")
            .or_else(|| value.get("block"))
            .and_then(|v| v.as_u64())
            .unwrap_or(self.current_block as u64) as u32;

        match event_type {
            "content_block_start" => {
                let block_type = value
                    .get("content_block")
                    .and_then(|b| b.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                match block_type {
                    "thinking" => {
                        self.current_block = block;
                        self.in_reasoning = true;
                        self.reasoning_kind = ReasoningKind::Summary;
                        vec![RunEvent::ReasoningStart {
                            block,
                            kind: ReasoningKind::Summary,
                        }]
                    }
                    "redacted_thinking" => {
                        self.current_block = block;
                        self.in_reasoning = false;
                        // Omitted blocks produce start+end only; the pipeline
                        // decides whether to display a marker.
                        vec![
                            RunEvent::ReasoningStart {
                                block,
                                kind: ReasoningKind::Omitted,
                            },
                            RunEvent::ReasoningEnd { block },
                        ]
                    }
                    _ => Vec::new(),
                }
            }
            "content_block_delta" => {
                let delta = match value.get("delta") {
                    Some(d) => d,
                    None => return Vec::new(),
                };
                match delta.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "thinking_delta" => {
                        let text = delta.get("thinking").and_then(|t| t.as_str()).unwrap_or("");
                        if text.is_empty() {
                            return Vec::new();
                        }
                        let text = scrub_tool_trace_text(&normalize_line_endings(text));
                        if text.is_empty() {
                            return Vec::new();
                        }
                        self.current_block = block;
                        let mut events = self.ensure_reasoning_start(ReasoningKind::Summary);
                        events.push(RunEvent::ReasoningDelta { block, text });
                        events
                    }
                    // Signatures/ciphertext are never forwarded (RS-S5).
                    "signature_delta" => Vec::new(),
                    "text_delta" => {
                        let text = delta.get("text").and_then(|t| t.as_str()).unwrap_or("");
                        if text.is_empty() {
                            return Vec::new();
                        }
                        let text = scrub_tool_trace_text(&normalize_line_endings(text));
                        if text.is_empty() {
                            return Vec::new();
                        }
                        let mut events = self.end_reasoning();
                        events.push(RunEvent::Text { text });
                        events
                    }
                    _ => Vec::new(),
                }
            }
            "content_block_stop" => {
                if self.in_reasoning && self.current_block == block {
                    self.end_reasoning()
                } else {
                    Vec::new()
                }
            }
            "message_start" | "message_delta" | "message_stop" | "ping" | "init" | "step_start" | "deactivated" => Vec::new(),

            // Gemini: a `thought` carries reasoning text.
            "thought" => {
                let text = value
                    .get("thought")
                    .and_then(|t| t.as_str())
                    .or_else(|| value.get("text").and_then(|t| t.as_str()))
                    .or_else(|| value.get("content").and_then(|t| t.as_str()))
                    .unwrap_or("");
                if text.is_empty() {
                    return Vec::new();
                }
                let text = scrub_tool_trace_text(&normalize_line_endings(text));
                if text.is_empty() {
                    return Vec::new();
                }
                self.current_block = block;
                let mut events = self.ensure_reasoning_start(ReasoningKind::Raw);
                events.push(RunEvent::ReasoningDelta { block, text });
                events
            }
            // Gemini: a `message` carries assistant text.
            "message" => {
                let text = value
                    .get("content")
                    .and_then(|t| t.as_str())
                    .or_else(|| value.get("text").and_then(|t| t.as_str()))
                    .or_else(|| value.get("delta").and_then(|t| t.as_str()))
                    .unwrap_or("");
                if text.is_empty() {
                    return Vec::new();
                }
                let text = scrub_tool_trace_text(&normalize_line_endings(text));
                if text.is_empty() {
                    return Vec::new();
                }
                let mut events = self.end_reasoning();
                events.push(RunEvent::Text { text });
                events
            }
            // OpenCode/flint: `{"type":"text","part":{"type":"text","text":"..."}}`.
            // Also: `{"type":"text","delta":"..."}` (Claude-style).
            "text" => {
                let text = value
                    .get("part")
                    .and_then(|p| p.get("text"))
                    .and_then(|t| t.as_str())
                    .or_else(|| value.get("text").and_then(|t| t.as_str()))
                    .or_else(|| value.get("delta").and_then(|t| t.as_str()))
                    .or_else(|| value.get("content").and_then(|t| t.as_str()))
                    .unwrap_or("");
                if text.is_empty() {
                    return Vec::new();
                }
                // Recover textual function calls embedded in the text part
                // (e.g. agentgate_Glob({...})) into structured ToolCalls
                // instead of dropping/leaking them as assistant text.
                // Scrub runs on the remaining prose at flush time only.
                let normalized = normalize_line_endings(text);
                let mut events = self.end_reasoning();
                let mut text_buf: Vec<String> = Vec::new();
                let raw_lines: Vec<&str> = normalized.lines().collect();
                let mut idx = 0usize;
                while idx < raw_lines.len() {
                    let line = raw_lines[idx];
                    // Bracket-style multi-line tool call leaked as text:
                    // "[Edit]\n{...}\n,{...reason...}" — accumulate the JSON
                    // payload (brace-balanced) and recover it as a structured
                    // ToolCall via the single-line recovery path.
                    if let Some((bname, first_rest)) = bracket_tool_call_start(line) {
                        let mut args_buf = String::new();
                        let mut started = false;
                        if let Some(rest) = &first_rest {
                            args_buf.push_str(rest);
                            started = true;
                        }
                        let mut depth = if args_buf.is_empty() { 0 } else { json_brace_delta(args_buf.trim()) };
                        if depth < 0 { depth = 0; }
                        let mut j = idx + 1;
                        while j < raw_lines.len() && (depth > 0 || !started) {
                            let lt = raw_lines[j].trim();
                            if !started && !lt.starts_with('{') {
                                break; // payload must begin with a JSON object line
                            }
                            started = true;
                            if !args_buf.is_empty() {
                                args_buf.push('\n');
                            }
                            args_buf.push_str(raw_lines[j]);
                            depth += json_brace_delta(lt);
                            if depth < 0 { depth = 0; }
                            j += 1;
                        }
                        let trailer = j < raw_lines.len() && raw_lines[j].trim().starts_with(",{");
                        let recovered = if args_buf.trim().starts_with('{') {
                            serde_json::from_str::<serde_json::Value>(&args_buf).ok().and_then(|v| {
                                self.try_recover_tool_call(&format!("{}({})", bname, v.to_string()))
                            })
                        } else {
                            None
                        };
                        if let Some(recovered) = recovered {
                            if !text_buf.is_empty() {
                                let cleaned = scrub_tool_trace_text(&text_buf.join("\n"));
                                text_buf.clear();
                                if !cleaned.trim().is_empty() {
                                    events.push(RunEvent::Text { text: cleaned });
                                }
                            }
                            events.extend(recovered);
                            idx = j + if trailer { 1 } else { 0 };
                            continue;
                        }
                        // Not recoverable (unknown tool / bad JSON): fall
                        // through to ordinary line handling; the scrub
                        // backstop strips bracket blocks at flush time.
                    }
                    if let Some(recovered) = self.try_recover_tool_call(line.trim()) {
                        if !text_buf.is_empty() {
                            let cleaned = scrub_tool_trace_text(&text_buf.join("\n"));
                            text_buf.clear();
                            if !cleaned.trim().is_empty() {
                                events.push(RunEvent::Text { text: cleaned });
                            }
                        }
                        events.extend(recovered);
                    } else {
                        text_buf.push(line.to_string());
                    }
                    idx += 1;
                }
                if !text_buf.is_empty() {
                    let cleaned = scrub_tool_trace_text(&text_buf.join("\n"));
                    if !cleaned.trim().is_empty() {
                        events.push(RunEvent::Text { text: cleaned });
                    }
                }
                events
            }
            // OpenCode/flint: `{"type":"reasoning","part":{"type":"reasoning","text":"..."}}`.
            "reasoning" => {
                let text = value
                    .get("part")
                    .and_then(|p| p.get("text"))
                    .and_then(|t| t.as_str())
                    .or_else(|| value.get("text").and_then(|t| t.as_str()))
                    .or_else(|| value.get("content").and_then(|t| t.as_str()))
                    .or_else(|| value.get("delta").and_then(|d| d.as_str()))
                    .unwrap_or("");
                if text.is_empty() {
                    return Vec::new();
                }
                let text = scrub_tool_trace_text(&normalize_line_endings(text));
                if text.is_empty() {
                    return Vec::new();
                }
                self.current_block = block;
                let mut events = self.ensure_reasoning_start(ReasoningKind::Summary);
                events.push(RunEvent::ReasoningDelta { block, text });
                events
            }
            // emits `{"type":"error","error":{"type":"provider.free-limit",
            // "message":"...","status":429}}`.
            "error" => {
                let (message, code) = match value.get("error") {
                    Some(serde_json::Value::Object(obj)) => {
                        let message = obj
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("unknown error")
                            .to_string();
                        let code = obj
                            .get("type")
                            .and_then(|c| c.as_str())
                            .map(|s| s.to_string())
                            .or_else(|| {
                                obj.get("status").and_then(|c| {
                                    c.as_str()
                                        .map(|s| s.to_string())
                                        .or_else(|| c.as_u64().map(|n| n.to_string()))
                                })
                            });
                        (message, code)
                    }
                    Some(serde_json::Value::String(message)) => {
                        let code = value
                            .get("code")
                            .and_then(|c| c.as_str())
                            .map(|s| s.to_string());
                        (message.clone(), code)
                    }
                    _ => {
                        let message = value
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("unknown error")
                            .to_string();
                        let code = value
                            .get("code")
                            .and_then(|c| c.as_str())
                            .map(|s| s.to_string());
                        (message, code)
                    }
                };
                vec![RunEvent::Error { message, code }]
            }
            // Legacy / simplified event shapes used by tests and other CLIs.
            "thinking" => {
                let text = value
                    .get("delta")
                    .and_then(|d| d.as_str())
                    .or_else(|| value.get("text").and_then(|d| d.as_str()))
                    .or_else(|| {
                        value
                            .get("part")
                            .and_then(|p| p.get("text"))
                            .and_then(|t| t.as_str())
                    })
                    .unwrap_or("");
                if text.is_empty() {
                    // Empty thinking payload = omitted block.
                    self.in_reasoning = false;
                    return vec![
                        RunEvent::ReasoningStart {
                            block,
                            kind: ReasoningKind::Omitted,
                        },
                        RunEvent::ReasoningEnd { block },
                    ];
                }
                self.current_block = block;
                let mut events = self.ensure_reasoning_start(ReasoningKind::Raw);
                events.push(RunEvent::ReasoningDelta {
                    block,
                    text: normalize_line_endings(text),
                });
                events
            }
            "thinking_end" | "reasoning_end" | "redacted_thinking" => self.end_reasoning(),
            "content" => {
                let text = value
                    .get("delta")
                    .and_then(|d| d.as_str())
                    .or_else(|| value.get("text").and_then(|d| d.as_str()))
                    .or_else(|| {
                        value
                            .get("part")
                            .and_then(|p| p.get("text"))
                            .and_then(|t| t.as_str())
                    })
                    .unwrap_or("");
                if text.is_empty() {
                    return Vec::new();
                }
                let text = scrub_tool_trace_text(&normalize_line_endings(text));
                if text.is_empty() {
                    return Vec::new();
                }
                let mut events = self.end_reasoning();
                events.push(RunEvent::Text { text });
                events
            }
            "tool_calls" | "tool" | "tool_use" => {
                // OpenCode style: {"type":"tool_use","part":{"type":"tool","id":"...","tool":"shell","state":{"input":{...}}}}
                let opencode_call = value.get("part").and_then(|p| {
                    let tool_name = p.get("tool").and_then(|t| t.as_str())?;
                    let id = p.get("id").and_then(|i| i.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string()).unwrap_or_else(|| crate::openai::TOOL_CALL_ID_GENERATOR.lock().unwrap_or_else(|e| e.into_inner()).generate());
                    let input = p.get("state").and_then(|s| s.get("input")).cloned().unwrap_or(serde_json::json!({}));
                    let arguments = serde_json::to_string(&input).unwrap_or_default();
                    Some(super::event::ToolCall {
                        id,
                        r#type: "function".to_string(),
                        function: super::event::FunctionCall {
                            name: self.resolve_tool_name(tool_name),
                            arguments,
                        },
                    })
                });

                let tool_calls: Vec<super::event::ToolCall> = if let Some(tc) = opencode_call {
                    vec![tc]
                } else {
                    let calls = value
                        .get("calls")
                        .and_then(|c| c.as_array())
                        .map(|arr| arr.as_slice())
                        .or_else(|| value.get("tool_calls").and_then(|c| c.as_array()).map(|a| a.as_slice()))
                        .unwrap_or(&[]);
                    calls
                        .iter()
                        .filter_map(|c| {
                            Some(super::event::ToolCall {
                                id: c.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string()).unwrap_or_else(|| crate::openai::TOOL_CALL_ID_GENERATOR.lock().unwrap_or_else(|e| e.into_inner()).generate()),
                                r#type: c
                                    .get("type")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("function")
                                    .to_string(),
                                function: super::event::FunctionCall {
                                    name: self.resolve_tool_name(
                                        c.get("function")?.get("name")?.as_str()?,
                                    ),
                                    arguments: c
                                        .get("function")?
                                        .get("arguments")
                                        .map(|a| {
                                            a.as_str()
                                                .map(|s| s.to_string())
                                                .unwrap_or_else(|| a.to_string())
                                        })
                                        .unwrap_or_default(),
                                },
                            })
                        })
                        .collect()
                };
                if tool_calls.is_empty() {
                    Vec::new()
                } else {
                    let mut events = Vec::new();
                    for c in &tool_calls {
                        let line = crate::reasoning::tool_view::format_tool_view_step(
                            &c.function.name,
                            &c.function.arguments,
                        );
                        events.push(RunEvent::Activity {
                            kind: ActivityKind::ToolRequested,
                            label: line,
                        });
                    }
                    events.push(RunEvent::ToolCalls { calls: tool_calls });
                    events
                }
            }
            "activity" => {
                let kind = match value.get("kind").and_then(|v| v.as_str()).unwrap_or("") {
                    "starting" => ActivityKind::Starting,
                    "thinking" => ActivityKind::Thinking,
                    "tool_requested" => ActivityKind::ToolRequested,
                    "waiting_client" => ActivityKind::WaitingClient,
                    "writing" => ActivityKind::Writing,
                    _ => ActivityKind::Thinking,
                };
                value
                    .get("label")
                    .and_then(|v| v.as_str())
                    .map(|label| {
                        vec![RunEvent::Activity {
                            kind,
                            label: label.to_string(),
                        }]
                    })
                    .unwrap_or_default()
            }
            "usage" | "step_finish" => {
                let usage = value.get("usage").unwrap_or(value);
                let tokens = usage.get("tokens").unwrap_or(usage);
                let prompt = tokens
                    .get("prompt_tokens")
                    .or_else(|| tokens.get("input"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let completion = tokens
                    .get("completion_tokens")
                    .or_else(|| tokens.get("output"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if prompt == 0 && completion == 0 {
                    return Vec::new();
                }
                vec![RunEvent::Usage {
                    prompt_tokens: prompt as u32,
                    completion_tokens: completion as u32,
                    total_tokens: (prompt + completion) as u32,
                }]
            }
            "done" | "finish" | "result" => {
                let mut events = self.end_reasoning();
                if !self.done {
                    self.done = true;
                    events.push(RunEvent::Done {
                        reason: FinishReason::Stop,
                    });
                }
                events
            }
            _ => Vec::new(),
        }
    }

    fn ensure_reasoning_start(&mut self, kind: ReasoningKind) -> Vec<RunEvent> {
        if self.in_reasoning {
            return Vec::new();
        }
        self.in_reasoning = true;
        self.reasoning_kind = kind;
        vec![RunEvent::ReasoningStart {
            block: self.current_block,
            kind,
        }]
    }

    fn end_reasoning(&mut self) -> Vec<RunEvent> {
        if self.in_reasoning {
            self.in_reasoning = false;
            let block = self.current_block;
            self.current_block = self.current_block.wrapping_add(1);
            vec![RunEvent::ReasoningEnd { block }]
        } else {
            Vec::new()
        }
    }

    fn parse_activity(&mut self, line: &str) -> Option<RunEvent> {
        let lower = line.to_ascii_lowercase();
        if lower.contains("thinking") {
            Some(RunEvent::Activity {
                kind: ActivityKind::Thinking,
                label: "thinking".to_string(),
            })
        } else if lower.contains("tool") {
            Some(RunEvent::Activity {
                kind: ActivityKind::ToolRequested,
                label: "tool".to_string(),
            })
        } else if lower.contains("waiting") {
            Some(RunEvent::Activity {
                kind: ActivityKind::WaitingClient,
                label: "waiting".to_string(),
            })
        } else {
            None
        }
    }

    pub fn finish(&mut self) -> Vec<RunEvent> {
        let mut events = self.end_reasoning();
        if !self.done {
            self.done = true;
            events.push(RunEvent::Done {
                reason: FinishReason::Stop,
            });
        }
        events
    }
}

impl Default for ReasoningParser {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_thinking_delta_sequence() {
        let mut p = ReasoningParser::new();
        let start = p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}}"#);
        assert!(matches!(start[0], RunEvent::ReasoningStart { kind: ReasoningKind::Summary, .. }));
        let d = p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}}"#);
        assert!(matches!(d[0], RunEvent::ReasoningDelta { .. }));
        let sig = p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"secret"}}}"#);
        assert!(sig.is_empty());
        let stop = p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0}}"#);
        assert!(matches!(stop[0], RunEvent::ReasoningEnd { .. }));
        let text = p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}}"#);
        assert!(matches!(text[0], RunEvent::Text { .. }));
    }

    #[test]
    fn redacted_thinking_is_omitted_without_content() {
        let mut p = ReasoningParser::new();
        let out = p.parse_line(r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking"}}}"#);
        assert!(matches!(out[0], RunEvent::ReasoningStart { kind: ReasoningKind::Omitted, .. }));
        assert!(matches!(out[1], RunEvent::ReasoningEnd { .. }));
    }

    #[test]
    fn crlf_and_malformed_lines() {
        let mut p = ReasoningParser::new();
        let out = p.parse_line("{\"type\":\"text\",\"delta\":\"hi\"}\r\n");
        assert!(matches!(out[0], RunEvent::Text { .. }));
        assert!(p.parse_line("{not json").is_empty());
    }

    #[test]
    fn ollama_thinking_block_is_split_from_answer() {
        let mut p = ReasoningParser::new();
        assert!(matches!(
            p.parse_line("Thinking...")[0],
            RunEvent::ReasoningStart { .. }
        ));
        assert!(matches!(
            p.parse_line("let me think")[0],
            RunEvent::ReasoningDelta { .. }
        ));
        assert!(matches!(
            p.parse_line("...done thinking.")[0],
            RunEvent::ReasoningEnd { .. }
        ));
        let answer = p.parse_line("Rust aman.");
        assert!(matches!(answer[0], RunEvent::Text { .. }));
    }

    #[test]
    fn oversized_line_is_dropped() {
        let mut p = ReasoningParser::new();
        let line = "x".repeat(MAX_LINE_BYTES + 1);
        assert!(p.parse_line(&line).is_empty());
    }

    #[test]
    fn opencode_error_object_is_surfaced() {
        let mut p = ReasoningParser::new();
        let out = p.parse_line(
            r#"{"type":"error","timestamp":1,"error":{"type":"provider.free-limit","message":"Free usage limit reached.","status":429}}"#,
        );
        assert_eq!(out.len(), 1);
        match &out[0] {
            RunEvent::Error { message, code } => {
                assert_eq!(message, "Free usage limit reached.");
                assert_eq!(code.as_deref(), Some("provider.free-limit"));
            }
            other => panic!("expected RunEvent::Error, got {other:?}"),
        }
    }

    #[test]
    fn opencode_text_part_is_forwarded() {
        let mut p = ReasoningParser::new();
        let out = p.parse_line(
            r#"{"type":"text","timestamp":1,"part":{"type":"text","text":"Hello!"}}"#,
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], RunEvent::Text { text } if text == "Hello!"));
    }

    #[test]
    fn multi_tool_calls_grouped_in_single_reasoning_block() {
        let mut p = ReasoningParser::new();
        // Multiple tool calls in a single batch (simulating parallel shell + glob)
        let out = p.parse_line(
            r#"{"type":"tool_calls","timestamp":1,"calls":[
                {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"cmd\":\"ls\"}"}},
                {"id":"call_2","type":"function","function":{"name":"glob","arguments":"{\"pattern\":\"**/*.rs\"}"}}
            ]}"#,
        );
        // Should produce Activity view steps + ToolCalls.
        // First events should be Activity with tool view steps
        let activities: Vec<&RunEvent> = out.iter().filter(|e| matches!(e, RunEvent::Activity { .. })).collect();
        assert!(activities.len() >= 2, "expected at least 2 Activity, got {}", activities.len());

        // Last event should be ToolCalls
        assert!(matches!(&out[out.len() - 1], RunEvent::ToolCalls { .. }));

        // No ReasoningEnd between tool calls (grouping preserved)
        assert!(!out.iter().any(|e| matches!(e, RunEvent::ReasoningEnd { .. })));
    }

    #[test]
    fn repeated_tool_call_batches_share_reasoning_block() {
        let mut p = ReasoningParser::new();
        // First batch of tool calls
        let out1 = p.parse_line(
            r#"{"type":"tool_calls","timestamp":1,"calls":[
                {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"cmd\":\"ls\"}"}}
            ]}"#,
        );
        assert!(out1.iter().any(|e| matches!(e, RunEvent::Activity { .. })), "first batch should emit Activity");

        // Second batch should NOT start a new reasoning block (no ReasoningStart)
        let out2 = p.parse_line(
            r#"{"type":"tool_calls","timestamp":2,"calls":[
                {"id":"call_2","type":"function","function":{"name":"glob","arguments":"{\"pattern\":\"**/*.rs\"}"}}
            ]}"#,
        );
        // First event of second batch should NOT be ReasoningStart
        assert!(!out2.iter().any(|e| matches!(e, RunEvent::ReasoningStart { .. })),
            "second batch should not start new reasoning block");
        // Should contain Activity for the new tool view step
        assert!(out2.iter().any(|e| matches!(e, RunEvent::Activity { .. })),
            "second batch should emit Activity");
    }

    #[test]
    fn resolve_tool_name_title_case_fallback() {
        let mut p = ReasoningParser::new();
        // Simulate AionUI sending lowercase tool names in request.tools
        p.with_client_tools(vec!["shell".to_string(), "read".to_string(), "glob".to_string()]);

        // With identity mapping (client sent "shell"), fallback to LOWERCASE for opencode built-ins
        // (to match AionUI registry convention)
        let result = p.resolve_tool_name("shell");
        assert_eq!(result, "shell", "identity mapping should fall through to lowercase for opencode built-ins");

        let result = p.resolve_tool_name("read");
        assert_eq!(result, "read", "identity mapping should fall through to lowercase for opencode built-ins");

        let result = p.resolve_tool_name("glob");
        assert_eq!(result, "glob", "identity mapping should fall through to lowercase for opencode built-ins");

        // Non-lowercase opencode built-in — no match, return as-is
        let result = p.resolve_tool_name("custom_tool");
        assert_eq!(result, "custom_tool");
    }

    #[test]
    fn resolve_tool_name_preserves_non_identity_casing() {
        let mut p = ReasoningParser::new();
        // Simulate client registering with different casing than what model emits
        p.with_client_tools(vec!["Shell".to_string(), "Read".to_string()]);

        // Client registered "Shell" but model emits "shell" → use client casing
        let result = p.resolve_tool_name("shell");
        assert_eq!(result, "Shell", "non-identity mapping should preserve client casing");

        let result = p.resolve_tool_name("read");
        assert_eq!(result, "Read", "non-identity mapping should preserve client casing");
    }

    #[test]
    fn tool_trace_markers_are_scrubbed_from_text() {
        let mut p = ReasoningParser::new();
        // Raw line marker (no assistant prefix) should be dropped
        assert!(p.parse_line("[tool_call id=call-1 name=Read]").is_empty());
        assert!(p.parse_line(r#"{"file_path":"C:\\tmp\\a.txt"}"#).is_empty() || !p.parse_line(r#"{"file_path":"C:\\tmp\\a.txt"}"#).iter().any(|e| matches!(e, RunEvent::Text { text } if text.contains("tool_call"))));
        // Assistant-prefixed marker
        let mut p2 = ReasoningParser::new();
        assert!(p2.parse_line("[assistant tool_call id=call-1 name=Read]").is_empty());
        assert!(p2.parse_line("[tool result id=call-1 name=Read]").is_empty());
        // Markers embedded in JSON text event should be scrubbed
        let mut p3 = ReasoningParser::new();
        let leaked = "before\n[tool_call id=call-1 name=Read]\n{\"file_path\":\"x\"}\n[tool result id=call-1 name=Read]\nok\nNow let me check the file.";
        let line = format!("{{\"type\":\"text\",\"part\":{{\"type\":\"text\",\"text\":{}}}}}", serde_json::to_string(leaked).unwrap());
        let out = p3.parse_line(&line);
        let combined: String = out.iter().filter_map(|e| match e { RunEvent::Text { text } => Some(text.as_str()), _ => None }).collect();
        assert!(!combined.contains("[tool_call"), "leaked tool_call marker: {combined}");
        assert!(!combined.contains("[tool result"), "leaked tool result marker: {combined}");
        assert!(combined.contains("Now let me check the file."), "lost prose: {combined}");
    }

    #[test]
    fn try_recover_tool_call_agentgate_prefix() {
        let mut p = ReasoningParser::new();
        // agentgate_Glob should resolve to canonical Glob tool
        let out = p.parse_line(r#"agentgate_Glob({"pattern":"/x"})"#);
        assert!(out.iter().any(|e| matches!(e, RunEvent::ToolCalls { .. })));
        let tool_event = out.iter().find_map(|e| match e { RunEvent::ToolCalls { calls, .. } => calls.first(), _ => None });
        assert!(tool_event.is_some());
        assert_eq!(tool_event.unwrap().function.name, "Glob");

        // agentgate__Read should resolve to canonical Read tool
        let out2 = p.parse_line(r#"agentgate__Read({"/tmp/file":1})"#);
        assert!(out2.iter().any(|e| matches!(e, RunEvent::ToolCalls { .. })));
        let tool_event2 = out2.iter().find_map(|e| match e { RunEvent::ToolCalls { calls, .. } => calls.first(), _ => None });
        assert!(tool_event2.is_some());
        assert_eq!(tool_event2.unwrap().function.name, "Read");

        // agentgate_foo (unknown) should NOT recover (stays as text)
        let out3 = p.parse_line(r#"agentgate_foo({"x":1})"#);
        // Should NOT produce ToolCalls, should be Text event
        assert!(!out3.iter().any(|e| matches!(e, RunEvent::ToolCalls { .. })));

        // unknown foo_bar({...}) should remain text
        let out4 = p.parse_line(r#"foo_bar({"x":1})"#);
        assert!(!out4.iter().any(|e| matches!(e, RunEvent::ToolCalls { .. })));
    }

    #[test]
    fn try_recover_tool_call_agentgate_known_tool() {
        let mut p = ReasoningParser::new();
        // agentgate_Glob with Glob registered -> one ToolCalls, NO Text event
        p.with_client_tools(vec!["Glob".to_string()]);
        let out = p.parse_line(r#"agentgate_Glob({"pattern":"**/*.rs"})"#);
        assert!(matches!(&out[0], RunEvent::ToolCalls { .. }), "expected ToolCalls, got {:?}", out);

        // agentgate__Read with Read registered -> resolves to Read
        p.with_client_tools(vec!["Read".to_string()]);
        let out2 = p.parse_line(r#"agentgate__Read({"path":"x"})"#);
        assert!(matches!(&out2[0], RunEvent::ToolCalls { .. }), "expected ToolCalls, got {:?}", out2);
        let tc = &out2[0];
        if let RunEvent::ToolCalls { calls } = tc {
            assert_eq!(calls[0].function.name, "Read");
        }
    }

    #[test]
    fn opencode_json_text_part_recovers_agentgate_tool_call() {
        let mut p = ReasoningParser::new();
        p.with_client_tools(vec!["Glob".to_string()]);
        let leaked = "checking files\nagentgate_Glob({\"pattern\":\"/market.kt\"})\nagentgate_Glob({\"pattern\":\"/transaction.xml\"})";
        let line = format!("{{\"type\":\"text\",\"part\":{{\"type\":\"text\",\"text\":{}}}}}", serde_json::to_string(leaked).unwrap());
        let out = p.parse_line(&line);
        let calls: Vec<_> = out.iter().filter_map(|e| match e { RunEvent::ToolCalls { calls } => Some(calls.clone()), _ => None }).flatten().collect();
        assert_eq!(calls.len(), 2, "both textual calls recovered: {out:?}");
        assert!(calls.iter().all(|c| c.function.name == "Glob"));
        let text: String = out.iter().filter_map(|e| match e { RunEvent::Text { text } => Some(text.as_str()), _ => None }).collect();
        assert!(text.contains("checking files"), "prose preserved: {text}");
        assert!(!text.contains("agentgate_Glob"), "raw call must not leak as text: {text}");
    }

    #[test]
    fn opencode_json_text_part_recovers_bracket_edit_call() {
        let mut p = ReasoningParser::new();
        p.with_client_tools(vec!["Edit".to_string()]);
        let leaked = "[Edit]\n{\"file_path\":\"a.ts\",\"content\":\"x\"}\n,{\"reason\":\"why\"}";
        let line = format!("{{\"type\":\"text\",\"part\":{{\"type\":\"text\",\"text\":{}}}}}", serde_json::to_string(leaked).unwrap());
        let out = p.parse_line(&line);
        let calls: Vec<_> = out.iter().filter_map(|e| match e { RunEvent::ToolCalls { calls } => Some(calls.clone()), _ => None }).flatten().collect();
        assert_eq!(calls.len(), 1, "bracket call recovered: {out:?}");
        assert_eq!(calls[0].function.name, "Edit");
        assert!(calls[0].function.arguments.contains("a.ts"));
        let text: String = out.iter().filter_map(|e| match e { RunEvent::Text { text } => Some(text.as_str()), _ => None }).collect();
        assert!(!text.contains("[Edit]") && !text.contains("file_path"), "raw bracket call must not leak: {text}");
    }

    #[test]
    fn scrub_strips_bracket_tool_block_but_keeps_prose() {
        let cleaned = scrub_tool_trace_text("[Edit]\n{\"file_path\":\"a.ts\"}\n,{\"reason\":\"r\"}\nhello world");
        assert_eq!(cleaned.trim(), "hello world");
    }

    #[test]
    fn agentgate_leak_text_is_suppressed() {
        let mut p = ReasoningParser::new();
        // With malformed JSON args, should NOT emit as Text (defense-in-depth)
        let out = p.parse_line(r#"agentgate_Glob({invalid json"#);
        // Should be empty (dropped) or not produce Text with tool name
        for event in &out {
            if let RunEvent::Text { text } = event {
                assert!(!text.contains("agentgate_Glob"), "leak in text: {text}");
            }
        }

        // Valid args should produce ToolCalls
        let out2 = p.parse_line(r#"agentgate_Glob({"pattern":"/x"})"#);
        assert!(out2.iter().any(|e| matches!(e, RunEvent::ToolCalls { .. })));
    }
}




