use std::{sync::LazyLock, time::Duration};

static UPSTREAM_FAILURE_LOGS: LazyLock<moka::future::Cache<(&'static str, String), ()>> = LazyLock::new(|| {
    moka::future::Cache::builder().max_capacity(4096).time_to_live(Duration::from_secs(30)).build()
});

pub async fn log_upstream_failure(protocol: &'static str, upstream_id: &str, log: impl FnOnce()) {
    UPSTREAM_FAILURE_LOGS.get_with((protocol, upstream_id.to_string()), async move { log() }).await;
}

pub fn sanitize_log_entry(input: &str) -> String {
    let mut sanitized = String::with_capacity(input.len());

    for c in input.chars() {
        if c != '\n'
            && c != '\r'
            && c != '\t'
            && !c.is_control()
        {
            sanitized.push(c);
        }
    }

    sanitized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_upstream_failures_share_a_log_entry() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let id = uuid::Uuid::new_v4().to_string();
        let count = AtomicUsize::new(0);
        let log = || {
            count.fetch_add(1, Ordering::Relaxed);
        };
        tokio::join!(
            log_upstream_failure("proxy", &id, log),
            log_upstream_failure("proxy", &id, log),
            log_upstream_failure("fastcgi", &id, log),
        );
        assert_eq!(count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn preserves_normal_text() {
        assert_eq!(sanitize_log_entry("hello world"), "hello world");
    }

    #[test]
    fn removes_newline() {
        assert_eq!(sanitize_log_entry("line1\nline2"), "line1line2");
    }

    #[test]
    fn removes_carriage_return() {
        assert_eq!(sanitize_log_entry("line1\rline2"), "line1line2");
    }

    #[test]
    fn removes_crlf() {
        assert_eq!(sanitize_log_entry("line1\r\nline2"), "line1line2");
    }

    #[test]
    fn removes_control_characters() {
        assert_eq!(sanitize_log_entry("abc\x00\x01\x07\x1bdef"), "abcdef");
    }

    #[test]
    fn preserves_unicode() {
        assert_eq!(sanitize_log_entry("héllo wörld 日本語"), "héllo wörld 日本語");
    }

    #[test]
    fn handles_empty_string() {
        assert_eq!(sanitize_log_entry(""), "");
    }

    #[test]
    fn removes_tab() {
        assert_eq!(sanitize_log_entry("col1\tcol2"), "col1col2");
    }

    #[test]
    fn handles_only_control_characters() {
        assert_eq!(sanitize_log_entry("\n\r\x00\x1b"), "");
    }

    #[test]
    fn prevents_log_injection() {
        let malicious = "normal log\nINFO fake log entry";
        assert_eq!(sanitize_log_entry(malicious), "normal logINFO fake log entry");
    }
}
