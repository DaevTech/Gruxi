use crate::config::access_log::AccessLogConfig;
use crate::config::binding::{DEFAULT_BINDING_ID, DEFAULT_TLS_BINDING_ID};
use crate::config::binding_site_relation::BindingSiteRelationship;
use crate::config::file_cache::FileCache;
use crate::config::gzip::Gzip;
use crate::config::header::HeaderConfig;
use crate::config::http_caching::HttpCaching;
use crate::config::rate_limit::RateLimitConfig;
use crate::config::request_handler::{Processor, RequestHandler};
use crate::config::rewrite::RewriteConfig;
use crate::config::short_caches::ShortCaches;
use crate::core::database_connection::get_database_connection;
use crate::database::data::site_db::{delete_site_handlers, load_sites_from_db, save_site_handlers, save_site_to_db};
use crate::error;
use crate::error::{
    gruxi_error::GruxiError,
    gruxi_error_enums::{DatabaseError, GruxiErrorKind, SiteError},
};
use crate::file::app_paths::get_app_paths;
use crate::file::file_reader_cache::FileReaderCache;
use crate::http::request_handlers::processors::static_files_processor::StaticFileProcessor;
use crate::logging::access_logging::get_access_logging;
use crate::network::rate_limiter::RateLimiter;
use serde::{Deserialize, Serialize};
use sqlite::Connection;
use std::{fmt, sync::Arc};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
#[allow(unused)]
pub struct Site {
    pub id: String,
    pub hostnames: Vec<String>,
    pub canonical_host: String,
    pub is_default: bool,
    pub is_enabled: bool,
    // Automatic TLS
    pub tls_automatic_enabled: bool,
    // TLS certificate path or actual content
    pub tls_cert_path: String,
    pub tls_cert_content: String,
    // TLS private key path or actual content
    pub tls_key_path: String,
    pub tls_key_content: String,
    // List of request handelers (and therefore processors) to use, in order of priority
    pub request_handlers: Vec<RequestHandler>,
    // Enforce TLS
    pub force_tls: bool,
    pub force_tls_port: u16,

    // Features
    pub access_log_config: Option<AccessLogConfig>,
    pub short_caches_config: Option<ShortCaches>,
    pub file_cache_config: Option<FileCache>,
    pub http_caching_config: Option<HttpCaching>,
    pub rewrite_config: Option<RewriteConfig>,
    pub header_config: Option<HeaderConfig>,
    pub rate_limit_config: Option<RateLimitConfig>,

    // Derived structures, started based on the configuration
    #[serde(skip)]
    pub file_cache: Arc<FileReaderCache>,
    #[serde(skip)]
    pub rate_limiter: Option<Arc<RateLimiter>>,
}

impl fmt::Debug for Site {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Site")
            .field("id", &self.id)
            .field("has_inline_tls_key", &!self.tls_key_content.is_empty())
            .finish_non_exhaustive()
    }
}

// Supported rewrite functions
pub static REWRITE_FUNCTIONS: &[&str] = &["OnlyWebRootIndexForSubdirs"];

impl Default for Site {
    fn default() -> Self {
        Self::new()
    }
}

impl Site {
    pub fn new() -> Self {
        Site {
            id: Uuid::new_v4().to_string(),
            hostnames: vec!["*".to_string()],
            is_default: false,
            is_enabled: true,
            tls_automatic_enabled: false,
            tls_cert_path: String::new(),
            tls_cert_content: String::new(),
            tls_key_path: String::new(),
            tls_key_content: String::new(),
            request_handlers: Vec::new(),
            rewrite_config: None,
            header_config: None,
            access_log_config: None,
            force_tls: false,
            force_tls_port: 443,
            canonical_host: String::new(),
            short_caches_config: None,
            file_cache_config: None,
            http_caching_config: None,
            rate_limit_config: None,
            file_cache: Arc::new(FileReaderCache::new()),
            rate_limiter: None,
        }
    }

    pub fn rebuild_file_cache(&mut self, gzip: &Gzip) {
        self.file_cache = Arc::new(FileReaderCache::from_settings(
            self.file_cache_config.as_ref(),
            self.http_caching_config.as_ref(),
            self.short_caches_config.is_some(),
            gzip,
        ));
    }

