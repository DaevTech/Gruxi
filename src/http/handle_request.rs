use crate::admin_portal::http_admin_api::handle_api_routes;
use crate::compression::response_compression::maybe_compress_response;
use crate::core::monitoring::get_monitoring_state;
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::{AdminApiError, GruxiErrorKind, TelemetryApiError};
use crate::http::http_util::normalize_routing_path;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::http::request_response::request_validation::validate_request;
use crate::logging::access_log_entry::AccessLogEntry;
use crate::runtime::binding_manager::BindingRuntime;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::runtime::site_manager::{SiteRuntime, get_site_manager};
use crate::telemetry::http_telemetry_api::handle_telemetry_routes;
use crate::{debug, trace};
use hyper::header::HeaderValue;
use std::sync::Arc;

// Entry point to handle request, as we need to do post-processing, like access logging etc
pub async fn handle_request(mut gruxi_request: GruxiRequest, binding_runtime: Arc<BindingRuntime>) -> Result<GruxiResponse, GruxiError> {
    debug!(
        "Received request: method={}, version={}, path={}, body_size_hint={}",
        gruxi_request.get_http_method(),
        gruxi_request.get_http_version(),
        gruxi_request.get_path(),
        gruxi_request.get_body_size()
    );

    if !gruxi_request.has_valid_authority() {
        debug!("Missing or invalid request authority");
        get_monitoring_state().increment_requests_served(&binding_runtime.binding.id);
        return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::BAD_REQUEST.as_u16()));
    }

    let site_manager = get_site_manager();
    let hostname = gruxi_request.get_hostname();

    let site_runtime = match site_manager.get_site_for_request(&binding_runtime.binding.id, hostname) {
        Ok(site_runtime) => site_runtime,
        Err(_) => {
            get_monitoring_state().increment_requests_served(&binding_runtime.binding.id);

            if hostname.is_empty() {
                trace!("No hostname provided in request on binding ID: '{}'", &binding_runtime.binding.id);
                return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::BAD_REQUEST.as_u16()));
            }
            trace!("No matching site found for hostname: '{}' on binding ID: '{}'", &hostname, &binding_runtime.binding.id);
            return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16()));
        }
    };

    // Count the request in monitoring
    if binding_runtime.should_be_monitored {
        get_monitoring_state().increment_requests_served_with_site(&binding_runtime.binding.id, &site_runtime.site.id);
    }

    Ok(handle_matched_site_request(&mut gruxi_request, &binding_runtime, &site_runtime).await)
}

async fn handle_matched_site_request(gruxi_request: &mut GruxiRequest, binding_runtime: &Arc<BindingRuntime>, site_runtime: &SiteRuntime) -> GruxiResponse {
    let mut response = handle_site_request(gruxi_request, binding_runtime, site_runtime).await;

    // Add any extra headers configured for the site to the response
    for (name, value) in &site_runtime.extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }

    if matches!(gruxi_request.get_http_version(), "HTTP/1.0" | "HTTP/1.1") && (gruxi_request.body_failed() || response.get_status() == 413) {
        response.headers_mut().insert(hyper::header::CONNECTION, HeaderValue::from_static("close"));
    }
    if gruxi_request.get_http_method() == "HEAD" {
        response.omit_head_body();
    }

    if site_runtime.site.access_log_config.is_some() {
        let entry = AccessLogEntry {
            site_id: site_runtime.site.id.clone(),
            log_time: jiff::Timestamp::now(),
            status_code: response.get_status(),
            response_size: 0,
            remote_ip: gruxi_request.get_remote_ip(),
            http_method: gruxi_request.get_http_method().to_string(),
            path: gruxi_request.get_path().to_string(),
            http_version: gruxi_request.get_http_version(),
        };
        response.log_access(entry);
    }

    response
}

