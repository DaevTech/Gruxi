use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{config::site::Site, file::app_paths::get_app_paths};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AdminPortal {
    pub is_enabled: bool,
    pub domain_name: String,
    pub tls_automatic_enabled: bool,
    pub tls_certificate_path: Option<String>,
    pub tls_key_path: Option<String>,
    pub allow_unauthenticated_access: bool,
}

impl Default for AdminPortal {
    fn default() -> Self {
        Self::new()
    }
}

impl AdminPortal {
    pub fn new() -> Self {
        let is_enabled = !crate::core::command_line_args::cmd_disable_admin_portal();

        AdminPortal {
            is_enabled,
            domain_name: "".to_string(),
            tls_automatic_enabled: false,
            tls_certificate_path: None,
            tls_key_path: None,
            allow_unauthenticated_access: false,
        }
    }

    pub fn sanitize(&mut self) {
        // Trim the strings if they exist
        self.domain_name = self.domain_name.trim().to_lowercase();
        if self.domain_name.is_empty() {
            self.domain_name = "".to_string();
        }

        if let Some(cert_path) = &mut self.tls_certificate_path {
            *cert_path = cert_path.trim().to_string();
        }
        if let Some(key_path) = &mut self.tls_key_path {
            *key_path = key_path.trim().to_string();
        }

    }

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        let enabled_by_command_line = !crate::core::command_line_args::cmd_disable_admin_portal();
        if self.is_enabled != enabled_by_command_line {
            errors.push("Admin portal enabled state is controlled by the command line".to_string());
        }

        let app_paths = get_app_paths();

        // Validate domain_name if tls_automatic_enabled
        if self.tls_automatic_enabled {
            if !self.domain_name.is_empty() {
                // Verify that domain is valid and public
                if Site::verify_hostname(&self.domain_name).is_err() {
                    errors.push("Admin portal automatic TLS requires a valid public domain name to be configured".to_string());
                }
            } else {
                errors.push("Admin portal automatic TLS requires a domain name to be configured".to_string());
            }
        }

        // Check TLS paths actually exist if provided (only relevant when not using automatic TLS)
        if !self.tls_automatic_enabled {
            if let Some(cert_path) = &self.tls_certificate_path
                && !cert_path.is_empty() {
                    let mut cert_path = PathBuf::from(cert_path);
                    if !cert_path.is_absolute() {
                        cert_path = app_paths.certificates_dir.join(cert_path);
                    }
                    if !cert_path.exists() {
                        errors.push(format!("TLS certificate path does not exist: {}", cert_path.display()));
                    } else if !cert_path.is_file() {
                        errors.push(format!("TLS certificate path is not a file: {}", cert_path.display()));
                    }
                }
            if let Some(key_path) = &self.tls_key_path
                && !key_path.is_empty() {
                    let mut key_path = PathBuf::from(key_path);
                    if !key_path.is_absolute() {
                        key_path = app_paths.certificates_dir.join(key_path);
                    }
                    if !key_path.exists() {
                        errors.push(format!("TLS key path does not exist: {}", key_path.display()));
                    } else if !key_path.is_file() {
                        errors.push(format!("TLS key path is not a file: {}", key_path.display()));
                    }
                }
            if let Err(error) = crate::tls::http_tls::validate_admin_certificate(self) {
                errors.push(error);
            }
        }

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }

    pub fn get_tls_certificate_path(&self) -> String {
        self.tls_certificate_path.clone().unwrap_or_default()
    }

    pub fn get_tls_key_path(&self) -> String {
        self.tls_key_path.clone().unwrap_or_default()
    }

    pub fn apply_site_tls(&self, site: &mut Site) {
        site.hostnames = if self.domain_name.is_empty() {
            vec!["*".to_string()]
        } else if self.tls_automatic_enabled {
            vec![self.domain_name.clone()]
        } else {
            vec![self.domain_name.clone(), "*".to_string()]
        };
        site.tls_automatic_enabled = self.tls_automatic_enabled;
        site.tls_cert_path = self.get_tls_certificate_path();
        site.tls_key_path = self.get_tls_key_path();
    }
}