    pub fn init(&mut self) {
        self.sanitize();

        // Initialize the access logging (resolve path and notify the access log system)
        if let Some(access_log) = &self.access_log_config
            && !access_log.file_path.is_empty()
            && let Err(err) = get_access_logging().update_site_log_path(&self.id, &access_log.file_path)
        {
            error!("Failed to initialize access log for site {}: {:?}", self.id, err);
        }

        // Init rate limiter
        if let Some(rate_limit) = &self.rate_limit_config {
            self.rate_limiter = Some(Arc::new(RateLimiter::new(
                rate_limit.site_rate_limit,
                rate_limit.ip_rate_limit,
            )));
        }
    }

    pub fn sanitize(&mut self) {
        if let Some(access_log) = &mut self.access_log_config {
            access_log.sanitize();
        }
        if let Some(short_caches) = &mut self.short_caches_config {
            short_caches.sanitize();
        }
        if let Some(file_cache) = &mut self.file_cache_config {
            file_cache.sanitize();
        }
        if let Some(http_caching) = &mut self.http_caching_config {
            http_caching.sanitize();
        }
        if let Some(rate_limit) = &mut self.rate_limit_config {
            rate_limit.sanitize();
        }

        // Trim whitespace from hostnames
        for hostname in &mut self.hostnames {
            *hostname = hostname.trim().to_string();
        }
        // Lowercase hostnames for consistent matching (hostnames are case-insensitive)
        for hostname in &mut self.hostnames {
            *hostname = hostname.to_lowercase();
        }

        // Trim whitespace from rewrite functions
        if let Some(config) = &mut self.rewrite_config {
            for func in &mut config.rewrite_functions {
                *func = func.trim().to_string();
            }
        }

        for handler in &mut self.request_handlers {
            handler.sanitize();
        }

        // Trim whitespace from extra headers
        if let Some(config) = &mut self.header_config {
            for kv in &mut config.extra_headers {
                kv.key = kv.key.trim().to_string();
                kv.value = kv.value.trim().to_string();
            }
        }

        // Trim whitespace from canonical host and make it lowercase for consistent matching
        self.canonical_host = self.canonical_host.trim().to_string();
        self.canonical_host = self.canonical_host.to_lowercase();
    }

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        let rewrite_functions = self.rewrite_config.as_ref().map_or(&[][..], |config| config.rewrite_functions.as_slice());
        let extra_headers = self.header_config.as_ref().map_or(&[][..], |config| config.extra_headers.as_slice());
        if let Some(access_log) = &self.access_log_config
            && let Err(log_errors) = access_log.validate()
        {
            errors.extend(log_errors);
        }
        if let Some(short_caches) = &self.short_caches_config
            && let Err(caching_errors) = short_caches.validate()
        {
            errors.extend(caching_errors.into_iter().map(|error| format!("Short caches: {}", error)));
        }
        if let Some(file_cache) = &self.file_cache_config
            && let Err(caching_errors) = file_cache.validate()
        {
            errors.extend(caching_errors.into_iter().map(|error| format!("File cache: {}", error)));
        }
        if let Some(http_caching) = &self.http_caching_config
            && let Err(caching_errors) = http_caching.validate()
        {
            errors.extend(caching_errors.into_iter().map(|error| format!("HTTP caching : {}", error)));
        }
        if let Some(rate_limit) = &self.rate_limit_config
            && let Err(rate_limit_errors) = rate_limit.validate()
        {
            errors.extend(rate_limit_errors.into_iter().map(|error| format!("Rate limit: {}", error)));
        }

