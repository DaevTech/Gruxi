use sqlite::{Connection, State};

use crate::{
    config::{
        access_log::AccessLogConfig, file_cache::FileCache, header::{HeaderConfig, HeaderKV}, http_caching::HttpCaching, rate_limit::RateLimitConfig, request_handler::{Processor, RequestHandler}, rewrite::RewriteConfig, short_caches::ShortCaches, site::Site,
    }, file::file_reader_cache::FileReaderCache, http::request_handlers::processors::{php_processor::PHPProcessor, proxy_processor::ProxyProcessor, static_files_processor::StaticFileProcessor}, util::string_manipulation::{parse_comma_separated_list, parse_key_value_pairs},
};
use std::sync::Arc;

pub fn load_sites_from_db(connection: &sqlite::Connection) -> Result<Vec<Site>, sqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT id, is_default, is_enabled, hostnames, tls_cert_path, tls_cert_content, tls_key_path, \
             tls_key_content, request_handlers, rewrite_functions, access_log_file, \
             extra_headers, tls_automatic_enabled, force_tls, force_tls_port, canonical_host, \
             is_short_lived_caches_allowed, file_cache_is_enabled, file_cache_cache_item_size, \
             file_cache_max_size_per_file, file_cache_max_item_lifetime, http_caching_is_enabled, rewrite_is_enabled, header_is_enabled, \
             rate_limit_is_enabled, site_rate_limit, ip_rate_limit FROM sites",
    )?;

    let mut sites = Vec::new();

    while let sqlite::State::Row = statement.next()? {
        let site_id: String = statement.read(0)?;
        let is_default: i64 = statement.read(1)?;
        let is_enabled: i64 = statement.read(2)?;

        // Hostnames is comma separated
        let hostnames_str: String = statement.read(3)?;
        let hostnames = parse_comma_separated_list(&hostnames_str, true);

        let tls_cert_path: String = statement.read(4).ok().unwrap_or_default();
        let tls_cert_content: String = statement.read(5).ok().unwrap_or_default();
        let tls_key_path: String = statement.read(6).ok().unwrap_or_default();
        let tls_key_content: String = statement.read(7).ok().unwrap_or_default();

        // Request handlers is comma separated
        let request_handlers_str: String = statement.read(8)?;
        let request_handler_ids: Vec<String> = parse_comma_separated_list(&request_handlers_str, false);
        let mut request_handlers = Vec::new();
        for request_handler_id in &request_handler_ids {
            request_handlers.push(load_request_handler_from_db(request_handler_id, connection)?);
        }

        // Rewrite functions is comma separated
        let rewrite_functions_str: String = statement.read(9)?;
        let rewrite_functions: Vec<String> = parse_comma_separated_list(&rewrite_functions_str, false);

        // Access log
        let access_log_file: Option<String> = statement.read(10)?;

        // Optional extra_headers column (comma separated key=value)
        let extra_headers_str: String = statement.read(11).ok().unwrap_or_default();
        let extra_headers_pairs = parse_key_value_pairs(&extra_headers_str);
        let extra_headers: Vec<HeaderKV> = extra_headers_pairs.into_iter().map(|(k, v)| HeaderKV { key: k, value: v }).collect();

        // TLS Automatic Enabled (added in schema version 4)
        let tls_automatic_enabled: i64 = statement.read(12)?;

        // Force TLS and Canonical host (added in schema version 7)
        let force_tls: i64 = statement.read(13)?;
        let force_tls_port: i64 = statement.read(14)?;
        let canonical_host: String = statement.read(15)?;

        let is_short_lived_caches_allowed = statement.read::<i64, _>(16)? != 0;
        let file_cache_enabled = statement.read::<i64, _>(17)? != 0;
        let file_cache_settings = FileCache {
            cache_item_size: u64::try_from(statement.read::<i64, _>(18)?).map_err(|e| load_error(e.to_string()))?,
            cache_max_size_per_file: u64::try_from(statement.read::<i64, _>(19)?).map_err(|e| load_error(e.to_string()))?,
            max_item_lifetime: u64::try_from(statement.read::<i64, _>(20)?).map_err(|e| load_error(e.to_string()))?,
        };
        let http_caching_enabled = statement.read::<i64, _>(21)? != 0;
        let rewrite_enabled = statement.read::<i64, _>(22)? != 0;
        let header_enabled = statement.read::<i64, _>(23)? != 0;
        let rate_limit_enabled = statement.read::<i64, _>(24)? != 0;
        let site_rate_limit = u32::try_from(statement.read::<i64, _>(25)?)
            .map_err(|e| load_error(e.to_string()))?;
        let ip_rate_limit = u32::try_from(statement.read::<i64, _>(26)?)
            .map_err(|e| load_error(e.to_string()))?;

        sites.push(Site {
            id: site_id,
            short_caches_config: is_short_lived_caches_allowed.then(ShortCaches::new),
            file_cache_config: file_cache_enabled.then_some(file_cache_settings),
            http_caching_config: http_caching_enabled.then(HttpCaching::new),
            file_cache: Arc::new(FileReaderCache::new()),
            hostnames,
            is_default: is_default != 0,
            is_enabled: is_enabled != 0,
            tls_automatic_enabled: tls_automatic_enabled != 0,
            tls_cert_path,
            tls_cert_content,
            tls_key_path,
            tls_key_content,
            request_handlers,
            rewrite_config: rewrite_enabled.then_some(RewriteConfig { rewrite_functions }),
            access_log_config: access_log_file.map(|file_path| AccessLogConfig { file_path }),
            header_config: header_enabled.then_some(HeaderConfig { extra_headers }),
            rate_limit_config: rate_limit_enabled.then_some(RateLimitConfig {
                site_rate_limit,
                ip_rate_limit,
            }),
            rate_limiter: None,
            force_tls: force_tls != 0,
            force_tls_port: force_tls_port as u16,
            canonical_host,
        });
    }

    Ok(sites)
}

