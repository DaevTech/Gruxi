use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use governor::clock::Clock;
use governor::{DefaultDirectRateLimiter, DefaultKeyedRateLimiter, Quota, RateLimiter as GovernorRateLimiter};

pub struct RateLimiter {
    site_limiter: Option<DefaultDirectRateLimiter>,
    ip_limiter: Option<DefaultKeyedRateLimiter<IpAddr>>,
    started_at: Instant,
    last_shrink: AtomicU64,
}

impl RateLimiter {
    pub fn new(site_rate_limit: u32, ip_rate_limit: u32) -> Self {
        Self {
            site_limiter: Self::make_site_limiter(site_rate_limit),
            ip_limiter: Self::make_ip_limiter(ip_rate_limit),
            started_at: Instant::now(),
            last_shrink: AtomicU64::new(0),
        }
    }

    pub fn is_request_allowed(&self, ip: Option<SocketAddr>) -> Result<(), u64> {
        // If no limiters are set, the request is allowed by default
        if self.site_limiter.is_none() && self.ip_limiter.is_none() {
            return Ok(());
        }

        // If we do not have a site or IP limiter, the request is allowed by default
        let ip = match ip {
            Some(socket_addr) => socket_addr.ip(),
            None => return Ok(()),
        };

        // Check the IP limiter first, to enforce per-IP rate limits before site-wide limits
        if let Some(limiter) = &self.ip_limiter {
            match limiter.check_key(&ip) {
                Err(not_until) => {
                    let wait = not_until.wait_time_from(limiter.clock().now());
                    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
                    return Err(seconds);
                }
                Ok(_) => {}
            }
        }

        // Check the site limiter next, to enforce site-wide rate limits
        if let Some(limiter) = &self.site_limiter {
            match limiter.check() {
                Err(not_until) => {
                    let wait = not_until.wait_time_from(limiter.clock().now());
                    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
                    return Err(seconds);
                }
                Ok(_) => {}
            }
        }

        Ok(())
    }

    fn make_site_limiter(requests_per_second: u32) -> Option<DefaultDirectRateLimiter> {
        NonZeroU32::new(requests_per_second).map(|limit| GovernorRateLimiter::direct(Quota::per_second(limit)))
    }

    fn make_ip_limiter(requests_per_second: u32) -> Option<DefaultKeyedRateLimiter<IpAddr>> {
        NonZeroU32::new(requests_per_second).map(|limit| GovernorRateLimiter::keyed(Quota::per_second(limit)))
    }

    pub fn perform_maintenance(&self) {
        if let Some(limiter) = &self.ip_limiter {
            limiter.retain_recent();
        }

        if self.should_shrink() {
            if let Some(limiter) = &self.ip_limiter {
                limiter.shrink_to_fit();
            }
        }
    }

    fn should_shrink(&self) -> bool {
        let now = self.started_at.elapsed().as_secs();

        self.last_shrink
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| if now.saturating_sub(last) >= 300 { Some(now) } else { None })
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(address: &str) -> IpAddr {
        address.parse().unwrap()
    }

    #[test]
    fn applies_rate_limit_per_ip() {
        let limiter = RateLimiter::new(0, 2);
        let first_ip = ip("192.0.2.1");

        assert!(limiter.is_request_allowed(Some(SocketAddr::new(first_ip, 0))).is_ok());
        assert!(limiter.is_request_allowed(Some(SocketAddr::new(first_ip, 0))).is_ok());
        assert!(limiter.is_request_allowed(Some(SocketAddr::new(first_ip, 0))).is_err());

        assert!(limiter.is_request_allowed(Some(SocketAddr::new(ip("192.0.2.2"), 0))).is_ok());
    }

    #[test]
    fn applies_site_rate_limit_across_ips() {
        let limiter = RateLimiter::new(2, 0);

        assert!(limiter.is_request_allowed(Some(SocketAddr::new(ip("192.0.2.1"), 0))).is_ok());
        assert!(limiter.is_request_allowed(Some(SocketAddr::new(ip("192.0.2.2"), 0))).is_ok());
        assert!(limiter.is_request_allowed(Some(SocketAddr::new(ip("192.0.2.3"), 0))).is_err());
    }

    #[test]
    fn ip_rejections_do_not_consume_the_site_quota() {
        let limiter = RateLimiter::new(2, 1);
        let first = ip("192.0.2.1");

        assert_eq!(limiter.is_request_allowed(Some(SocketAddr::new(first, 1000))), Ok(()));
        assert!(limiter.is_request_allowed(Some(SocketAddr::new(first, 2000))).is_err());
        assert_eq!(limiter.is_request_allowed(Some(SocketAddr::new(ip("192.0.2.2"), 1000))), Ok(()));
        assert!(limiter.is_request_allowed(Some(SocketAddr::new(ip("192.0.2.3"), 1000))).is_err());
    }

    #[test]
    fn expired_ip_state_is_removed_and_the_quota_recovers() {
        let limiter = RateLimiter::new(0, 1);
        let client = Some(SocketAddr::new(ip("192.0.2.1"), 0));

        assert_eq!(limiter.is_request_allowed(client), Ok(()));
        assert_eq!(limiter.is_request_allowed(client), Err(1));
        assert_eq!(limiter.ip_limiter.as_ref().unwrap().len(), 1);

        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(limiter.is_request_allowed(client), Ok(()));
        std::thread::sleep(std::time::Duration::from_millis(2100));
        limiter.perform_maintenance();
        assert_eq!(limiter.ip_limiter.as_ref().unwrap().len(), 0);
        assert_eq!(limiter.is_request_allowed(client), Ok(()));
    }

    #[test]
    fn zero_limits_disable_rate_limiting() {
        let limiter = RateLimiter::new(0, 0);
        let client_ip = ip("192.0.2.1");

        for _ in 0..10 {
            assert!(limiter.is_request_allowed(Some(SocketAddr::new(client_ip, 0))).is_ok());
        }
    }
}
