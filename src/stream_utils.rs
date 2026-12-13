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
    StreamPrefix::Meaningful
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
}
