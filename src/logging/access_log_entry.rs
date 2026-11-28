use chrono::DateTime;
use std::net::SocketAddr;

const LOG_TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%z";

pub struct AccessLogEntry {
    pub site_id: String,
    pub log_time: DateTime<chrono::Utc>,
    pub status_code: u16,
    pub response_size: u64,
    pub remote_ip: Option<SocketAddr>,
    pub http_method: String,
    pub path_and_query: String,
    pub http_version: &'static str,
}

impl AccessLogEntry {
    pub fn format_for_log(&self) -> String {
        let log_entry = format!(
            "{} - - [{}] \"{} {} {}\" {} {}",
            self.get_remote_ip_pretty(),
            self.log_time.format(LOG_TIMESTAMP_FORMAT),
            self.http_method,
            self.path_and_query,
            self.http_version,
            self.status_code,
            self.response_size
        );
        log_entry
    }

    fn get_remote_ip_pretty(&self) -> String {
        if let Some(remote_ip) = self.remote_ip {
            match remote_ip {
                SocketAddr::V4(addr) => return addr.ip().to_string(),
                SocketAddr::V6(addr) => return addr.ip().to_string(),
            }
        }
        "<unknown>".to_string()
    }
}