async fn handle_site_request(gruxi_request: &mut GruxiRequest, binding_runtime: &Arc<BindingRuntime>, site_runtime: &SiteRuntime) -> GruxiResponse {
    let site = &site_runtime.site;

    trace!("Matched site for binding {}: {:?}", binding_runtime.binding.id, site);

    // Consider rate limiting for the request
    if let Some(rate_limiter) = &site.rate_limiter {
        if let Err(retry_after_seconds) = rate_limiter.is_request_allowed(gruxi_request.get_remote_ip()) {
            let mut response = GruxiResponse::new_empty_with_status(hyper::StatusCode::TOO_MANY_REQUESTS.as_u16());
            response
                .headers_mut()
                .insert(hyper::header::RETRY_AFTER, HeaderValue::from_str(&retry_after_seconds.to_string()).unwrap());
            return response;
        }
    }

    // Validate the request
    if let Err(gruxi_response) = validate_request(gruxi_request, &binding_runtime.binding, site).await {
        return gruxi_response;
    }

    // Handle special case for OPTIONS * request, which is stupid but valid
    if gruxi_request.get_http_method() == "OPTIONS" && gruxi_request.get_path() == "*" {
        // Special case for OPTIONS * request
        let mut resp = GruxiResponse::new_empty_with_status(hyper::StatusCode::OK.as_u16());
        resp.headers_mut()
            .insert("Allow", HeaderValue::from_static("GET, HEAD, POST, PUT, DELETE, OPTIONS, TRACE, CONNECT, PATCH"));
        return resp;
    }

    let mut response = match dispatch_site_request(gruxi_request, binding_runtime, site_runtime).await {
        Ok(Some(response)) => response,
        Ok(None) => {
            trace!("No request handler matched for URL path: {}", gruxi_request.get_path());
            return GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16());
        }
        Err(error) => GruxiResponse::new_empty_with_status(error.get_http_status_code()),
    };

    // Consider gzipping content if not already gzipped
    let core_config = get_configuration_manager().get_core().load();
    if core_config.gzip.is_enabled {
        maybe_compress_response(gruxi_request, &mut response, site.short_caches_config.is_some(), &site.file_cache).await;
    }

    if gruxi_request.get_http_method() == "OPTIONS" && !response.headers().contains_key(hyper::header::ALLOW) {
        response
            .headers_mut()
            .insert(hyper::header::ALLOW, HeaderValue::from_static("GET, HEAD, POST, PUT, DELETE, OPTIONS, TRACE, CONNECT, PATCH"));
    }

    response
}

