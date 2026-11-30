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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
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
        let connection = get_database_connection()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;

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
                    core.admin_portal.tls_certificate_path = (!value.is_empty()).then_some(value);
                }
                "admin_portal_tls_key_path" => {
                    core.admin_portal.tls_key_path = (!value.is_empty()).then_some(value);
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

    pub fn save(&self) -> Result<(), GruxiError> {
        let connection = get_database_connection()
            .map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::ConnectionFailed), e))?;
        self.save_to_database(&connection)
    }

    fn save_to_database(&self, connection: &Connection) -> Result<(), GruxiError> {
        let settings = [
            ("caching_is_short_lived_caches_allowed", self.caching.is_short_lived_caches_allowed.to_string()),
            ("file_cache_is_enabled", self.file_cache.is_enabled.to_string()),
            ("file_cache_cache_item_size", self.file_cache.cache_item_size.to_string()),
            ("file_cache_cache_max_size_per_file", self.file_cache.cache_max_size_per_file.to_string()),
            ("file_cache_max_item_lifetime", self.file_cache.max_item_lifetime.to_string()),
            ("gzip_is_enabled", self.gzip.is_enabled.to_string()),
            ("gzip_compressible_content_types", self.gzip.compressible_content_types.join(",")),
            ("max_connection_duration_seconds", self.server_settings.max_connection_duration_seconds.to_string()),
            ("max_body_size", self.server_settings.max_body_size.to_string()),
            ("blocked_file_patterns", self.server_settings.blocked_file_patterns.join(",")),
            ("admin_portal_domain_name", self.admin_portal.domain_name.clone()),
            ("admin_portal_tls_automatic_enabled", self.admin_portal.tls_automatic_enabled.to_string()),
            ("admin_portal_tls_certificate_path", self.admin_portal.tls_certificate_path.clone().unwrap_or_default()),
            ("admin_portal_tls_key_path", self.admin_portal.tls_key_path.clone().unwrap_or_default()),
            ("telemetry_bearer_token", self.telemetry.bearer_token.clone().unwrap_or_default()),
            ("admin_portal_allow_unauthenticated_access", self.admin_portal.allow_unauthenticated_access.to_string()),
            ("tls_account_email", self.tls_settings.account_email.clone()),
            ("tls_use_staging_server", self.tls_settings.use_staging_server.to_string()),
            ("http_caching_enabled_caching", self.http_caching.enabled_caching.to_string()),
            ("logging_log_rotation_enabled", self.logging.log_rotation_enabled.to_string()),
            ("logging_rotate_by_size", self.logging.rotate_by_size.to_string()),
            ("logging_max_log_file_size_mb", self.logging.max_log_file_size_mb.to_string()),
            ("logging_rotate_by_time", self.logging.rotate_by_time.to_string()),
            ("logging_log_time_rotation_type", self.logging.log_time_rotation_type.clone()),
            ("logging_delete_old_logs", self.logging.delete_old_logs.to_string()),
            ("logging_max_log_age_days", self.logging.max_log_age_days.to_string()),
        ];
        let db_error = |e: sqlite::Error| GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), format!("Failed to save core settings: {}", e));
        connection.execute("BEGIN IMMEDIATE").map_err(&db_error)?;
        let result = (|| -> Result<(), sqlite::Error> {
            for (key, value) in settings {
                // Automatic TLS can update these paths independently of the editor's snapshot.
                if !self.admin_portal.tls_automatic_enabled || !matches!(key, "admin_portal_tls_certificate_path" | "admin_portal_tls_key_path") {
                    let mut update = connection.prepare("UPDATE server_settings SET setting_value = ? WHERE setting_key = ?")?;
                    update.bind((1, value.as_str()))?;
                    update.bind((2, key))?;
                    update.next()?;
                }
                let mut insert = connection.prepare("INSERT INTO server_settings (setting_key, setting_value) SELECT ?, ? WHERE NOT EXISTS (SELECT 1 FROM server_settings WHERE setting_key = ?)")?;
                insert.bind((1, key))?;
                insert.bind((2, value.as_str()))?;
                insert.bind((3, key))?;
                insert.next()?;
            }
            connection.execute("COMMIT")
        })();
        if let Err(error) = result {
            if let Err(rollback) = connection.execute("ROLLBACK") {
                return Err(GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), format!("Failed to save core settings: {}; rollback failed: {}", error, rollback)));
            }
            return Err(db_error(error));
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute("CREATE TABLE server_settings (setting_key TEXT NOT NULL, setting_value TEXT NOT NULL)").unwrap();
        connection
    }

    #[test]
    fn validation_rejects_non_persistable_settings() {
        let mut core = Core::new();
        assert!(core.validate().is_ok());

        core.gzip.compressible_content_types = vec!["text/html,application/json".to_string()];
        core.server_settings.blocked_file_patterns = vec![".php,.secret".to_string()];
        core.admin_portal.is_enabled = !core.admin_portal.is_enabled;
        let errors = core.validate().unwrap_err();
        assert!(errors.iter().any(|error| error == "Gzip: List entries cannot contain commas"));
        assert!(errors.iter().any(|error| error == "Server Settings: List entries cannot contain commas"));
        assert!(errors.iter().any(|error| error.contains("Admin portal enabled state is controlled by the command line")));
    }

    #[test]
    fn core_settings_round_trip_and_update() {
        let connection = database();
        let mut core = Core::new();
        core.gzip.is_enabled = false;
        core.server_settings.blocked_file_patterns = vec![".secret".to_string(), ".old".to_string()];
        core.admin_portal.domain_name = "test'host".to_string();
        core.telemetry.bearer_token = Some("token'with quote".to_string());
        core.http_caching.enabled_caching = false;
        core.http_caching.update_headers_settings();
        core.save_to_database(&connection).unwrap();
        let loaded = Core::parse_from_database(Core::load_from_database(&connection).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&loaded).unwrap(), serde_json::to_value(&core).unwrap());

        core.telemetry.bearer_token = None;
        core.gzip.is_enabled = true;
        core.save_to_database(&connection).unwrap();
        let loaded = Core::parse_from_database(Core::load_from_database(&connection).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&loaded).unwrap(), serde_json::to_value(&core).unwrap());
        assert_eq!(Core::load_from_database(&connection).unwrap().len(), 26);
    }

    #[test]
    fn failed_save_rolls_back_all_settings() {
        let connection = database();
        let mut core = Core::new();
        core.save_to_database(&connection).unwrap();
        connection.execute("CREATE TRIGGER reject_gzip BEFORE UPDATE ON server_settings WHEN NEW.setting_key = 'gzip_is_enabled' BEGIN SELECT RAISE(FAIL, 'test failure'); END").unwrap();
        core.file_cache.is_enabled = !core.file_cache.is_enabled;
        assert!(core.save_to_database(&connection).is_err());
        let loaded = Core::parse_from_database(Core::load_from_database(&connection).unwrap()).unwrap();
        assert_ne!(loaded.file_cache.is_enabled, core.file_cache.is_enabled);
    }

    #[test]
    fn automatic_tls_preserves_generated_paths() {
        let connection = database();
        let mut core = Core::new();
        core.save_to_database(&connection).unwrap();
        connection.execute("UPDATE server_settings SET setting_value = 'generated.pem' WHERE setting_key = 'admin_portal_tls_certificate_path'").unwrap();
        core.admin_portal.tls_automatic_enabled = true;
        core.save_to_database(&connection).unwrap();
        let loaded = Core::parse_from_database(Core::load_from_database(&connection).unwrap()).unwrap();
        assert_eq!(loaded.admin_portal.tls_certificate_path.as_deref(), Some("generated.pem"));
        core.admin_portal.tls_automatic_enabled = false;
        core.save_to_database(&connection).unwrap();
        let loaded = Core::parse_from_database(Core::load_from_database(&connection).unwrap()).unwrap();
        assert_eq!(loaded.admin_portal.tls_certificate_path, None);
    }
}