        if self.id.is_empty() || self.id == "." || self.id == ".." || !self.id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte)) {
            errors.push("Invalid site id".to_string());
        }

        if self.hostnames.iter().chain(rewrite_functions).any(|value| value.trim().is_empty() || value.contains(',')) {
            errors.push("Site lists cannot contain empty values or commas".to_string());
        }

        let mut handler_ids = std::collections::HashSet::new();
        let mut processor_ids = std::collections::HashSet::new();
        for handler in &self.request_handlers {
            if handler.id.contains(',') || !handler_ids.insert(&handler.id) {
                errors.push(format!("Invalid or duplicate request handler ID '{}'", handler.id));
            }
            if !processor_ids.insert((std::mem::discriminant(&handler.processor), handler.processor.id())) {
                errors.push(format!("Duplicate processor ID '{}'", handler.processor.id()));
            }
            if let Err(handler_errors) = handler.validate() {
                errors.extend(handler_errors.into_iter().map(|error| format!("Request handler '{}': {}", handler.name, error)));
            }
        }
        if extra_headers.iter().any(|header| header.key.contains([',', '=']) || header.value.contains(',')) {
            errors.push("Extra header keys cannot contain commas or equals signs, and values cannot contain commas".to_string());
        }

        // Validate hostnames
        if self.hostnames.is_empty() {
            errors.push("Site must have at least one hostname".to_string());
        }

        for (hostname_idx, hostname) in self.hostnames.iter().enumerate() {
            if hostname.trim().is_empty() {
                errors.push(format!("Hostname {} cannot be empty", hostname_idx + 1));
            } else if hostname.trim() != "*" && hostname.trim().len() < 3 {
                errors.push(format!("Hostname '{}' is too short (minimum 3 characters unless wildcard '*')", hostname.trim()));
            }
        }

        // Validate the rewrite functions
        for (func_idx, func) in rewrite_functions.iter().enumerate() {
            if func.trim().is_empty() {
                errors.push(format!("Rewrite function {} cannot be empty", func_idx + 1));
            }
        }

        // Validate the rewrite functions are unique
        let mut unique_funcs = std::collections::HashSet::new();
        for func in rewrite_functions {
            if !unique_funcs.insert(func) {
                errors.push(format!("Duplicate rewrite function found: '{}'", func));
            }
        }

        // Rewrite functions values must be within the known list
        let known_rewrite_functions: Vec<&str> = REWRITE_FUNCTIONS.to_vec();
        for func in rewrite_functions {
            if !known_rewrite_functions.contains(&func.as_str()) {
                errors.push(format!("Unknown rewrite function: '{}'", func));
            }
        }

        // If automatic TLS is enabled, each hostname must a valid domain and public facing
        if self.tls_automatic_enabled {
            for hostname in self.hostnames.iter() {
                let hostname_trimmed = hostname.trim();
                if let Err(err_msg) = Site::verify_hostname(hostname_trimmed) {
                    errors.push(err_msg);
                }
            }
        }

        // Validate extra headers (optional but keys/values must be non-empty when present)
        for (idx, kv) in extra_headers.iter().enumerate() {
            if kv.key.trim().is_empty() {
                errors.push(format!("Extra header {} key cannot be empty", idx + 1));
            }
            if kv.value.trim().is_empty() {
                errors.push(format!("Extra header {} value cannot be empty", idx + 1));
            }
        }

        // If force TLS is enabled, validate the force_tls_port
        if self.force_tls {
            // TLS port needs to be a valid port number (1-65535)
            if self.force_tls_port == 0 {
                errors.push(format!("Force TLS port '{}' is not a valid port number (1-65535)", self.force_tls_port));
            }
            // Check that it's not the same as the default HTTP port
            if self.force_tls_port == 80 {
                errors.push("Force TLS port cannot be 80, as it is the default HTTP port. Please choose a different port that the site is listening on.".to_string());
            }
        }

        // If canonical host is set, it must be one of the hostnames in the hostnames list
        if !self.canonical_host.is_empty() && !self.hostnames.contains(&self.canonical_host) {
            errors.push(format!("Canonical host '{}' must be one of the hostnames in the hostnames list", self.canonical_host));
        }

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }

    pub fn has_rewrite_function(&self, func_name: &str) -> bool {
        self.rewrite_config.as_ref().is_some_and(|config| config.rewrite_functions.iter().any(|f| f == func_name))
    }

    pub fn exists(connection: &Connection, id: &str) -> Result<bool, GruxiError> {
        let query = || -> Result<bool, sqlite::Error> {
            let mut statement = connection.prepare("SELECT EXISTS(SELECT 1 FROM sites WHERE id = ?)")?;
            statement.bind((1, id))?;
            statement.next()?;
            Ok(statement.read::<i64, _>(0)? != 0)
        };
        query().map_err(|e| database_error("Failed to check whether site exists", e))
    }

    pub fn save(&self, create: bool) -> Result<(), GruxiError> {
        let connection = match get_database_connection() {
            Ok(conn) => conn,
            Err(e) => {
                return Err(GruxiError::new(
                    GruxiErrorKind::Database(DatabaseError::ConnectionFailed),
                    format!("Failed to get database connection: {}", e),
                ));
            }
        };

        self.save_in_connection(&connection, create)
    }

    /// Check existence and write on the same connection to keep the operation atomic.
    pub(crate) fn save_in_connection(&self, connection: &Connection, create: bool) -> Result<(), GruxiError> {
        site_transaction(connection, || {
            let exists = Site::exists(connection, &self.id)?;
            if create && exists {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::Conflict)));
            }
            if !create && !exists {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::NotFound)));
            }
            delete_site_handlers(connection, &self.id).map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), e))?;
            save_site_handlers(connection, self).map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), e))?;
            save_site_to_db(self, connection).map_err(|e| database_error("Failed to save site", e))
        })
    }

    pub fn load_all_sites() -> Result<Vec<Site>, GruxiError> {
        let connection = match get_database_connection() {
            Ok(conn) => conn,
            Err(e) => {
                return Err(GruxiError::new(
                    GruxiErrorKind::Database(DatabaseError::ConnectionFailed),
                    format!("Failed to get database connection: {}", e),
                ));
            }
        };
        match load_sites_from_db(&connection) {
            Ok(sites) => Ok(sites),
            Err(e) => Err(database_error("Failed to load sites", e)),
        }
    }

    pub fn delete(connection: &Connection, id: &str) -> Result<(), GruxiError> {
        site_transaction(connection, || {
            if !Site::exists(connection, id)? {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::NotFound)));
            }
            let referenced = || -> Result<bool, sqlite::Error> {
                let mut statement = connection.prepare("SELECT EXISTS(SELECT 1 FROM binding_sites WHERE site_id = ?)")?;
                statement.bind((1, id))?;
                statement.next()?;
                Ok(statement.read::<i64, _>(0)? != 0)
            };
            if referenced().map_err(|e| database_error("Failed to check site relationships", e))? {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Site(SiteError::Referenced)));
            }
            delete_site_handlers(connection, id).map_err(|e| GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), e))?;
            let mut generated = connection.prepare("DELETE FROM generated_tls_certificates WHERE owner = ?").map_err(|e| database_error("Failed to delete generated TLS metadata", e))?;
            let owner = format!("site:{}", id);
            generated.bind((1, owner.as_str())).map_err(|e| database_error("Failed to delete generated TLS metadata", e))?;
            generated.next().map_err(|e| database_error("Failed to delete generated TLS metadata", e))?;
            let delete = || -> Result<(), sqlite::Error> {
                let mut statement = connection.prepare("DELETE FROM sites WHERE id = ?")?;
                statement.bind((1, id))?;
                statement.next()?;
                Ok(())
            };
            delete().map_err(|e| database_error("Failed to delete site", e))
        })
    }

    pub fn verify_hostname(hostname: &str) -> Result<(), String> {
        let hostname_trimmed = hostname.trim();

        // Check the basics
        if hostname_trimmed.contains('*') {
            return Err(format!(
                "Hostname '{}' cannot contain a wildcard when automatic TLS is enabled - It needs to be a public domain, such as example.com",
                hostname_trimmed
            ));
        } else if hostname_trimmed.parse::<std::net::IpAddr>().is_ok() {
            return Err(format!(
                "Hostname '{}' cannot be an IP address when automatic TLS is enabled - It needs to be public domains, such as example.com",
                hostname_trimmed
            ));
        }
        if rustls_pki_types::ServerName::try_from(hostname_trimmed).is_err() {
            return Err(format!("Hostname '{}' is not a valid DNS name for automatic TLS", hostname_trimmed));
        }

        // Validate domain with PSL
        let domain_parsed_option = psl::domain(hostname_trimmed.as_bytes());
        match domain_parsed_option {
            None => {
                return Err(format!(
                    "Hostname '{}' is not a valid domain name for automatic TLS - It needs to be public domains, such as example.com",
                    hostname_trimmed
                ));
            }
            Some(domain_parsed) => {
                let domain_suffix = domain_parsed.suffix();
                if !domain_suffix.is_known() {
                    return Err(format!(
                        "Hostname '{}' has an unknown top level domain - It needs to be public domains, such as example.com",
                        hostname_trimmed
                    ));
                }
            }
        }

        Ok(())
    }
}

