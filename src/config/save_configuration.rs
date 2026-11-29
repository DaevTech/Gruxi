use crate::config::binding::Binding;
use crate::config::request_handler::{Processor, RequestHandler};
use crate::config::site::HeaderKV;
use crate::config::site::Site;
use crate::external_connections::managed_system::php_cgi::PhpCgi;
use crate::http::request_handlers::processors::php_processor::PHPProcessor;
use crate::http::request_handlers::processors::proxy_processor::ProxyProcessor;
use crate::http::request_handlers::processors::static_files_processor::StaticFileProcessor;
use crate::trace;
use serde_json;
use sqlite::Connection;
use sqlite::State;

fn save_proxy_processor(connection: &Connection, processor: &ProxyProcessor) -> Result<(), String> {
    let url_rewrites_json = serde_json::to_string(&processor.url_rewrites).map_err(|e| format!("Failed to serialize URL rewrites: {}", e))?;

    connection
        .execute(format!(
            "INSERT INTO proxy_processors (id, proxy_type, upstream_servers, load_balancing_strategy, timeout_seconds, health_check_path, health_check_interval_seconds, health_check_timeout_seconds, url_rewrites, preserve_host_header, forced_host_header, verify_tls_certificates) VALUES ('{}', '{}', '{}', '{}', {}, '{}', {}, {}, '{}', {}, '{}', {})",
            processor.id.replace("'", "''"),
            processor.proxy_type.replace("'", "''"),
            processor.upstream_servers.join(",").replace("'", "''"),
            processor.load_balancing_strategy.replace("'", "''"),
            processor.timeout_seconds,
            processor.health_check_path.replace("'", "''"),
            processor.health_check_interval_seconds,
            processor.health_check_timeout_seconds,
            url_rewrites_json.replace("'", "''"),
            if processor.preserve_host_header { 1 } else { 0 },
            processor.forced_host_header.replace("'", "''"),
            if processor.verify_tls_certificates { 1 } else { 0 }
        ))
        .map_err(|e| format!("Failed to insert Proxy processor: {}", e))?;

    Ok(())
}

fn save_php_processor(connection: &Connection, processor: &PHPProcessor) -> Result<(), String> {
    connection
        .execute(format!(
            "INSERT INTO php_processors (id, served_by_type, php_cgi_handler_id, fastcgi_ip_and_port, request_timeout, local_web_root, fastcgi_web_root, server_software_spoof) VALUES ('{}', '{}', '{}', '{}', {}, '{}', '{}', '{}')",
            processor.id.replace("'", "''"),
            processor.served_by_type.replace("'", "''"),
            processor.php_cgi_handler_id.replace("'", "''"),
            processor.fastcgi_ip_and_port.replace("'", "''"),
            processor.request_timeout,
            processor.local_web_root.replace("'", "''"),
            processor.fastcgi_web_root.replace("'", "''"),
            processor.server_software_spoof.replace("'", "''")
        ))
        .map_err(|e| format!("Failed to insert PHP processor: {}", e))?;

    Ok(())
}

fn save_php_cgi_handler(connection: &Connection, handler: &PhpCgi) -> Result<(), String> {
    connection
        .execute(format!(
            "INSERT INTO php_cgi_handlers (id, name, request_timeout, concurrent_threads, executable) VALUES ('{}', '{}', {}, {}, '{}')",
            handler.id,
            handler.name.replace("'", "''"),
            handler.request_timeout,
            handler.concurrent_threads,
            handler.executable.replace("'", "''")
        ))
        .map_err(|e| format!("Failed to insert PHP-CGI handler: {}", e))?;

    Ok(())
}

fn save_static_file_processor(connection: &Connection, processor: &StaticFileProcessor) -> Result<(), String> {
    connection
        .execute(format!(
            "INSERT INTO static_file_processors (id, web_root, web_root_index_file_list) VALUES ('{}', '{}', '{}')",
            processor.id.replace("'", "''"),
            processor.web_root.replace("'", "''"),
            processor.web_root_index_file_list.join(",").replace("'", "''")
        ))
        .map_err(|e| format!("Failed to insert static file processor: {}", e))?;

    Ok(())
}

fn save_binding(connection: &Connection, binding: &Binding) -> Result<(), String> {
    // Insert binding with explicit ID (all bindings are re-inserted after DELETE FROM bindings)
    connection
        .execute(format!(
            "INSERT INTO bindings (id, ip, port, is_tls, protocol) VALUES ('{}', '{}', {}, {}, '{}')",
            binding.id,
            binding.ip.replace("'", "''"),
            binding.port,
            if binding.is_tls { 1 } else { 0 },
            if binding.protocol == crate::config::binding::Protocol::Tcp { "tcp" } else { "udp" }
        ))
        .map_err(|e| format!("Failed to insert binding: {}", e))?;

    trace!("Inserted binding with id: {}", binding.id);

    Ok(())
}

