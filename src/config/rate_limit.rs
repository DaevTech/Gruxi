use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    pub site_rate_limit: u32,   // 0 Means no limit
    pub ip_rate_limit: u32,     // 0 Means no limit
}

impl RateLimitConfig {
    pub fn new() -> Self {
        Self {
            site_rate_limit: 0,
            ip_rate_limit: 0,
        }
    }

    pub fn sanitize(&mut self) {}

    pub fn validate(&self) -> Result<(), Vec<String>> {
        Ok(())
    }
}