pub fn save_default_site() {
    // Static file processor for first site
    let app_paths = get_app_paths();
    let request1_static_processor = StaticFileProcessor::new(app_paths.default_www_dir.to_string_lossy().to_string(), vec!["index.html".to_string()]);

    // Request handler for first site
    let request_handler1 = RequestHandler {
        id: Uuid::new_v4().to_string(),
        is_enabled: true,
        name: "Static File Handler".to_string(),
        processor: Processor::Static(request1_static_processor),
        url_match: vec!["*".to_string()],
    };

    // Site
    let mut default_site = Site::new();
    default_site.is_default = true;
    default_site.request_handlers = vec![request_handler1];
    if let Err(e) = default_site.save(true) {
        error!("Failed to save default site to database: {:?}", e);
        return;
    }

    for binding_id in [DEFAULT_BINDING_ID, DEFAULT_TLS_BINDING_ID] {
        let binding_site_relationship = BindingSiteRelationship::new(binding_id.to_string(), default_site.id.clone());
        let _ = binding_site_relationship.save();
    }
}

fn database_error(context: &str, error: sqlite::Error) -> GruxiError {
    GruxiError::new(GruxiErrorKind::Database(DatabaseError::QueryFailed), format!("{}: {}", context, error))
}

fn site_transaction(connection: &Connection, operation: impl FnOnce() -> Result<(), GruxiError>) -> Result<(), GruxiError> {
    connection.execute("BEGIN IMMEDIATE").map_err(|e| database_error("Failed to begin site transaction", e))?;
    let result = operation().and_then(|()| connection.execute("COMMIT").map_err(|e| database_error("Failed to commit site transaction", e)));
    if let Err(error) = result {
        if let Err(rollback_error) = connection.execute("ROLLBACK") {
            return Err(database_error(
                &format!("Failed to roll back site transaction after {:?}: {}", error.kind, error.message),
                rollback_error,
            ));
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use crate::{
        config::{
            access_log::AccessLogConfig,
            file_cache::FileCache,
            header::{HeaderConfig, HeaderKV},
            http_caching::HttpCaching,
            request_handler::RequestHandler,
            rewrite::RewriteConfig,
            short_caches::ShortCaches,
            site::Site,
        },
        database::data::site_db::load_sites_from_db,
        error::{
            gruxi_error::GruxiError,
            gruxi_error_enums::{GruxiErrorKind, SiteError},
        },
    };

    #[test]
    fn automatic_tls_rejects_wildcards_and_invalid_dns_names() {
        assert!(Site::verify_hostname("www.example.com").is_ok());
        for hostname in ["*", "*.example.com", "bad*.example.com", "bad host.example.com", "127.0.0.1"] {
            assert!(Site::verify_hostname(hostname).is_err(), "accepted {}", hostname);
        }
    }

    #[test]
    fn test_site_persistence_existence_and_conflicts() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in crate::database::database_schema::DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }

        let mut site = Site::new();
        site.id = "quoted'id".to_string();
        assert!(!Site::exists(&connection, &site.id).unwrap());
        assert!(matches!(
            site.save_in_connection(&connection, false),
            Err(GruxiError {
                kind: GruxiErrorKind::Site(SiteError::NotFound),
                ..
            })
        ));
        site.save_in_connection(&connection, true).unwrap();
        assert!(Site::exists(&connection, &site.id).unwrap());
        assert!(matches!(
            site.save_in_connection(&connection, true),
            Err(GruxiError {
                kind: GruxiErrorKind::Site(SiteError::Conflict),
                ..
            })
        ));
        site.hostnames = vec!["changed.example".to_string()];
        site.save_in_connection(&connection, false).unwrap();
        assert_eq!(load_sites_from_db(&connection).unwrap()[0].hostnames, site.hostnames);
        Site::delete(&connection, &site.id).unwrap();
        assert!(!Site::exists(&connection, &site.id).unwrap());
        assert!(matches!(
            Site::delete(&connection, &site.id),
            Err(GruxiError {
                kind: GruxiErrorKind::Site(SiteError::NotFound),
                ..
            })
        ));
    }

    #[test]
    fn site_caching_round_trips_and_deletes_with_site() {
        let connection = sqlite::open(":memory:").unwrap();
        connection.execute("PRAGMA foreign_keys=ON").unwrap();
        for sql in crate::database::database_schema::DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        let mut site = Site::new();
        site.short_caches_config = Some(ShortCaches::new());
        let mut file_cache = FileCache::new();
        file_cache.cache_item_size = 27;
        site.file_cache_config = Some(file_cache);
        site.http_caching_config = Some(HttpCaching::new());
        site.sanitize();
        site.save_in_connection(&connection, true).unwrap();
        let loaded = load_sites_from_db(&connection).unwrap().remove(0);

        assert_eq!(loaded.file_cache_config.as_ref().unwrap().cache_item_size, 27);
        assert!(loaded.http_caching_config.is_some());
        assert!(loaded.short_caches_config.is_some());
        connection
            .execute("CREATE TRIGGER reject_cache_update BEFORE UPDATE ON sites BEGIN SELECT RAISE(FAIL, 'test failure'); END")
            .unwrap();
        site.file_cache_config.as_mut().unwrap().cache_item_size = 100;
        assert!(site.save_in_connection(&connection, false).is_err());
        assert_eq!(load_sites_from_db(&connection).unwrap().remove(0).file_cache_config.unwrap().cache_item_size, 27);
        connection.execute("DROP TRIGGER reject_cache_update").unwrap();
        site.file_cache_config = None;
        site.http_caching_config = None;
        site.short_caches_config = None;
        site.save_in_connection(&connection, false).unwrap();
        let disabled = load_sites_from_db(&connection).unwrap().remove(0);
        assert!(disabled.file_cache_config.is_none());
        assert!(disabled.http_caching_config.is_none());
        assert!(disabled.short_caches_config.is_none());
        Site::delete(&connection, &site.id).unwrap();
        assert!(load_sites_from_db(&connection).unwrap().is_empty());
    }

    #[test]
    fn site_access_log_round_trips_when_enabled_and_disabled() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in crate::database::database_schema::DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        let mut site = Site::new();
        site.save_in_connection(&connection, true).unwrap();
        assert!(load_sites_from_db(&connection).unwrap().remove(0).access_log_config.is_none());
        site.access_log_config = Some(AccessLogConfig { file_path: "site.log".to_string() });
        site.save_in_connection(&connection, false).unwrap();
        assert_eq!(load_sites_from_db(&connection).unwrap().remove(0).access_log_config, site.access_log_config);
        site.access_log_config = None;
        site.save_in_connection(&connection, false).unwrap();
        assert!(load_sites_from_db(&connection).unwrap().remove(0).access_log_config.is_none());
    }

    #[test]
    fn rewrite_and_header_features_round_trip() {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in crate::database::database_schema::DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig::default());
        site.header_config = Some(HeaderConfig::default());
        site.save_in_connection(&connection, true).unwrap();
        let loaded = load_sites_from_db(&connection).unwrap().remove(0);
        assert!(loaded.rewrite_config.unwrap().rewrite_functions.is_empty());
        assert!(loaded.header_config.unwrap().extra_headers.is_empty());

        site.rewrite_config.as_mut().unwrap().rewrite_functions.push(" OnlyWebRootIndexForSubdirs ".into());
        site.header_config.as_mut().unwrap().extra_headers.push(HeaderKV {
            key: " X-Test ".into(),
            value: " value=one ".into(),
        });
        site.sanitize();
        assert!(site.validate().is_ok());
        site.save_in_connection(&connection, false).unwrap();
        let loaded = load_sites_from_db(&connection).unwrap().remove(0);
        assert!(loaded.has_rewrite_function("OnlyWebRootIndexForSubdirs"));
        let headers = loaded.header_config.unwrap().extra_headers;
        assert_eq!((&headers[0].key, &headers[0].value), (&"X-Test".to_string(), &"value=one".to_string()));

        site.rewrite_config = None;
        site.header_config = None;
        site.save_in_connection(&connection, false).unwrap();
        let loaded = load_sites_from_db(&connection).unwrap().remove(0);
        assert!(loaded.rewrite_config.is_none());
        assert!(loaded.header_config.is_none());
        assert!(!loaded.has_rewrite_function("OnlyWebRootIndexForSubdirs"));
    }

    #[tokio::test]
    async fn site_init_sets_access_log_path_when_enabled() {
        let directory = std::env::temp_dir().join(format!("gruxi-site-log-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let first = directory.join("first.log");
        let second = directory.join("second.log");
        let mut site = Site::new();
        site.init();
        assert!(!first.exists());
        site.access_log_config = Some(AccessLogConfig {
            file_path: first.to_string_lossy().into_owned(),
        });
        site.init();
        assert!(first.is_file());
        site.access_log_config.as_mut().unwrap().file_path = second.to_string_lossy().into_owned();
        site.init();
        assert!(second.is_file());
        site.access_log_config = None;
        site.init();
        std::fs::remove_file(first).unwrap();
        std::fs::remove_file(second).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn site_handlers_round_trip_and_save_atomically() {
        use crate::config::request_handler::Processor;
        use crate::http::request_handlers::processors::static_files_processor::StaticFileProcessor;

        let connection = sqlite::open(":memory:").unwrap();
        for sql in crate::database::database_schema::DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        let make_handler = |name: &str| {
            let mut handler = RequestHandler::new();
            handler.name = name.to_string();
            handler.processor = Processor::Static(StaticFileProcessor::new("./www-default".into(), vec!["index.html".into()]));
            handler
        };
        let mut site = Site::new();
        site.request_handlers = vec![make_handler("first"), make_handler("second")];
        site.save_in_connection(&connection, true).unwrap();
        let loaded = load_sites_from_db(&connection).unwrap();
        assert_eq!(loaded[0].request_handlers.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), vec!["first", "second"]);

        site.request_handlers.reverse();
        site.request_handlers[0].name = "changed".into();
        site.save_in_connection(&connection, false).unwrap();
        let loaded = load_sites_from_db(&connection).unwrap();
        assert_eq!(loaded[0].request_handlers.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), vec!["changed", "first"]);

        let mut other = Site::new();
        other.request_handlers.push(make_handler("other"));
        other.save_in_connection(&connection, true).unwrap();
        site.request_handlers.push(other.request_handlers[0].clone());
        assert!(site.save_in_connection(&connection, false).is_err());
        let loaded = load_sites_from_db(&connection).unwrap();
        let saved = loaded.iter().find(|saved| saved.id == site.id).unwrap();
        assert_eq!(saved.request_handlers.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), vec!["changed", "first"]);

        Site::delete(&connection, &site.id).unwrap();
        let mut statement = connection.prepare("SELECT COUNT(*) FROM request_handler").unwrap();
        statement.next().unwrap();
        assert_eq!(statement.read::<i64, _>(0).unwrap(), 1);
        drop(statement);
        let mut statement = connection.prepare("SELECT COUNT(*) FROM static_file_processors").unwrap();
        statement.next().unwrap();
        assert_eq!(statement.read::<i64, _>(0).unwrap(), 1);
    }

    #[test]
    fn test_site_validation_storage_constraints() {
        let mut site = Site::new();
        for id in ["", ".", "..", "bad/id", "bad id"] {
            site.id = id.to_string();
            assert!(site.validate().unwrap_err().iter().any(|error| error == "Invalid site id"));
        }

        site.id = "valid-id".to_string();
        for (hostnames, rewrites) in [(vec!["one.example,two.example"], vec![]), (vec!["example.com"], vec!["one,two"])] {
            site.hostnames = hostnames.into_iter().map(str::to_string).collect();
            site.rewrite_config = Some(RewriteConfig {
                rewrite_functions: rewrites.into_iter().map(str::to_string).collect(),
            });
            assert!(site.validate().unwrap_err().iter().any(|error| error.contains("Site lists")));
        }

        site = Site::new();
        for (key, value) in [("Bad=Key", "value"), ("Bad,Key", "value"), ("Key", "one,two")] {
            site.header_config = Some(HeaderConfig {
                extra_headers: vec![HeaderKV {
                    key: key.to_string(),
                    value: value.to_string(),
                }],
            });
            assert!(site.validate().unwrap_err().iter().any(|error| error.contains("Extra header keys cannot")));
        }
    }

    #[test]
    fn test_site_sanitize_request_handlers() {
        let mut site = Site::new();
        let mut handler = RequestHandler::new();
        handler.id = " handler-id ".to_string();
        site.request_handlers = vec![handler];
        site.sanitize();
        assert_eq!(site.request_handlers[0].id, "handler-id");
    }

    #[test]
    fn test_configuration_applies_site_storage_validation() {
        let mut configuration = crate::config::configuration::Configuration::new();
        let mut site = Site::new();
        site.id = "invalid/id".to_string();
        configuration.sites.push(site);
        assert!(configuration.validate().unwrap_err().iter().any(|error| error == "Site 1: Invalid site id"));
    }

    #[test]
    fn test_site_validation_access_log_enabled_empty_file() {
        let mut site = Site::new();
        site.access_log_config = Some(AccessLogConfig::new());

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("Access log file cannot be empty when access logging is enabled")));
    }

    #[test]
    fn test_site_validation_access_log_enabled_directory_path() {
        let mut site = Site::new();
        site.access_log_config = Some(AccessLogConfig { file_path: "/logs/".to_string() });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("appears to be a directory path")));
    }

    #[test]
    fn test_site_validation_access_log_enabled_windows_directory_path() {
        let mut site = Site::new();
        site.access_log_config = Some(AccessLogConfig { file_path: "C:\\logs\\".to_string() });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.contains("appears to be a directory path")));
    }

    #[test]
    fn test_site_validation_access_log_disabled_empty_file() {
        let site = Site::new();

        let result = site.validate();
        assert!(result.is_ok(), "Access log validation should be skipped when disabled");
    }

    #[test]
    fn test_site_validation_access_log_enabled_valid_file() {
        let mut site = Site::new();
        site.access_log_config = Some(AccessLogConfig {
            file_path: "/logs/access.log".to_string(),
        });

        let result = site.validate();
        assert!(result.is_ok(), "Valid access log file should pass validation");
    }

    #[test]
    fn test_site_validation_access_log_enabled_windows_valid_file() {
        let mut site = Site::new();
        site.access_log_config = Some(AccessLogConfig {
            file_path: "C:\\logs\\access.log".to_string(),
        });

        let result = site.validate();
        assert!(result.is_ok(), "Valid Windows access log file should pass validation");
    }

    #[test]
    fn test_site_validation_rewrite_functions_single_valid() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["OnlyWebRootIndexForSubdirs".to_string()],
        });

        let result = site.validate();
        assert!(result.is_ok(), "Single valid rewrite function should pass validation");
    }

    #[test]
    fn test_site_validation_rewrite_functions_empty_value() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["".to_string()],
        });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();

        assert!(errors.iter().any(|e| e.contains("Rewrite function 1 cannot be empty")), "Expected error for empty rewrite function");
    }

    #[test]
    fn test_site_validation_rewrite_functions_multiple_with_empty() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["OnlyWebRootIndexForSubdirs".to_string(), "".to_string()],
        });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();

        assert!(
            errors.iter().any(|e| e.contains("Rewrite function 2 cannot be empty")),
            "Expected error for second (empty) rewrite function"
        );
    }

    #[test]
    fn test_site_validation_rewrite_functions_unknown_value() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["UnknownRewriteFunction".to_string()],
        });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();

        assert!(
            errors.iter().any(|e| e.contains("Unknown rewrite function: 'UnknownRewriteFunction'")),
            "Expected error for unknown rewrite function"
        );
    }

    #[test]
    fn test_site_validation_rewrite_functions_mixed_known_and_unknown() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["OnlyWebRootIndexForSubdirs".to_string(), "UnknownRewriteFunction".to_string()],
        });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();

        assert!(
            errors.iter().any(|e| e.contains("Unknown rewrite function: 'UnknownRewriteFunction'")),
            "Expected error for the unknown rewrite function"
        );
        assert!(
            !errors.iter().any(|e| e.contains("Unknown rewrite function: 'OnlyWebRootIndexForSubdirs'")),
            "Known rewrite function should not produce an error"
        );
    }

    #[test]
    fn test_site_validation_rewrite_functions_duplicate_values() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["OnlyWebRootIndexForSubdirs".to_string(), "OnlyWebRootIndexForSubdirs".to_string()],
        });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();

        assert!(
            errors.iter().any(|e| e.contains("Duplicate rewrite function found: 'OnlyWebRootIndexForSubdirs'")),
            "Expected error for duplicate rewrite function"
        );
    }

    #[test]
    fn test_site_validation_rewrite_functions_duplicate_and_unknown() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["OnlyWebRootIndexForSubdirs".to_string(), "OnlyWebRootIndexForSubdirs".to_string(), "AnotherUnknown".to_string()],
        });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();

        assert!(
            errors.iter().any(|e| e.contains("Duplicate rewrite function found: 'OnlyWebRootIndexForSubdirs'")),
            "Expected duplicate rewrite function error"
        );
        assert!(
            errors.iter().any(|e| e.contains("Unknown rewrite function: 'AnotherUnknown'")),
            "Expected unknown rewrite function error"
        );
    }

    #[test]
    fn test_site_validation_rewrite_functions_whitespace_only() {
        let mut site = Site::new();
        site.rewrite_config = Some(RewriteConfig {
            rewrite_functions: vec!["   ".to_string()],
        });

        let result = site.validate();
        assert!(result.is_err());
        let errors = result.unwrap_err();

        assert!(
            errors.iter().any(|e| e.contains("Rewrite function 1 cannot be empty")),
            "Whitespace-only rewrite function should be treated as empty"
        );
    }
}
