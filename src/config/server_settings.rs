use std::net::IpAddr;

use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_CONNECTIONS: u32 = 8192;
pub const DEFAULT_MAX_BODY_SIZE: u64 = 10 * 1024 * 1024;
pub(crate) const DEFAULT_GLOBAL_REQUEST_BODY_BUFFER_SIZE: u64 = 64 * 1024 * 1024;

fn default_global_request_body_buffer_size() -> u64 {
    DEFAULT_GLOBAL_REQUEST_BODY_BUFFER_SIZE
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ServerSettings {
    pub max_connections: u32,
    pub max_body_size: u64, // in bytes
    #[serde(default = "default_global_request_body_buffer_size")]
    pub global_request_body_buffer_size: u64, // in bytes
    pub blocked_file_patterns: Vec<String>,
    #[serde(default)]
    pub trusted_proxy_ips: Vec<IpAddr>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerSettings {
    pub fn new() -> Self {
        ServerSettings {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            max_body_size: DEFAULT_MAX_BODY_SIZE,
            global_request_body_buffer_size: DEFAULT_GLOBAL_REQUEST_BODY_BUFFER_SIZE,
            trusted_proxy_ips: Vec::new(),
            blocked_file_patterns: vec![
                ".tmp".to_string(),
                ".config".to_string(),
                ".php".to_string(),
                ".sql".to_string(),
                ".bak".to_string(),
                ".old".to_string(),
                ".orig".to_string(),
                ".conf".to_string(),
                ".ini".to_string(),
                ".log".to_string(),
                ".key".to_string(),
                ".pem".to_string(),
            ],
        }
    }

    pub fn sanitize(&mut self) {
        // Ensure blocked file patterns are lowercase for consistent matching and remove any asterisk before extension
        self.blocked_file_patterns = self.blocked_file_patterns.iter().map(|p| p.to_lowercase().replace("*", "")).collect();
    }

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        // Validate blocked file pattern, ensure they start with a dot
        for pattern in &self.blocked_file_patterns {
            if !pattern.starts_with('.') {
                errors.push(format!("Blocked file pattern must start with a dot: {}", pattern));
            }
            if pattern.contains(',') {
                errors.push("List entries cannot contain commas".to_string());
            }
        }

        if self.max_connections == 0 {
            errors.push("Max connections must be at least 1".to_string());
        }

        // Validate max_body_size
        if self.max_body_size == 0 {
            errors.push("Max body size cannot be 0".to_string());
        }

        if self.global_request_body_buffer_size == 0 {
            errors.push("Global request body buffer must be greater than zero".to_string());
        }

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
