use futures::stream::{self, StreamExt};
use std::time::Duration;
use tokio::time::timeout;

#[derive(Debug, PartialEq, Eq)]
pub enum StreamPrefix {
    QuotaError,
    Meaningful,
    KeepaliveOnly,
}

pub fn classify_stream_prefix(data: &[u8]) -> StreamPrefix {
    let s = String::from_utf8_lossy(data);
    // Check using standard quota check logic if possible, or string matches
    let lower = s.to_lowercase();
    if crate::service::is_quota_error(&s) || lower.contains("free usage limit") || lower.contains("quota") || lower.contains("provider_error") {
        return StreamPrefix::QuotaError;
    }
    if s.trim().is_empty() || s.trim().starts_with(':') {
        return StreamPrefix::KeepaliveOnly;
    }
    // Early role chunk (`{"delta":{"role":"assistant"}}`) is emitted before
    // the provider produces anything. Treating it as meaningful committed
    // the master to a stream whose first real event was a quota error,
    // leaking the error to the client. Keep buffering until real content,
    // a tool call, or an error arrives.
    if is_role_only_chunk(&lower) {
        return StreamPrefix::KeepaliveOnly;
    }
    StreamPrefix::Meaningful
}

/// True when the buffered prefix contains only an assistant role delta (and
/// SSE framing), with no content/tool/reasoning payload yet.
fn is_role_only_chunk(lower: &str) -> bool {
    if !lower.contains("\"role\":\"assistant\"") && !lower.contains("\"role\": \"assistant\"") {
        return false;
    }
    // Any payload marker means real content has started.
    if lower.contains("\"tool_calls\"") || lower.contains("\"reasoning_content\"") {
        return false;
    }
    // `"content":"x"` with a non-empty value (the role chunk carries no
    // content key, or an empty one).
    for pat in ["\"content\":\"", "\"content\": \""] {
        let mut rest = lower;
        while let Some(pos) = rest.find(pat) {
            let after = &rest[pos + pat.len()..];
            if !after.starts_with('"') && !after.is_empty() {
                return false;
            }
            rest = &rest[pos + pat.len()..];
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_stream_prefix() {
        assert_eq!(classify_stream_prefix(b"Free usage limit reached"), StreamPrefix::QuotaError);
        assert_eq!(classify_stream_prefix(b"provider_error: quota exceeded"), StreamPrefix::QuotaError);
        assert_eq!(classify_stream_prefix(b": ping"), StreamPrefix::KeepaliveOnly);
        assert_eq!(classify_stream_prefix(b": "), StreamPrefix::KeepaliveOnly);
        assert_eq!(classify_stream_prefix(b"Hello world"), StreamPrefix::Meaningful);
        assert_eq!(classify_stream_prefix(b"{\"type\":\"tool_calls\"}"), StreamPrefix::Meaningful);
    }

    #[test]
    fn role_only_chunk_is_keepalive_not_meaningful() {
        // Early role chunk emitted before any provider output: the master
        // pre-commit buffer must keep waiting so a following quota error
        // chunk is still classified (and rejected) instead of leaking.
        let role = b"data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n";
        assert_eq!(classify_stream_prefix(role), StreamPrefix::KeepaliveOnly);
        // Role chunk followed by the quota error in the same buffer: quota wins.
        let mut both = role.to_vec();
        both.extend_from_slice(b"data: {\"error\":{\"message\":\"model 'x' is quota-disabled and no healthy alternative available\"}}\n\n");
        assert_eq!(classify_stream_prefix(&both), StreamPrefix::QuotaError);
        // Role chunk followed by real content: meaningful.
        let mut content = role.to_vec();
        content.extend_from_slice(b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n");
        assert_eq!(classify_stream_prefix(&content), StreamPrefix::Meaningful);
        // Tool-call delta after role chunk: meaningful.
        let mut tool = role.to_vec();
        tool.extend_from_slice(b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\"}]}}]}\n\n");
        assert_eq!(classify_stream_prefix(&tool), StreamPrefix::Meaningful);
    }
}
