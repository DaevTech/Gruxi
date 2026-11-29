use std::sync::OnceLock;

use dashmap::DashMap;
use tokio::time::Instant;

// Login rate limiter: tracks failed login attempts per username
const MAX_FAILED_ATTEMPTS: usize = 5;
const RATE_LIMIT_WINDOW_SECS: u64 = 60;

pub struct LoginRateLimiter {
    attempts: DashMap<String, Vec<Instant>>,
}

impl LoginRateLimiter {
    fn new() -> Self {
        Self { attempts: DashMap::new() }
    }

    // Check if a username is currently rate-limited. Returns seconds remaining if limited.
    pub async fn is_rate_limited(&self, username: &str) -> Option<u64> {
        let window = std::time::Duration::from_secs(RATE_LIMIT_WINDOW_SECS);

        if let Some(mut timestamps) = self.attempts.get_mut(username) {
            let now = Instant::now();
            // Remove attempts outside the window
            timestamps.retain(|t| now.duration_since(*t) < window);

            if timestamps.len() >= MAX_FAILED_ATTEMPTS {
                // Find the oldest attempt in the window to calculate retry-after
                if let Some(oldest) = timestamps.first() {
                    let elapsed = now.duration_since(*oldest);
                    let remaining = RATE_LIMIT_WINDOW_SECS.saturating_sub(elapsed.as_secs());
                    return Some(remaining.max(1));
                }
            }
        }

        None
    }

    // Record a failed login attempt for a username.
    pub async fn record_failed_attempt(&self, username: &str) {
        let mut entry = self.attempts.entry(username.to_string()).or_insert_with(Vec::new);
        entry.push(Instant::now());
    }

    // Clear failed attempts on successful login.
    pub async fn clear_attempts(&self, username: &str) {
        self.attempts.remove(username);
    }
}

static LOGIN_RATE_LIMITER: OnceLock<LoginRateLimiter> = OnceLock::new();

pub fn get_login_rate_limiter() -> &'static LoginRateLimiter {
    LOGIN_RATE_LIMITER.get_or_init(LoginRateLimiter::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};

    #[tokio::test]
    async fn concurrent_attempts_are_counted_per_username_and_can_be_cleared() {
        let limiter = Arc::new(LoginRateLimiter::new());
        let mut tasks = Vec::new();
        for _ in 0..MAX_FAILED_ATTEMPTS {
            let limiter = Arc::clone(&limiter);
            tasks.push(tokio::spawn(async move { limiter.record_failed_attempt("alice").await }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        assert!(limiter.is_rate_limited("alice").await.is_some());
        assert_eq!(limiter.is_rate_limited("bob").await, None);
        limiter.clear_attempts("alice").await;
        assert_eq!(limiter.is_rate_limited("alice").await, None);
    }

    #[tokio::test]
    async fn expired_attempts_do_not_count_toward_limit() {
        let limiter = LoginRateLimiter::new();
        limiter.attempts.insert(
            "alice".into(),
            vec![Instant::now() - Duration::from_secs(RATE_LIMIT_WINDOW_SECS); MAX_FAILED_ATTEMPTS],
        );
        assert_eq!(limiter.is_rate_limited("alice").await, None);
        for _ in 0..MAX_FAILED_ATTEMPTS {
            limiter.record_failed_attempt("alice").await;
        }
        assert!(limiter.is_rate_limited("alice").await.is_some());
    }
}