fn load_request_handler_from_db(request_handler_id: &str, connection: &Connection) -> Result<RequestHandler, sqlite::Error> {
    let mut statement = connection.prepare("SELECT id, is_enabled, name, processor_type, processor_id, url_match FROM request_handler WHERE id = ?")?;
    statement.bind((1, request_handler_id))?;
    if statement.next()? != sqlite::State::Row {
        return Err(load_error(format!("Request handler not found: {}", request_handler_id)));
    }

    let processor_type: String = statement.read(3)?;
    let processor_id: String = statement.read(4)?;
    let processor = match processor_type.as_str() {
        "static" => Processor::Static(load_static_processor(&processor_id, connection)?),
        "php" => Processor::Php(load_php_processor(&processor_id, connection)?),
        "proxy" => Processor::Proxy(load_proxy_processor(&processor_id, connection)?),
        _ => return Err(load_error(format!("Unknown processor type '{}' for request handler '{}'", processor_type, request_handler_id))),
    };
    let url_match: String = statement.read(5)?;
    Ok(RequestHandler {
        id: statement.read(0)?,
        is_enabled: statement.read::<i64, _>(1)? != 0,
        name: statement.read(2)?,
        processor,
        url_match: parse_comma_separated_list(&url_match, false),
    })
}

fn load_error(message: String) -> sqlite::Error {
    sqlite::Error { code: None, message: Some(message) }
}

fn load_static_processor(id: &str, connection: &Connection) -> Result<StaticFileProcessor, sqlite::Error> {
    let mut statement = connection.prepare("SELECT web_root, web_root_index_file_list FROM static_file_processors WHERE id = ?")?;
    statement.bind((1, id))?;
    if statement.next()? != sqlite::State::Row {
        return Err(load_error(format!("Static processor not found: {}", id)));
    }
    let web_root: String = statement.read(0)?;
    let index_files: String = statement.read(1)?;
    let mut processor = StaticFileProcessor::new(web_root, parse_comma_separated_list(&index_files, false));
    processor.id = id.to_string();
    Ok(processor)
}

