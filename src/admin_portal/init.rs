use crate::config::binding::{DEFAULT_BINDING_MAX_CONNECTIONS, Protocol};
use crate::config::header::{HeaderConfig, HeaderKV};
use crate::config::{access_log::AccessLogConfig, file_cache::FileCache, http_caching::HttpCaching};
use crate::error;
use crate::http::request_handlers::processor_trait::ProcessorTrait;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::{
    config::{
        binding::Binding,
        request_handler::{Processor, RequestHandler},
        site::Site,
    },
    core::admin_user::create_default_admin_user,
    error::{
        gruxi_error::GruxiError,
        gruxi_error_enums::{GruxiErrorKind, InitAdminPortalError},
    },
    file::app_paths::get_app_paths,
    http::request_handlers::processors::static_files_processor::StaticFileProcessor,
};
use uuid::Uuid;

pub const ADMIN_PORTAL_BINDING_ID: &str = "a28599cc-ee2b-44b6-b12e-0087ae8f8067";
pub const ADMIN_PORTAL_SITE_ID: &str = "b3f5c9d2-1a4e-4f6b-9c2e-123456789abc";

pub fn initialize_admin_site() -> Result<(), GruxiError> {
    // Check if there is at least one admin user
    let connection_result = crate::core::database_connection::get_database_connection();
    let connection = match connection_result {
        Ok(conn) => conn,
        Err(e) => {
            error!("Failed to get database connection: {}", e);
            return Err(GruxiError::new_with_kind_only(GruxiErrorKind::InitAdminPortal(InitAdminPortalError::NoDatabaseConnection(
                e.to_string(),
            ))));
        }
    };

    let admin_user_result = create_default_admin_user(&connection);
    match admin_user_result {
        Ok(_) => (),
        Err(e) => {
            error!("Failed to create default admin user: {}", e);
            return Err(GruxiError::new_with_kind_only(GruxiErrorKind::InitAdminPortal(InitAdminPortalError::CouldNotCreateAdminUser(
                e.to_string(),
            ))));
        }
    };

    // The admin site is never persisted - the site manager loads it on init
    Ok(())
}

pub fn get_admin_portal_binding() -> Binding {
    Binding {
        id: ADMIN_PORTAL_BINDING_ID.to_string(),
        ip: "0.0.0.0".to_string(),
        port: 8000,
        is_admin: true,
        is_telemetry: false,
        is_tls: true,
        protocol: Protocol::Tcp,
        max_connections: DEFAULT_BINDING_MAX_CONNECTIONS,
    }
}

pub fn get_admin_portal_site() -> Site {
    // Static file processor for admin site
    let app_paths = get_app_paths();
    let mut request_static_processor = StaticFileProcessor::new(app_paths.default_admin_portal_dir.to_string_lossy().to_string(), vec!["index.html".to_string()]);
    request_static_processor.initialize();

    // Request handler for admin site
    let request_handler = RequestHandler {
        id: Uuid::new_v4().to_string(),
        is_enabled: true,
        name: "Static File Handler".to_string(),
        processor: Processor::Static(request_static_processor),
        url_match: vec!["*".to_string()],
    };

    let core_config = get_configuration_manager().get_core().load();

    let mut admin_site = Site {
        id: ADMIN_PORTAL_SITE_ID.to_string(),
        hostnames: vec![],
        is_default: true,
        is_enabled: true,
        tls_automatic_enabled: core_config.admin_portal.tls_automatic_enabled,
        tls_cert_path: core_config.admin_portal.get_tls_certificate_path(),
        tls_cert_content: "".to_string(),
        tls_key_path: core_config.admin_portal.get_tls_key_path(),
        tls_key_content: "".to_string(),
        request_handlers: vec![request_handler],
        header_config: Some(HeaderConfig {
            extra_headers: vec![
                HeaderKV {
                    key: "X-Content-Type-Options".to_string(),
                    value: "nosniff".to_string(),
                },
                HeaderKV {
                    key: "X-Frame-Options".to_string(),
                    value: "DENY".to_string(),
                },
                HeaderKV {
                    key: "Strict-Transport-Security".to_string(),
                    value: "max-age=31536000; includeSubDomains".to_string(),
                },
                HeaderKV {
                    key: "Cache-Control".to_string(),
                    value: "no-store".to_string(),
                },
                HeaderKV {
                    key: "Content-Security-Policy".to_string(),
                    value: "default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none';".to_string(),
                },
                HeaderKV {
                    key: "Permissions-Policy".to_string(),
                    value: "camera=(), microphone=(), geolocation=()".to_string(),
                },
                HeaderKV {
                    key: "Referrer-Policy".to_string(),
                    value: "no-referrer".to_string(),
                },
            ],
        }),
        access_log_config: Some(AccessLogConfig {
            file_path: app_paths.logs_dir.to_string_lossy().to_string() + "/admin-portal-access.log",
        }),
        force_tls: false, // No need to force TLS since this site is only served on the admin TLS port
        force_tls_port: 8000,
        canonical_host: "".to_string(),
        file_cache_config: Some(FileCache::new()),
        http_caching_config: Some(HttpCaching::new()),
        ..Site::new()
    };

    core_config.admin_portal.apply_site_tls(&mut admin_site);
    admin_site.init();

    admin_site
}
