use crate::config::caching::Caching;
use crate::config::gzip::Gzip;
use crate::config::http_caching::HttpCaching;
use crate::config::logging::Logging;
use crate::config::server_settings::ServerSettings;
use crate::config::telemetry::Telemetry;
use crate::config::tls_settings::TlsSettings;
use crate::config::{admin_portal::AdminPortal, file_cache::FileCache};
use crate::core::database_connection::get_database_connection;
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::{DatabaseError, GruxiErrorKind};
use crate::util::string_manipulation::parse_comma_separated_list;
use serde::{Deserialize, Serialize};
use sqlite::Connection;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Core {
    pub caching: Caching,
    pub file_cache: FileCache,
    pub gzip: Gzip,
    pub server_settings: ServerSettings,
    pub admin_portal: AdminPortal,
    pub telemetry: Telemetry,
    pub tls_settings: TlsSettings,
    pub http_caching: HttpCaching,
    pub logging: Logging,
}

impl Core {
    pub fn new() -> Self {
        Self {
            caching: Caching::new(),
            file_cache: FileCache::new(),
            gzip: Gzip::new(),
            server_settings: ServerSettings::new(),
            admin_portal: AdminPortal::new(),
            telemetry: Telemetry::new(),
            tls_settings: TlsSettings::new(),
            http_caching: HttpCaching::new(),
            logging: Logging::new(),
        }
    }