fn load_php_processor(id: &str, connection: &Connection) -> Result<PHPProcessor, sqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT served_by_type, php_cgi_handler_id, fastcgi_ip_and_port, request_timeout, \
         local_web_root, fastcgi_web_root, server_software_spoof FROM php_processors WHERE id = ?",
    )?;
    statement.bind((1, id))?;
    if statement.next()? != sqlite::State::Row {
        return Err(load_error(format!("PHP processor not found: {}", id)));
    }
    let timeout: i64 = statement.read(3)?;
    let mut processor = PHPProcessor::new();
    processor.id = id.to_string();
    processor.served_by_type = statement.read(0)?;
    processor.php_cgi_handler_id = statement.read(1)?;
    processor.fastcgi_ip_and_port = statement.read(2)?;
    processor.request_timeout = u32::try_from(timeout).map_err(|_| load_error(format!("Invalid PHP request timeout for processor '{}': {}", id, timeout)))?;
    processor.local_web_root = statement.read(4)?;
    processor.fastcgi_web_root = statement.read(5)?;
    processor.server_software_spoof = statement.read(6)?;
    Ok(processor)
}

fn load_proxy_processor(id: &str, connection: &Connection) -> Result<ProxyProcessor, sqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT proxy_type, upstream_servers, load_balancing_strategy, timeout_seconds, \
         health_check_path, health_check_interval_seconds, health_check_timeout_seconds, \
         url_rewrites, preserve_host_header, forced_host_header, verify_tls_certificates \
         FROM proxy_processors WHERE id = ?",
    )?;
    statement.bind((1, id))?;
    if statement.next()? != sqlite::State::Row {
        return Err(load_error(format!("Proxy processor not found: {}", id)));
    }
    let upstream_servers: String = statement.read(1)?;
    let timeout: i64 = statement.read(3)?;
    let health_interval: i64 = statement.read(5)?;
    let health_timeout: i64 = statement.read(6)?;
    let rewrites: String = statement.read(7)?;
    let mut processor = ProxyProcessor::new();
    processor.id = id.to_string();
    processor.proxy_type = statement.read(0)?;
    processor.upstream_servers = parse_comma_separated_list(&upstream_servers, false);
    processor.load_balancing_strategy = statement.read(2)?;
    processor.timeout_seconds = u16::try_from(timeout).map_err(|_| load_error(format!("Invalid proxy timeout for processor '{}': {}", id, timeout)))?;
    processor.health_check_path = statement.read(4)?;
    processor.health_check_interval_seconds = u32::try_from(health_interval).map_err(|_| load_error(format!("Invalid proxy health check interval for processor '{}': {}", id, health_interval)))?;
    processor.health_check_timeout_seconds = u32::try_from(health_timeout).map_err(|_| load_error(format!("Invalid proxy health check timeout for processor '{}': {}", id, health_timeout)))?;
    processor.url_rewrites = serde_json::from_str(&rewrites).map_err(|error| load_error(format!("Invalid URL rewrites for proxy processor '{}': {}", id, error)))?;
    processor.preserve_host_header = statement.read::<i64, _>(8)? != 0;
    processor.forced_host_header = statement.read(9)?;
    processor.verify_tls_certificates = statement.read::<i64, _>(10)? != 0;
    Ok(processor)
}

