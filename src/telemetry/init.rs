use crate::config::admin_portal::AdminPortal;
use crate::config::binding::{DEFAULT_BINDING_MAX_CONNECTIONS, Protocol};
use crate::config::{access_log::AccessLogConfig, file_cache::FileCache, http_caching::HttpCaching};
use crate::config::{binding::Binding, site::Site};

pub const TELEMETRY_BINDING_ID: &str = "8cded5ba-b022-49f8-a42f-0568da125fea";
pub const TELEMETRY_SITE_ID: &str = "d1f5c9d2-1a4e-4f6b-9c2e-123456789abc";

pub fn get_telemetry_binding() -> Binding {
    Binding {
        id: TELEMETRY_BINDING_ID.to_string(),
        ip: "0.0.0.0".to_string(),
        port: 8001,
        is_admin: false,
        is_telemetry: true,
        is_tls: true,
        protocol: Protocol::Tcp,
        max_connections: DEFAULT_BINDING_MAX_CONNECTIONS,
    }
}

pub fn get_telemetry_site(admin_portal: &AdminPortal) -> Site {
    // Reuse TLS config from admin portal
    let tls_automatic_enabled = admin_portal.tls_automatic_enabled;
    let tls_cert_path = admin_portal.get_tls_certificate_path();
    let tls_key_path = admin_portal.get_tls_key_path();

    let mut telemetry_site = Site {
        id: TELEMETRY_SITE_ID.to_string(),
        hostnames: vec![],
        is_default: true,
        is_enabled: true,
        tls_automatic_enabled,
        tls_cert_path,
        tls_cert_content: "".to_string(),
        tls_key_path,
        tls_key_content: "".to_string(),
        request_handlers: vec![],
        access_log_config: Some(AccessLogConfig { file_path: "telemetry_access.log".to_string() }),
        force_tls: false,
        force_tls_port: 8001,
        canonical_host: "".to_string(),
        file_cache_config: Some(FileCache::new()),
        http_caching_config: Some(HttpCaching::new()),
        ..Site::new()
    };

    admin_portal.apply_site_tls(&mut telemetry_site);
    telemetry_site.init();
    telemetry_site
}
