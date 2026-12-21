use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::time::Instant;

const MAX_ATTEMPTS: usize = 5;
const WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED_USERNAMES: usize = 4096;
const CLEANUP_INTERVAL: Duration = Duration::from_secs(1);

struct Attempt {
    id: u64,
    started: Instant,
    pending: bool,
}

impl Attempt {
    fn counts_at(&self, now: Instant) -> bool {
        self.pending || now.duration_since(self.started) < WINDOW
    }
}

pub struct Reservation<'a> {
    limiter: &'a LoginRateLimiter,
    username_key: u64,
    id: u64,
    authenticated: bool,
}

impl Reservation<'_> {
    pub fn succeed(mut self) {
        self.authenticated = true;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.limiter.finish(self);
    }
}

struct State {
    attempts: HashMap<u64, Vec<Attempt>>,
    next_id: u64,
    next_cleanup: Instant,
}

pub struct LoginRateLimiter {
    // Store fixed-size keys so arbitrary usernames cannot increase the per-entry memory cost.
    username_hasher: RandomState,
    state: Mutex<State>,
}

impl LoginRateLimiter {
    fn new() -> Self {
        Self {
            username_hasher: RandomState::new(),
            state: Mutex::new(State {
                attempts: HashMap::new(),
                next_id: 0,
                next_cleanup: Instant::now(),
            }),
        }
    }

    // Reserve a verification before it starts. On rejection return the Retry-After in seconds.
    pub fn reserve(&self, username: &str) -> Result<Reservation<'_>, u64> {
        let username_key = self.username_hasher.hash_one(username);
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if now >= state.next_cleanup {
            state.attempts.retain(|_, attempts| {
                attempts.retain(|attempt| attempt.counts_at(now));
                !attempts.is_empty()
            });
            state.next_cleanup = now + CLEANUP_INTERVAL;
        }

        if state.attempts.len() >= MAX_TRACKED_USERNAMES && !state.attempts.contains_key(&username_key) {
            return Err(CLEANUP_INTERVAL.as_secs());
        }
        state.next_id += 1;
        let id = state.next_id;
        let attempts = state.attempts.entry(username_key).or_default();
        attempts.retain(|attempt| attempt.counts_at(now));
        if attempts.len() >= MAX_ATTEMPTS {
            let elapsed = now.duration_since(attempts[0].started);
            return Err(WINDOW.as_secs().saturating_sub(elapsed.as_secs()).max(1));
        }

        attempts.push(Attempt { id, started: now, pending: true });
        Ok(Reservation {
            limiter: self,
            username_key,
            id,
            authenticated: false,
        })
    }

    fn finish(&self, reservation: &Reservation<'_>) {
        let mut state = self.state.lock().unwrap();
        let attempts = state.attempts.get_mut(&reservation.username_key).expect("pending attempts are retained");
        if reservation.authenticated {
            // Clear prior failures while preserving other running verifications and later attempts.
            attempts.retain(|attempt| attempt.id != reservation.id && (attempt.id > reservation.id || attempt.pending));
        } else if let Some(attempt) = attempts.iter_mut().find(|attempt| attempt.id == reservation.id) {
            attempt.pending = false;
        }
        if attempts.is_empty() {
            state.attempts.remove(&reservation.username_key);
        }
    }
}

static LOGIN_RATE_LIMITER: OnceLock<LoginRateLimiter> = OnceLock::new();

pub fn get_login_rate_limiter() -> &'static LoginRateLimiter {
    LOGIN_RATE_LIMITER.get_or_init(LoginRateLimiter::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_attempts_cannot_exceed_the_verification_budget() {
        let limiter = Arc::new(LoginRateLimiter::new());
        let start = Arc::new(Barrier::new(20));
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let limiter = limiter.clone();
            let start = start.clone();
            requests.spawn(async move {
                start.wait().await;
                let Ok(reservation) = limiter.reserve("admin") else { return false };
                tokio::task::yield_now().await;
                drop(reservation);
                true
            });
        }
        let mut verified = 0;
        while let Some(result) = requests.join_next().await {
            verified += usize::from(result.unwrap());
        }
        assert_eq!(verified, MAX_ATTEMPTS);
        assert!(limiter.reserve("another-user").is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn expired_usernames_are_evicted_and_capacity_is_bounded() {
        let limiter = LoginRateLimiter::new();
        let pending = limiter.reserve("pending").ok().unwrap();
        for index in 1..MAX_TRACKED_USERNAMES {
            assert!(limiter.reserve(&index.to_string()).is_ok());
        }
        assert!(limiter.reserve("new").is_err());
        tokio::time::advance(WINDOW).await;
        assert!(limiter.reserve("new").is_ok());
        assert_eq!(limiter.state.lock().unwrap().attempts.len(), 2);
        pending.succeed();
        assert_eq!(limiter.state.lock().unwrap().attempts.len(), 1);
    }

    #[test]
    fn successful_login_clears_earlier_failures_and_keeps_other_reservations() {
        let limiter = LoginRateLimiter::new();
        let failure = limiter.reserve("admin").ok().unwrap();
        drop(failure);
        let prior_pending = limiter.reserve("admin").ok().unwrap();
        let success = limiter.reserve("admin").ok().unwrap();
        let later_failure = limiter.reserve("admin").ok().unwrap();
        drop(later_failure);
        success.succeed();
        drop(prior_pending);
        for _ in 0..MAX_ATTEMPTS - 2 {
            assert!(limiter.reserve("admin").is_ok());
        }
        assert!(limiter.reserve("admin").is_err());
    }
}