    pub fn load() -> Result<Core, GruxiError> {
        let connection = match get_database_connection() {
            Ok(conn) => conn,
            Err(_) => {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Database(DatabaseError::ConnectionFailed)));
            }
        };

        let raw_data = match Self::load_from_database(&connection) {
            Ok(data) => Ok(data),
            Err(e) => Err(GruxiError::new(
                GruxiErrorKind::Database(DatabaseError::QueryFailed),
                format!("Failed to load core from database: {}", e),
            )),
        }?;

        Self::parse_from_database(raw_data)
    }

    fn parse_from_database(data: Vec<(String, String)>) -> Result<Core, GruxiError> {
        // Get the default configuration for core
        let mut core = Core::new();

        for (key, value) in data {
            match key.as_str() {
                // Caching
                "caching_is_short_lived_caches_allowed" => {
                    core.caching.is_short_lived_caches_allowed = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse caching_is_short_lived_caches_allowed: {}", e)))?;
                }

                // File cache
                "file_cache_is_enabled" => {
                    core.file_cache.is_enabled = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse file_cache_is_enabled: {}", e)))?;
                }
                "file_cache_cache_item_size" => {
                    core.file_cache.cache_item_size = value.parse::<u64>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse file_cache_cache_item_size: {}", e)))?;
                }
                "file_cache_cache_max_size_per_file" => {
                    core.file_cache.cache_max_size_per_file = value
                        .parse::<u64>()
                        .map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse file_cache_cache_max_size_per_file: {}", e)))?;
                }
                "file_cache_max_item_lifetime" => {
                    core.file_cache.max_item_lifetime = value.parse::<u64>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse file_cache_max_item_lifetime: {}", e)))?;
                }

                // Gzip
                "gzip_is_enabled" => {
                    core.gzip.is_enabled = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse gzip_is_enabled: {}", e)))?;
                }
                "gzip_compressible_content_types" => {
                    core.gzip.compressible_content_types = parse_comma_separated_list(&value, true);
                }

                // Server settings
                "max_connection_duration_seconds" => {
                    core.server_settings.max_connection_duration_seconds = value
                        .parse::<u64>()
                        .map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse max_connection_duration_seconds: {}", e)))?;
                }
                "max_body_size" => {
                    core.server_settings.max_body_size = value.parse::<u64>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse max_body_size: {}", e)))?;
                }
                "blocked_file_patterns" => {
                    core.server_settings.blocked_file_patterns = parse_comma_separated_list(&value, true);
                }

                // Admin portal settings
                "telemetry_bearer_token" => {
                    if !value.is_empty() {
                        core.telemetry.bearer_token = Some(value);
                    }
                }
                "admin_portal_domain_name" => {
                    core.admin_portal.domain_name = value;
                }
                "admin_portal_tls_automatic_enabled" => {
                    core.admin_portal.tls_automatic_enabled = value
                        .parse::<bool>()
                        .map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse admin_portal_tls_automatic_enabled: {}", e)))?;
                }
                "admin_portal_tls_certificate_path" => {
                    core.admin_portal.tls_certificate_path = Some(value);
                }
                "admin_portal_tls_key_path" => {
                    core.admin_portal.tls_key_path = Some(value);
                }
                "admin_portal_allow_unauthenticated_access" => {
                    core.admin_portal.allow_unauthenticated_access = value
                        .parse::<bool>()
                        .map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse admin_portal_allow_unauthenticated_access: {}", e)))?;
                }

                // TLS settings
                "tls_account_email" => {
                    core.tls_settings.account_email = value;
                }
                "tls_use_staging_server" => {
                    core.tls_settings.use_staging_server = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse tls_use_staging_server: {}", e)))?;
                }

                // HTTP Caching settings
                "http_caching_enabled_caching" => {
                    core.http_caching.enabled_caching = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse http_caching_enabled_caching: {}", e)))?;
                    core.http_caching.update_headers_settings();
                }

                // Logging settings
                "logging_log_rotation_enabled" => {
                    core.logging.log_rotation_enabled = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse logging_log_rotation_enabled: {}", e)))?;
                }
                "logging_rotate_by_size" => {
                    core.logging.rotate_by_size = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse logging_rotate_by_size: {}", e)))?;
                }
                "logging_max_log_file_size_mb" => {
                    core.logging.max_log_file_size_mb = value.parse::<u64>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse logging_max_log_file_size_mb: {}", e)))?;
                }
                "logging_rotate_by_time" => {
                    core.logging.rotate_by_time = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse logging_rotate_by_time: {}", e)))?;
                }
                "logging_log_time_rotation_type" => {
                    core.logging.log_time_rotation_type = value;
                }
                "logging_delete_old_logs" => {
                    core.logging.delete_old_logs = value.parse::<bool>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse logging_delete_old_logs: {}", e)))?;
                }
                "logging_max_log_age_days" => {
                    core.logging.max_log_age_days = value.parse::<u32>().map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ParseError), format!("Failed to parse logging_max_log_age_days: {}", e)))?;
                }

                _ => continue,
            }
        }

        Ok(core)
    }

    fn load_from_database(connection: &Connection) -> Result<Vec<(String, String)>, sqlite::Error> {
        // Load server settings (single record with id=1)
        let mut statement = connection.prepare("SELECT DISTINCT setting_key, setting_value FROM server_settings")?;

        let mut data = Vec::new();

        // Each row is a key/value pair, where key should be checked against known settings in the server settings struct
        while let sqlite::State::Row = statement.next()? {
            let key: String = statement.read(0)?;
            let value: String = statement.read(1)?;
            data.push((key, value));
        }

        Ok(data)
    }

    pub fn sanitize(&mut self) {
        self.caching.sanitize();
        self.file_cache.sanitize();
        self.gzip.sanitize();
        self.server_settings.sanitize();
        self.admin_portal.sanitize();
        self.telemetry.sanitize();
        self.tls_settings.sanitize();
        self.http_caching.sanitize();
        self.logging.sanitize();
    }

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        // Validate caching settings
        if let Err(caching_errors) = self.caching.validate() {
            for error in caching_errors {
                errors.push(format!("Caching: {}", error));
            }
        }

        // Validate file cache settings
        if let Err(file_cache_errors) = self.file_cache.validate() {
            for error in file_cache_errors {
                errors.push(format!("File Cache: {}", error));
            }
        }

        // Validate gzip settings
        if let Err(gzip_errors) = self.gzip.validate() {
            for error in gzip_errors {
                errors.push(format!("Gzip: {}", error));
            }
        }

        // Validate server settings
        if let Err(server_settings_errors) = self.server_settings.validate() {
            for error in server_settings_errors {
                errors.push(format!("Server Settings: {}", error));
            }
        }

        // Validate admin portal settings
        if let Err(admin_portal_errors) = self.admin_portal.validate() {
            for error in admin_portal_errors {
                errors.push(format!("Admin Portal: {}", error));
            }
        }

        // Validate telemetry settings
        if let Err(telemetry_errors) = self.telemetry.validate() {
            for error in telemetry_errors {
                errors.push(format!("Telemetry: {}", error));
            }
        }

        // Validate TLS settings
        if let Err(tls_errors) = self.tls_settings.validate() {
            for error in tls_errors {
                errors.push(format!("TLS Settings: {}", error));
            }
        }

        // Validate HTTP caching settings
        if let Err(http_caching_errors) = self.http_caching.validate() {
            for error in http_caching_errors {
                errors.push(format!("HTTP Caching: {}", error));
            }
        }

        // Validate logging settings
        if let Err(logging_errors) = self.logging.validate() {
            for error in logging_errors {
                errors.push(format!("Logging: {}", error));
            }
        }

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