pub fn save_site_to_db(site: &Site, connection: &Connection) -> Result<(), sqlite::Error> {
    let headers = site
        .header_config
        .as_ref()
        .map(|config| config.extra_headers.iter().map(|header| format!("{}={}", header.key, header.value)).collect::<Vec<_>>().join(","))
        .unwrap_or_default();
    let hostnames = site.hostnames.join(",");
    let handlers = site.request_handlers.iter().map(|handler| handler.id.as_str()).collect::<Vec<_>>().join(",");
    let rewrites = site.rewrite_config.as_ref().map(|config| config.rewrite_functions.join(",")).unwrap_or_default();

    // An update must not delete the row, since that would cascade to binding_sites.
    let mut statement = connection.prepare(
        "INSERT INTO sites (id, is_default, is_enabled, hostnames, tls_cert_path, tls_cert_content, \
             tls_key_path, tls_key_content, request_handlers, rewrite_functions, access_log_file, \
             extra_headers, tls_automatic_enabled, force_tls, force_tls_port, canonical_host, \
             is_short_lived_caches_allowed, file_cache_is_enabled, file_cache_cache_item_size, \
             file_cache_max_size_per_file, file_cache_max_item_lifetime, http_caching_is_enabled, rewrite_is_enabled, header_is_enabled, \
             rate_limit_is_enabled, site_rate_limit, ip_rate_limit) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
             is_default=excluded.is_default, is_enabled=excluded.is_enabled, hostnames=excluded.hostnames, \
             tls_cert_path=excluded.tls_cert_path, tls_cert_content=excluded.tls_cert_content, \
             tls_key_path=excluded.tls_key_path, tls_key_content=excluded.tls_key_content, \
             request_handlers=excluded.request_handlers, rewrite_functions=excluded.rewrite_functions, \
             access_log_file=excluded.access_log_file, \
             extra_headers=excluded.extra_headers, tls_automatic_enabled=excluded.tls_automatic_enabled, \
             force_tls=excluded.force_tls, force_tls_port=excluded.force_tls_port, canonical_host=excluded.canonical_host, \
             is_short_lived_caches_allowed=excluded.is_short_lived_caches_allowed, file_cache_is_enabled=excluded.file_cache_is_enabled, \
             file_cache_cache_item_size=CASE WHEN excluded.file_cache_is_enabled = 1 THEN excluded.file_cache_cache_item_size ELSE sites.file_cache_cache_item_size END, \
             file_cache_max_size_per_file=CASE WHEN excluded.file_cache_is_enabled = 1 THEN excluded.file_cache_max_size_per_file ELSE sites.file_cache_max_size_per_file END, \
             file_cache_max_item_lifetime=CASE WHEN excluded.file_cache_is_enabled = 1 THEN excluded.file_cache_max_item_lifetime ELSE sites.file_cache_max_item_lifetime END, \
             http_caching_is_enabled=excluded.http_caching_is_enabled, \
             rewrite_is_enabled=excluded.rewrite_is_enabled, header_is_enabled=excluded.header_is_enabled, \
             rate_limit_is_enabled=excluded.rate_limit_is_enabled, site_rate_limit=excluded.site_rate_limit, ip_rate_limit=excluded.ip_rate_limit",
    )?;
    statement.bind((1, site.id.as_str()))?;
    statement.bind((2, site.is_default as i64))?;
    statement.bind((3, site.is_enabled as i64))?;
    statement.bind((4, hostnames.as_str()))?;
    statement.bind((5, site.tls_cert_path.as_str()))?;
    statement.bind((6, site.tls_cert_content.as_str()))?;
    statement.bind((7, site.tls_key_path.as_str()))?;
    statement.bind((8, site.tls_key_content.as_str()))?;
    statement.bind((9, handlers.as_str()))?;
    statement.bind((10, rewrites.as_str()))?;
    statement.bind((11, site.access_log_config.as_ref().map(|config| config.file_path.as_str())))?;
    statement.bind((12, headers.as_str()))?;
    statement.bind((13, site.tls_automatic_enabled as i64))?;
    statement.bind((14, site.force_tls as i64))?;
    statement.bind((15, site.force_tls_port as i64))?;
    statement.bind((16, site.canonical_host.as_str()))?;
    let default_file_cache = FileCache::new();
    let file_cache = site.file_cache_config.as_ref().unwrap_or(&default_file_cache);
    let sqlite_integer = |value: u64| i64::try_from(value).map_err(|e| load_error(e.to_string()));
    statement.bind((17, site.short_caches_config.is_some() as i64))?;
    statement.bind((18, site.file_cache_config.is_some() as i64))?;
    statement.bind((19, sqlite_integer(file_cache.cache_item_size)?))?;
    statement.bind((20, sqlite_integer(file_cache.cache_max_size_per_file)?))?;
    statement.bind((21, sqlite_integer(file_cache.max_item_lifetime)?))?;
    statement.bind((22, site.http_caching_config.is_some() as i64))?;
    statement.bind((23, site.rewrite_config.is_some() as i64))?;
    statement.bind((24, site.header_config.is_some() as i64))?;
    let rate_limit = site.rate_limit_config.as_ref();
    statement.bind((25, rate_limit.is_some() as i64))?;
    statement.bind((26, rate_limit.map_or(0, |config| config.site_rate_limit) as i64))?;
    statement.bind((27, rate_limit.map_or(0, |config| config.ip_rate_limit) as i64))?;
    statement.next()?;
    Ok(())
}

