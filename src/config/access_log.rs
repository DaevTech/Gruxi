use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AccessLogConfig {
    pub file_path: String,
}

impl AccessLogConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sanitize(&mut self) {
        self.file_path = self.file_path.trim().to_string();
    }

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        if self.file_path.trim().is_empty() {
            errors.push("Access log file cannot be empty when access logging is enabled".to_string());
        } else {
            let path = Path::new(&self.file_path);
            if path.exists() && path.is_dir() {
                errors.push(format!("Access log file '{}' points to a directory, not a file", self.file_path));
            }
            let trimmed_path = self.file_path.trim();
            if trimmed_path.ends_with('/') || trimmed_path.ends_with('\\') {
                errors.push(format!("Access log file '{}' appears to be a directory path. It needs to point to a file.", self.file_path));
            }
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && parent.exists()
                && !parent.is_dir()
            {
                errors.push(format!("Access log file parent path '{}' exists but is not a directory", parent.display()));
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