pub fn save_site(connection: &Connection, site: &Site) -> Result<(), String> {
    // Remove any site with the same ID first (to avoid conflicts)
    connection
        .execute(format!("DELETE FROM sites WHERE id = '{}'", site.id))
        .map_err(|e| format!("Failed to delete existing site with id {}: {}", site.id, e))?;

    let extra_headers_str = if site.extra_headers.is_empty() {
        "".to_string()
    } else {
        site.extra_headers
            .iter()
            .map(|HeaderKV { key, value }| format!("{}={}", key.replace("'", "''"), value.replace("'", "''")))
            .collect::<Vec<String>>()
            .join(",")
    };

    connection
        .execute(format!(
            "INSERT INTO sites (id, is_default, is_enabled, hostnames, tls_cert_path, tls_cert_content, tls_key_path, tls_key_content, request_handlers, rewrite_functions, access_log_enabled, access_log_file, extra_headers, tls_automatic_enabled, force_tls, force_tls_port, canonical_host) VALUES ('{}', {}, {}, '{}', '{}', '{}', '{}', '{}', '{}', '{}', {}, '{}', '{}', {}, {}, {}, '{}')",
            site.id,
            if site.is_default { 1 } else { 0 },
            if site.is_enabled { 1 } else { 0 },
            site.hostnames.join(",").replace("'", "''"),
            site.tls_cert_path.replace("'", "''"),
            site.tls_cert_content.replace("'", "''"),
            site.tls_key_path.replace("'", "''"),
            site.tls_key_content.replace("'", "''"),
            site.request_handlers.iter().map(|handler| handler.id.as_str()).collect::<Vec<_>>().join(",").replace("'", "''"),
            site.rewrite_functions.join(","),
            if site.access_log_enabled { 1 } else { 0 },
            site.access_log_file.replace("'", "''"),
            extra_headers_str,
            if site.tls_automatic_enabled { 1 } else { 0 },
            if site.force_tls { 1 } else { 0 },
            site.force_tls_port,
            site.canonical_host.replace("'", "''")
        ))
        .map_err(|e| format!("Failed to insert site: {}", e))?;

    trace!("Inserted site with id: {}", site.id);

    Ok(())
}

fn save_request_handler(connection: &Connection, handler: &RequestHandler) -> Result<(), String> {
    // Prepare comma-separated strings
    let url_match_str = handler.url_match.join(",");

    // Insert request handler with comma-separated fields
    let (processor_type, processor_id) = match &handler.processor {
        Processor::Static(processor) => ("static", &processor.id),
        Processor::Php(processor) => ("php", &processor.id),
        Processor::Proxy(processor) => ("proxy", &processor.id),
    };
    connection
        .execute(format!(
            "INSERT INTO request_handler (id, is_enabled, name, processor_type, processor_id, url_match) VALUES ('{}', {}, '{}', '{}', '{}', '{}')",
            handler.id.replace("'", "''"),
            if handler.is_enabled { 1 } else { 0 },
            handler.name.replace("'", "''"),
            processor_type,
            processor_id.replace("'", "''"),
            url_match_str.replace("'", "''")
        ))
        .map_err(|e| format!("Failed to insert request handler: {}", e))?;

    Ok(())
}

pub(crate) fn save_site_handlers(connection: &Connection, site: &Site) -> Result<(), String> {
    for handler in &site.request_handlers {
        match &handler.processor {
            Processor::Static(processor) => save_static_file_processor(connection, processor)?,
            Processor::Php(processor) => save_php_processor(connection, processor)?,
            Processor::Proxy(processor) => save_proxy_processor(connection, processor)?,
        }
        save_request_handler(connection, handler)?;
    }
    Ok(())
}

pub(crate) fn delete_site_handlers(connection: &Connection, site_id: &str) -> Result<(), String> {
    let mut statement = connection.prepare("SELECT request_handlers FROM sites WHERE id = ?").map_err(|e| e.to_string())?;
    statement.bind((1, site_id)).map_err(|e| e.to_string())?;
    let ids = if statement.next().map_err(|e| e.to_string())? == State::Row {
        let value: String = statement.read(0).map_err(|e| e.to_string())?;
        crate::util::string_manipulation::parse_comma_separated_list(&value, false)
    } else {
        Vec::new()
    };
    drop(statement);
    for id in ids {
        let mut query = connection.prepare("SELECT processor_type, processor_id FROM request_handler WHERE id = ?").map_err(|e| e.to_string())?;
        query.bind((1, id.as_str())).map_err(|e| e.to_string())?;
        if query.next().map_err(|e| e.to_string())? != State::Row {
            return Err(format!("Site '{}' references missing request handler '{}'", site_id, id));
        }
        let processor_type: String = query.read(0).map_err(|e| e.to_string())?;
        let processor_id: String = query.read(1).map_err(|e| e.to_string())?;
        drop(query);
        let table = match processor_type.as_str() {
            "static" => "static_file_processors",
            "php" => "php_processors",
            "proxy" => "proxy_processors",
            _ => return Err(format!("Unknown processor type '{}' for handler '{}'", processor_type, id)),
        };
        let mut delete = connection.prepare("DELETE FROM request_handler WHERE id = ?").map_err(|e| e.to_string())?;
        delete.bind((1, id.as_str())).map_err(|e| e.to_string())?;
        delete.next().map_err(|e| e.to_string())?;
        let mut delete = connection.prepare(format!("DELETE FROM {} WHERE id = ?", table)).map_err(|e| e.to_string())?;
        delete.bind((1, processor_id.as_str())).map_err(|e| e.to_string())?;
        delete.next().map_err(|e| e.to_string())?;
    }
    Ok(())
}