pub fn save_site_handlers(connection: &Connection, site: &Site) -> Result<(), String> {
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

pub fn delete_site_handlers(connection: &Connection, site_id: &str) -> Result<(), String> {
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

pub fn save_proxy_processor(connection: &Connection, processor: &ProxyProcessor) -> Result<(), String> {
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

pub fn save_php_processor(connection: &Connection, processor: &PHPProcessor) -> Result<(), String> {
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

pub fn save_static_file_processor(connection: &Connection, processor: &StaticFileProcessor) -> Result<(), String> {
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

pub fn save_request_handler(connection: &Connection, handler: &RequestHandler) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::request_handlers::processors::proxy_processor::ProxyProcessorRewrite;

    fn connection() -> Connection {
        let connection = sqlite::open(":memory:").unwrap();
        for sql in crate::database::database_schema::DatabaseSchema::new().init_sql {
            connection.execute(sql).unwrap();
        }
        connection
    }

    #[test]
    fn site_rate_limits_round_trip_through_database() {
        let connection = connection();
        let mut site = Site::new();
        site.rate_limit_config = Some(RateLimitConfig {
            site_rate_limit: 37,
            ip_rate_limit: 11,
        });

        save_site_to_db(&site, &connection).unwrap();
        assert_eq!(load_sites_from_db(&connection).unwrap()[0].rate_limit_config, site.rate_limit_config);

        site.rate_limit_config = Some(RateLimitConfig::default());
        save_site_to_db(&site, &connection).unwrap();
        assert_eq!(load_sites_from_db(&connection).unwrap()[0].rate_limit_config, site.rate_limit_config);

        site.rate_limit_config = None;
        save_site_to_db(&site, &connection).unwrap();
        assert_eq!(load_sites_from_db(&connection).unwrap()[0].rate_limit_config, None);
    }

    #[test]
    fn loads_ordered_handlers_and_all_processor_fields() {
        let connection = connection();
        let mut static_processor = StaticFileProcessor::new("C:\\WebRoot".into(), vec!["Index.HTML".into(), "index.php".into()]);
        static_processor.id = "static'processor".into();
        let mut php = PHPProcessor::new();
        php.served_by_type = "win-php-cgi".into();
        php.php_cgi_handler_id = "cgi-id".into();
        php.fastcgi_ip_and_port = "127.0.0.1:9000".into();
        php.request_timeout = 41;
        php.local_web_root = "C:\\PHP".into();
        php.fastcgi_web_root = "/remote/PHP".into();
        php.server_software_spoof = "Custom".into();
        let mut proxy = ProxyProcessor::new();
        proxy.proxy_type = "http".into();
        proxy.upstream_servers = vec!["http://Example.com/Case".into(), "https://Other.example".into()];
        proxy.load_balancing_strategy = "round_robin".into();
        proxy.timeout_seconds = 42;
        proxy.health_check_path = "/Health".into();
        proxy.health_check_interval_seconds = 43;
        proxy.health_check_timeout_seconds = 44;
        proxy.url_rewrites = vec![ProxyProcessorRewrite {
            from: "/Old".into(),
            to: "/New".into(),
            is_case_insensitive: true,
        }];
        proxy.preserve_host_header = true;
        proxy.forced_host_header = "Example.com".into();
        proxy.verify_tls_certificates = false;

        let mut site = Site::new();
        site.request_handlers = vec![
            RequestHandler {
                id: "handler'proxy".into(),
                is_enabled: false,
                name: "Proxy".into(),
                processor: Processor::Proxy(proxy),
                url_match: vec!["/API*".into()],
            },
            RequestHandler {
                id: "handler-php".into(),
                is_enabled: true,
                name: "PHP".into(),
                processor: Processor::Php(php),
                url_match: vec!["*.PHP".into()],
            },
            RequestHandler {
                id: "handler-static".into(),
                is_enabled: true,
                name: "Static".into(),
                processor: Processor::Static(static_processor),
                url_match: vec!["*".into()],
            },
        ];
        site.save_in_connection(&connection, true).unwrap();
        let mut empty_site = Site::new();
        empty_site.hostnames = vec!["empty.example".into()];
        empty_site.save_in_connection(&connection, true).unwrap();

        let loaded = load_sites_from_db(&connection).unwrap();
        let loaded_site = loaded.iter().find(|loaded_site| loaded_site.id == site.id).unwrap();
        assert_eq!(serde_json::to_value(&loaded_site.request_handlers).unwrap(), serde_json::to_value(&site.request_handlers).unwrap());
        assert!(loaded.iter().find(|loaded_site| loaded_site.id == empty_site.id).unwrap().request_handlers.is_empty());
    }

    #[test]
    fn rejects_broken_handler_and_processor_references() {
        let connection = connection();
        connection.execute("INSERT INTO sites (id, request_handlers) VALUES ('site', 'missing')").unwrap();
        assert!(load_sites_from_db(&connection).unwrap_err().to_string().contains("Request handler not found: missing"));

        connection
            .execute("INSERT INTO request_handler (id, processor_type, processor_id) VALUES ('missing', 'unknown', 'proc')")
            .unwrap();
        assert!(load_sites_from_db(&connection).unwrap_err().to_string().contains("Unknown processor type"));

        for processor_type in ["static", "php", "proxy"] {
            connection
                .execute(format!("UPDATE request_handler SET processor_type = '{}' WHERE id = 'missing'", processor_type))
                .unwrap();
            assert!(load_sites_from_db(&connection).unwrap_err().to_string().contains("processor not found: proc"));
        }
    }

    #[test]
    fn rejects_invalid_proxy_data_and_php_timeout() {
        let connection = connection();
        connection.execute("INSERT INTO sites (id, request_handlers) VALUES ('site', 'handler')").unwrap();
        connection
            .execute("INSERT INTO request_handler (id, processor_type, processor_id) VALUES ('handler', 'proxy', 'proc')")
            .unwrap();
        connection.execute("INSERT INTO proxy_processors (id, url_rewrites) VALUES ('proc', 'not json')").unwrap();
        assert!(load_sites_from_db(&connection).unwrap_err().to_string().contains("Invalid URL rewrites"));
        connection
            .execute("UPDATE proxy_processors SET url_rewrites = '[]', timeout_seconds = 65536 WHERE id = 'proc'")
            .unwrap();
        assert!(load_sites_from_db(&connection).unwrap_err().to_string().contains("Invalid proxy timeout"));
        connection.execute("UPDATE request_handler SET processor_type = 'php' WHERE id = 'handler'").unwrap();
        connection.execute("INSERT INTO php_processors (id, request_timeout) VALUES ('proc', -1)").unwrap();
        assert!(load_sites_from_db(&connection).unwrap_err().to_string().contains("Invalid PHP request timeout"));
    }
}