async fn dispatch_site_request(request: &mut GruxiRequest, binding: &Arc<BindingRuntime>, runtime: &SiteRuntime) -> Result<Option<GruxiResponse>, GruxiError> {
    let site = &runtime.site;
    if binding.binding.is_telemetry {
        match handle_telemetry_routes(request, site, binding).await {
            Err(GruxiError {
                kind: GruxiErrorKind::TelemetryApi(TelemetryApiError::NoRouteMatched),
                ..
            }) => {}
            result => return result.map(Some),
        }
    }

    if binding.binding.is_admin {
        match handle_api_routes(request, site, binding).await {
            Err(GruxiError {
                kind: GruxiErrorKind::AdminApi(AdminApiError::NoRouteMatched),
                ..
            }) => {}
            result => return result.map(Some),
        }
    }

    let uri = request.get_uri_struct().clone();
    let routing_path = normalize_routing_path(uri.path());
    for handler in &site.request_handlers {
        if handler.is_enabled
            && handler.matches_url(&routing_path)
            && let Some(response) = handler.handle_request(request, site, binding, &runtime.processors).await?
        {
            return Ok(Some(response));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        binding::Binding,
        header::{HeaderConfig, HeaderKV},
        rate_limit::RateLimitConfig,
        request_handler::{Processor, RequestHandler},
        site::Site,
    };
    use crate::http::request_handlers::processors::{php_processor::PHPProcessor, proxy_processor::ProxyProcessor, static_files_processor::StaticFileProcessor};
    use futures::FutureExt;
    use hyper::body::Bytes;
    use hyper::{Request, Version};
    use hyper_util::rt::TokioIo;
    use std::{convert::Infallible, path::PathBuf, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
        net::TcpListener,
        time::timeout,
    };

    struct WebRoot {
        dir: PathBuf,
        file: PathBuf,
    }

    impl WebRoot {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("gruxi-dispatch-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let file = dir.join(name);
            std::fs::write(&file, b"fixture").unwrap();
            Self { dir, file }
        }
    }

    impl Drop for WebRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.file);
            let _ = std::fs::remove_dir(&self.dir);
        }
    }

    fn php_handler(root: &std::path::Path, upstream: &TcpListener) -> Processor {
        let mut processor = PHPProcessor::new();
        processor.local_web_root = root.to_str().unwrap().to_string();
        processor.fastcgi_ip_and_port = upstream.local_addr().unwrap().to_string();
        processor.request_timeout = 1;
        Processor::Php(processor)
    }

    fn site_with_processors(processors: impl IntoIterator<Item = Processor>) -> SiteRuntime {
        let mut site = Site::new();
        site.request_handlers = processors.into_iter().map(|processor| RequestHandler { processor, ..RequestHandler::new() }).collect();
        SiteRuntime::new(site)
    }

    fn serve_site(runtime: SiteRuntime) -> (DuplexStream, tokio::task::JoinHandle<Result<(), hyper::Error>>) {
        let (client, server) = tokio::io::duplex(4096);
        let runtime = Arc::new(runtime);
        let binding = Arc::new(BindingRuntime::new(Binding::new()));
        let service = hyper::service::service_fn(move |request| {
            let runtime = runtime.clone();
            let binding = binding.clone();
            async move {
                let mut request = GruxiRequest::from_hyper(request);
                request.set_remote_ip("192.0.2.1:1234".parse().unwrap());
                let response = handle_matched_site_request(&mut request, &binding, &runtime).await;
                Ok::<_, Infallible>(response.into_hyper())
            }
        });
        let server = tokio::spawn(hyper::server::conn::http1::Builder::new().half_close(true).serve_connection(TokioIo::new(server), service));
        (client, server)
    }

    async fn assert_wire_status(client: &mut DuplexStream, status: u16) {
        let mut response = Vec::new();
        timeout(Duration::from_secs(5), client.read_to_end(&mut response)).await.unwrap().unwrap();
        assert!(response.starts_with(format!("HTTP/1.1 {status} ").as_bytes()), "{}", String::from_utf8_lossy(&response));
    }

    #[tokio::test]
    async fn rate_limited_response_includes_retry_after_and_site_headers() {
        for (site_rate_limit, ip_rate_limit) in [(1, 0), (0, 1), (1, 1)] {
            let mut site = Site::new();
            site.rate_limit_config = Some(RateLimitConfig { site_rate_limit, ip_rate_limit });
            site.header_config = Some(HeaderConfig {
                extra_headers: vec![HeaderKV {
                    key: "Access-Control-Allow-Origin".into(),
                    value: "*".into(),
                }],
            });
            site.init();
            let (mut client, server) = serve_site(SiteRuntime::new(site));
            client
                .write_all(
                    b"OPTIONS * HTTP/1.1\r\nHost: example.com\r\n\r\n\
                  OPTIONS * HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();

            let mut bytes = Vec::new();
            timeout(Duration::from_secs(5), client.read_to_end(&mut bytes)).await.unwrap().unwrap();
            server.await.unwrap().unwrap();
            let response = String::from_utf8(bytes).unwrap().to_ascii_lowercase();
            let mut messages = response.split("\r\n\r\n");
            assert!(messages.next().unwrap().starts_with("http/1.1 200 "));
            let rejected = messages.next().unwrap();
            assert!(rejected.starts_with("http/1.1 429 "), "{response}");
            assert!(rejected.lines().any(|line| line == "retry-after: 1"), "{response}");
            assert!(rejected.lines().any(|line| line == "access-control-allow-origin: *"), "{response}");
        }
    }

    async fn reply_once(listener: TcpListener, response: &[u8]) {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert_ne!(stream.read(&mut [0; 1024]).await.unwrap(), 0);
        stream.write_all(response).await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_upload_never_connects_to_fastcgi() {
        let web_root = WebRoot::new("index.php");
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut client, server) = serve_site(site_with_processors([php_handler(&web_root.dir, &upstream)]));
        client
            .write_all(b"POST /index.php HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 8\r\n\r\na")
            .await
            .unwrap();
        client.shutdown().await.unwrap();

        assert_wire_status(&mut client, 400).await;
        server.await.unwrap().unwrap();
        assert!(upstream.accept().now_or_never().is_none());
    }

    #[tokio::test]
    async fn proxy_failures_never_connect_to_a_later_handler() {
        let web_root = WebRoot::new("index.php");
        let fallback = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let disconnected = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let disconnected_addr = disconnected.local_addr().unwrap();
        let disconnected_server = tokio::spawn(reply_once(disconnected, b""));
        let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let invalid = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let invalid_addr = invalid.local_addr().unwrap();
        let invalid_server = tokio::spawn(reply_once(invalid, b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\n\r\n"));

        for (addr, status) in [(disconnected_addr, 502), (stalled.local_addr().unwrap(), 504), (invalid_addr, 502)] {
            let mut proxy = ProxyProcessor::new();
            proxy.upstream_servers = vec![format!("http://{addr}")];
            proxy.health_check_path.clear();
            proxy.timeout_seconds = 1;
            let (mut client, server) = serve_site(site_with_processors([Processor::Proxy(proxy), php_handler(&web_root.dir, &fallback)]));
            client.write_all(b"GET /index.php HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();

            assert_wire_status(&mut client, status).await;
            server.await.unwrap().unwrap();
            assert!(fallback.accept().now_or_never().is_none(), "later handler connected after proxy failure at {addr}");
        }
        disconnected_server.await.unwrap();
        invalid_server.await.unwrap();
    }

    #[tokio::test]
    async fn missing_files_fall_through_to_the_next_handler() {
        let web_root = WebRoot::new("sample.txt");
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let missing_root = web_root.dir.join("missing");
        let static_handler = |root: &std::path::Path| Processor::Static(StaticFileProcessor::new(root.to_str().unwrap().to_string(), vec![]));
        let runtime = site_with_processors([static_handler(&missing_root), php_handler(&missing_root, &upstream), static_handler(&web_root.dir)]);
        let binding = Arc::new(BindingRuntime::new(Binding::new()));
        let request = Request::builder().uri("/sample.txt").header("Host", "localhost").body(Bytes::new()).unwrap();

        let mut response = handle_site_request(&mut GruxiRequest::new(request), &binding, &runtime).await;
        assert_eq!(response.get_status(), 200);
        assert_eq!(response.get_body_bytes().await, Bytes::from_static(b"fixture"));
        assert!(upstream.accept().now_or_never().is_none());
    }

    #[tokio::test]
    async fn a_blocked_static_file_ends_dispatch() {
        let web_root = WebRoot::new("index.php");
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let static_handler = Processor::Static(StaticFileProcessor::new(web_root.dir.to_str().unwrap().to_string(), vec![]));
        let runtime = site_with_processors([static_handler, php_handler(&web_root.dir, &upstream)]);
        let binding = Arc::new(BindingRuntime::new(Binding::new()));
        let request = Request::builder().uri("/index.php").header("Host", "localhost").body(Bytes::new()).unwrap();

        let response = handle_site_request(&mut GruxiRequest::new(request), &binding, &runtime).await;
        assert_eq!(response.get_status(), 404);
        assert!(upstream.accept().now_or_never().is_none());
    }

    #[tokio::test]
    async fn http2_authority_disagreement_is_rejected_before_routing() {
        let binding = Arc::new(BindingRuntime::new(Binding::new()));
        for host in ["other.test", "routed.test:8443"] {
            let request = Request::builder().version(Version::HTTP_2).uri("https://routed.test/").header("Host", host).body(Bytes::new()).unwrap();
            let response = handle_request(GruxiRequest::new(request), binding.clone()).await.unwrap();
            assert_eq!(response.get_status(), 400);
        }

        let request = Request::builder()
            .version(Version::HTTP_2)
            .uri("https://routed.test/")
            .header("Host", "ROUTED.test:443")
            .body(Bytes::new())
            .unwrap();
        let request = GruxiRequest::new(request);
        assert!(request.has_valid_authority());
        assert_eq!(request.get_hostname(), "routed.test");
        assert_eq!(request.get_original_host(), "routed.test");
    }

    #[test]
    fn validates_host_fields_before_using_an_http11_request_target() {
        let build = || Request::builder().version(Version::HTTP_11).uri("http://routed.test/");
        let missing = build().body(Bytes::new()).unwrap();
        let duplicate = build().header("Host", "routed.test").header("Host", "routed.test").body(Bytes::new()).unwrap();
        let invalid = build().header("Host", "[::1]suffix:80").body(Bytes::new()).unwrap();
        for request in [missing, duplicate, invalid] {
            assert!(!GruxiRequest::new(request).has_valid_authority());
        }

        let hostless = Request::builder().version(Version::HTTP_10).uri("/").body(Bytes::new()).unwrap();
        assert!(GruxiRequest::new(hostless).has_valid_authority());
    }
}
