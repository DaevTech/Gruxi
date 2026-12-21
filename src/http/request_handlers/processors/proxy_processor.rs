use crate::error;
use crate::http::client::http_client::get_http_client;
use crate::http::http_util::remove_hop_by_hop_headers;
use crate::http::request_handlers::processors::processor_manager::ProcessorManager;
use crate::http::request_response::{body_error::box_err, idle_body::IdleBody, request_upload::UploadState};
use crate::logging::logging_util::log_upstream_failure;
use crate::runtime::binding_manager::BindingRuntime;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::{
    config::site::Site,
    debug,
    error::{
        gruxi_error::GruxiError,
        gruxi_error_enums::{GruxiErrorKind, ProxyProcessorError},
    },
    http::{
        request_handlers::{
            processor_trait::ProcessorTrait,
            processors::load_balancers::{load_balancer::LoadBalancerImpl, round_robin::RoundRobin},
        },
        request_response::{gruxi_request::GruxiRequest, gruxi_response::GruxiResponse},
    },
    trace, warn,
};
use http::{HeaderName, HeaderValue};
use http_body_util::BodyExt;
use hyper::Response;
use hyper::Version;
use hyper::body::{Bytes, Frame};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;
use uuid::Uuid;

const UPSTREAM_BODY_IDLE: Duration = Duration::from_secs(30);

fn clean_proxy_trailers(mut frame: Frame<Bytes>, connection_fields: &[HeaderName], is_request: bool) -> Frame<Bytes> {
    if let Some(trailers) = frame.trailers_mut() {
        remove_hop_by_hop_headers(trailers, false, false);
        for name in connection_fields {
            trailers.remove(name);
        }
        if is_request {
            trailers.remove(http::header::HOST);
            GruxiRequest::strip_forwarding_headers(trailers);
        }
    }
    frame
}

fn streaming_proxy_response(response: Response<hyper::body::Incoming>, upload: Option<Arc<UploadState>>, connection_fields: Vec<HeaderName>) -> GruxiResponse {
    GruxiResponse::from_streaming(response.map(|body| {
        let mut body = IdleBody::new(body, UPSTREAM_BODY_IDLE);
        if let Some(upload) = upload {
            body = body.cancel_on(async move { box_err(upload.wait_failed().await) });
        }
        body.map_frame(move |frame| clean_proxy_trailers(frame, &connection_fields, false)).boxed()
    }))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProxyProcessorRewrite {
    pub from: String,
    pub to: String,
    pub is_case_insensitive: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProxyProcessor {
    pub id: String,         // Unique identifier for the processor
    pub proxy_type: String, // e.g., "http", for further extension
    // HTTP Proxy specific settings
    pub upstream_servers: Vec<String>,   // List of upstream servers e.g., ["http://server1:8080", "https://server2:8080"]
    pub load_balancing_strategy: String, // e.g., "round_robin" only for now
    pub timeout_seconds: u16,            // Timeout for upstream requests, in seconds
    // Health check settings
    pub health_check_path: String,          // Path to use for health checks, if empty, we dont do health checks
    pub health_check_interval_seconds: u32, // Interval between health checks, in seconds
    pub health_check_timeout_seconds: u32,  // Timeout for health check requests, in seconds
    // Url rewrite rules
    pub url_rewrites: Vec<ProxyProcessorRewrite>, // URL rewrite rules - Rewrites on entire URL
    // Host header handling
    pub preserve_host_header: bool, // Whether to preserve the Host header to match the original request, normally not recommended for upstream servers
    pub forced_host_header: String, // If set, this host header will be used instead of the original request's Host header, disregarding preserve_host_header - normally not recommended for normal use
    // SSL/TLS settings
    pub verify_tls_certificates: bool, // Whether to verify TLS certificates (set to false for self-signed certs)
}

impl Default for ProxyProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyProcessor {
    pub fn new() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            proxy_type: "http".to_string(),
            upstream_servers: Vec::new(),
            load_balancing_strategy: "round_robin".to_string(),
            timeout_seconds: 30,
            health_check_path: "/health".to_string(),
            health_check_interval_seconds: 60,
            health_check_timeout_seconds: 5,
            url_rewrites: Vec::new(),
            preserve_host_header: false,
            forced_host_header: "".to_string(),
            verify_tls_certificates: true,
        }
    }

    pub fn apply_url_rewrites(&self, original_url: &str) -> String {
        // Process the URI through the rewrite rules
        let mut url = original_url.to_string();

        for rewrite in &self.url_rewrites {
            if rewrite.is_case_insensitive {
                url = Self::replace_case_insensitive(&url, &rewrite.from, &rewrite.to);
            } else {
                url = url.replace(&rewrite.from, &rewrite.to);
            }
        }

        url
    }

    // Case-insensitive replacement using char-based iteration to avoid
    // panics when lowercasing changes byte length (e.g. ẞ → ß, İ → i).
    fn replace_case_insensitive(s: &str, from: &str, to: &str) -> String {
        if from.is_empty() {
            return s.to_string();
        }

        let from_len = from.chars().flat_map(char::to_lowercase).count();
        let mut result = String::with_capacity(s.len());
        let mut remaining = s;

        let is_ascii = s.is_ascii() && from.is_ascii();
        while let Some(first) = remaining.chars().next() {
            let end = if is_ascii {
                remaining.get(..from_len).filter(|part| part.eq_ignore_ascii_case(from)).map(str::len)
            } else {
                // Match the same number of input characters as there are lowercased pattern characters.
                let end = remaining.char_indices().nth(from_len).map(|(index, _)| index).unwrap_or(remaining.len());
                let candidate = &remaining[..end];
                (candidate.chars().count() == from_len && candidate.chars().flat_map(char::to_lowercase).eq(from.chars().flat_map(char::to_lowercase))).then_some(end)
            };

            if let Some(end) = end {
                result.push_str(to);
                remaining = &remaining[end..];
            } else {
                result.push(first);
                remaining = &remaining[first.len_utf8()..];
            }
        }

        result
    }

    fn clean_hop_by_hop_headers_in_response<B>(response: &mut Response<B>, allow_upgrade: bool, is_head: bool) -> Vec<HeaderName> {
        let status = response.status();
        let preserve_content_length = (is_head && !status.is_informational() && status != hyper::StatusCode::NO_CONTENT) || status == hyper::StatusCode::NOT_MODIFIED;
        remove_hop_by_hop_headers(response.headers_mut(), allow_upgrade, preserve_content_length)
    }

    pub fn get_load_balancer_service(&self) -> impl LoadBalancerImpl {
        match self.load_balancing_strategy.as_str() {
            "round_robin" => RoundRobin::new(
                self.upstream_servers.clone(),
                self.health_check_path.clone(),
                self.health_check_timeout_seconds as u64,
                self.health_check_interval_seconds as u64,
                self.verify_tls_certificates,
            ),
            _ => {
                error!(
                    "Unsupported load balancing strategy: '{}' in proxy processor: {}. Falling back to round_robin.",
                    self.load_balancing_strategy, self.id
                );
                RoundRobin::new(
                    self.upstream_servers.clone(),
                    self.health_check_path.clone(),
                    self.health_check_timeout_seconds as u64,
                    self.health_check_interval_seconds as u64,
                    self.verify_tls_certificates,
                )
            }
        }
    }
}

impl ProcessorTrait for ProxyProcessor {
    fn initialize(&mut self) {}

    fn sanitize(&mut self) {
        // Clean up upstream server URLs
        self.upstream_servers = self.upstream_servers.iter().map(|url| url.trim().to_string()).filter(|url| !url.is_empty()).collect();

        // Load balancing strategy trim
        self.load_balancing_strategy = self.load_balancing_strategy.trim().to_string();

        // Health check path trim
        self.health_check_path = self.health_check_path.trim().to_string();

        // URL rewrites cleanup
        for rewrite in &mut self.url_rewrites {
            rewrite.from = rewrite.from.trim().to_string();
            rewrite.to = rewrite.to.trim().to_string();
        }

        // Forced host header trim
        self.forced_host_header = self.forced_host_header.trim().to_string();
    }

    fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        if self.proxy_type != "http" {
            errors.push("Unsupported proxy type. Only 'http' is supported.".to_string());
        }

        // There needs to be at least one upstream server
        if self.upstream_servers.is_empty() {
            errors.push("At least one upstream server must be specified.".to_string());
        }

        // All upstream servers must be valid URLs, starting with http:// or https://
        for server in &self.upstream_servers {
            if !server.starts_with("http://") && !server.starts_with("https://") {
                errors.push(format!("Upstream server '{}' is not a valid upstream URL. It must start with 'http://' or 'https://'.", server));
            }
            if server.ends_with("/") {
                errors.push(format!("Upstream server '{}' should not end with a trailing slash '/'.", server));
            }

            // Try to parse the URL
            if server.parse::<hyper::Uri>().is_err() {
                errors.push(format!("Upstream server '{}' is not a valid URL.", server));
            }
        }

        if self.load_balancing_strategy != "round_robin" {
            errors.push("Unsupported load balancing strategy. Only 'Round Robin' is supported.".to_string());
        }

        // Url rewrites validation, must never have empty to or from fields
        for rewrite in &self.url_rewrites {
            if rewrite.from.is_empty() {
                errors.push("URL rewrite 'from' field cannot be empty.".to_string());
            }
            if rewrite.to.is_empty() {
                errors.push("URL rewrite 'to' field cannot be empty.".to_string());
            }
        }

        if self.timeout_seconds == 0 {
            errors.push("Timeout seconds must be greater than zero.".to_string());
        }

        if !self.forced_host_header.is_empty() && HeaderValue::from_str(&self.forced_host_header).is_err() {
            errors.push(format!(
                "Forced host header '{}' contains invalid characters. It must be a valid HTTP header value.",
                self.forced_host_header
            ));
        }

        if !self.health_check_path.is_empty() {
            if !self.health_check_path.starts_with('/') {
                errors.push("Health check path must start with '/', such as '/health' or '/healthcheck/'.".to_string());
            }

            if self.health_check_interval_seconds == 0 {
                errors.push("Health check interval seconds must be greater than zero.".to_string());
            }

            if self.health_check_timeout_seconds == 0 {
                errors.push("Health check timeout seconds must be greater than zero.".to_string());
            }
        }

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }

    async fn handle_request(&self, gruxi_request: &mut GruxiRequest, _site: &Site, binding_runtime: &BindingRuntime, processors: &ProcessorManager) -> Result<GruxiResponse, GruxiError> {
        let core = get_configuration_manager().get_core().load_full();
        self.forward_request(gruxi_request, binding_runtime, processors, &core.server_settings.trusted_proxy_ips).await
    }

    fn get_type(&self) -> String {
        "proxy".to_string()
    }

    fn get_default_pretty_name(&self) -> String {
        "Proxy Processor".to_string()
    }
}

impl ProxyProcessor {
    async fn forward_request(
        &self,
        gruxi_request: &mut GruxiRequest,
        binding_runtime: &BindingRuntime,
        processors: &ProcessorManager,
        trusted_proxy_ips: &[IpAddr],
    ) -> Result<GruxiResponse, GruxiError> {
        trace!("Proxy processor {} handling request", self.id);

        let server_to_handle_request_option = processors.load_balancer_registry.get_next_server(self.id.as_str()).await;
        let server_to_handle_request = match server_to_handle_request_option {
            Some(s) => s,
            None => {
                log_upstream_failure("proxy", &self.id, || {
                    warn!("No upstream servers are currently available for proxy processor {}", self.id);
                }).await;
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::ProxyProcessor(ProxyProcessorError::UpstreamUnavailable)));
            }
        };

        // Rewrite the request URL to point to the upstream server
        let original_uri = gruxi_request.get_path_and_query();

        // Apply any URL rewrites to the path and query only, so the upstream scheme/host cannot be altered
        let rewritten_path = self.apply_url_rewrites(original_uri);
        let rewritten_url = format!("{}{}", server_to_handle_request, rewritten_path);

        // Parse the full upstream URL
        let upstream_uri: hyper::Uri = match rewritten_url.parse() {
            Ok(uri) => uri,
            Err(e) => {
                error!("Could not parse rewritten URL for proxy processor {}: {}", self.id, e);
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::ProxyProcessor(ProxyProcessorError::Internal)));
            }
        };

        // Get the client-side upgrade on the request side
        let client_upgrade = gruxi_request.take_upgrade();

        let allow_upgrade = client_upgrade.is_some() && gruxi_request.get_http_version() == "HTTP/1.1";
        let connection_fields = gruxi_request.clean_hop_by_hop_headers(allow_upgrade);
        gruxi_request.add_forwarded_headers(trusted_proxy_ips);
        gruxi_request.merge_cookie_headers();

        // Get the original request to extract headers and body
        let mut proxy_request = match gruxi_request.get_streaming_http_request() {
            Ok(req) => req.map(|body| body.map_frame(move |frame| clean_proxy_trailers(frame, &connection_fields, true)).boxed()),
            Err(error @ GruxiError { kind: GruxiErrorKind::HttpRequestValidation(_), .. }) => return Err(error),
            Err(_) => {
                error!("Failed to get streaming HTTP request for proxy processor {}", self.id);
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::ProxyProcessor(ProxyProcessorError::Internal)));
            }
        };

        let upload = gruxi_request.forwarded_upload();

        // Update the URI to point to the upstream server (with full URL including scheme/host/port)
        *proxy_request.uri_mut() = upstream_uri;
        // Set the default HTTP version to 1.1 for the upstream request, we can consider making this configurable in the future if needed
        *proxy_request.version_mut() = Version::HTTP_11;

        // Check if we should preserve the host header or remote it to let hyper set it
        if self.forced_host_header.is_empty() {
            if self.preserve_host_header {
                // Explicitly set, as the header is absent for HTTP/2 clients and the client would otherwise use the upstream host
                if let Ok(header_value) = HeaderValue::from_str(&gruxi_request.get_original_host()) {
                    proxy_request.headers_mut().insert(hyper::header::HOST, header_value);
                }
            } else {
                // Removed so the client derives it from the upstream URI
                proxy_request.headers_mut().remove(hyper::header::HOST);
                trace!("Not preserving original Host header for upstream request");
            }
        } else {
            trace!("Using forced Host header for upstream request");
            if let Ok(header_value) = HeaderValue::from_str(&self.forced_host_header) {
                proxy_request.headers_mut().insert(hyper::header::HOST, header_value);
            }
        }

        trace!("Forwarding request to upstream server: processor={}, method={}", self.id, proxy_request.method());
        // Setting the request version does not prevent TLS ALPN from selecting HTTP/2.
        // A classic Upgrade handshake needs a separate HTTP/1.1 connection pool.
        let http_client = get_http_client();
        let requested_upgrade = proxy_request.headers().contains_key(hyper::header::UPGRADE);
        let client = if requested_upgrade {
            http_client.get_http1_client(self.verify_tls_certificates)
        } else {
            http_client.get_client(self.verify_tls_certificates)
        };

        let is_head = proxy_request.method() == http::Method::HEAD;
        let timeout_duration = Duration::from_secs(self.timeout_seconds as u64);
        let response = timeout(timeout_duration, client.request(proxy_request));
        let result = if let Some(upload) = &upload {
            tokio::select! {
                biased;
                error = upload.wait_failed() => return Err(error.into()),
                result = response => {
                    if let Some(error) = upload.error() {
                        return Err(error.into());
                    }
                    result
                }
            }
        } else {
            response.await
        };
        match result {
            Ok(Ok(mut resp)) => {
                // Check if this is a protocol upgrade
                let is_upgrade = resp.status() == hyper::StatusCode::SWITCHING_PROTOCOLS;
                let connection_fields = Self::clean_hop_by_hop_headers_in_response(&mut resp, is_upgrade && requested_upgrade, is_head);
                if is_upgrade {
                    if !resp.headers().contains_key(hyper::header::UPGRADE) {
                        debug!("Upstream returned HTTP 101 without a valid upgrade handshake for proxy processor: {}", self.id);
                        return Err(GruxiError::new_with_kind_only(GruxiErrorKind::ProxyProcessor(ProxyProcessorError::InvalidResponse)));
                    }
                    trace!("Detected WebSocket/protocol upgrade (HTTP 101)");

                    // Get the upstream upgrade from the response extensions
                    let upstream_upgrade = resp.extensions_mut().remove::<hyper::upgrade::OnUpgrade>();

                    match (client_upgrade, upstream_upgrade) {
                        (Some(client_upgrade), Some(upstream_upgrade)) => {
                            let request_path = gruxi_request.get_path().to_owned();
                            // Spawn task to bridge the connections
                            let stop = binding_runtime.stop_binding_token.clone();
                            tokio::spawn(async move {
                                let upgrades = tokio::select! {
                                    _ = stop.cancelled() => return,
                                    result = async { tokio::try_join!(client_upgrade, upstream_upgrade) } => result,
                                };
                                match upgrades {
                                    Ok((client, upstream)) => {
                                        trace!("WebSocket upgrade successful, bridging connections");
                                        // Wrap the upgraded connections with TokioIo to make them compatible with tokio::io
                                        let mut client = TokioIo::new(client);
                                        let mut upstream = TokioIo::new(upstream);
                                        let result = tokio::select! {
                                            _ = stop.cancelled() => return,
                                            result = tokio::io::copy_bidirectional(&mut client, &mut upstream) => result,
                                        };
                                        match result {
                                            Ok((from_client, from_server)) => {
                                                trace!("WebSocket closed. Client→Server: {} bytes, Server→Client: {} bytes", from_client, from_server);
                                            }
                                            // Rustls reports a missing close_notify as UnexpectedEof with a message.
                                            Err(e) if e.kind() == ErrorKind::UnexpectedEof && e.to_string().starts_with("peer closed connection without sending TLS close_notify:") => {
                                                debug!("WebSocket TLS disconnect for {}: {}", request_path, e);
                                            }
                                            Err(e) => {
                                                error!("WebSocket proxy error for {}: {}", request_path, e);
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        error!("Failed to upgrade WebSocket connections for {}: {}", request_path, e);
                                    }
                                }
                            });
                        }
                        _ => {
                            debug!(
                                "Upstream returned HTTP 101 but WebSocket upgrade bridge could not be established (missing client or upstream upgrade handle) for proxy processor: {}",
                                self.id
                            );
                            return Err(GruxiError::new_with_kind_only(GruxiErrorKind::ProxyProcessor(ProxyProcessorError::InvalidResponse)));
                        }
                    }
                }

                // Wrap response in GruxiResponse
                let gruxi_response = if is_upgrade {
                    GruxiResponse::from_hyper(resp)
                } else {
                    streaming_proxy_response(resp, upload, connection_fields)
                };

                Ok(gruxi_response)
            }
            Ok(Err(e)) => {
                log_upstream_failure("proxy", &self.id, || {
                    warn!("Proxy processor {} could not reach upstream: {:?}", self.id, e);
                }).await;
                Err(GruxiError::new_with_kind_only(GruxiErrorKind::ProxyProcessor(ProxyProcessorError::ConnectionFailed)))
            }
            Err(_) => {
                log_upstream_failure("proxy", &self.id, || {
                    warn!("Proxy processor {} timed out reaching upstream after {} seconds", self.id, self.timeout_seconds);
                }).await;
                Err(GruxiError::new_with_kind_only(GruxiErrorKind::ProxyProcessor(ProxyProcessorError::UpstreamTimeout)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::binding::Binding;
    use crate::config::request_handler::{Processor, RequestHandler};
    use crate::config::server_settings::ServerSettings;
    use crate::error::gruxi_error_enums::ProxyProcessorError;
    use crate::http::request_handlers::processors::processor_manager::ProcessorManager;
    use http_body_util::Empty;
    use hyper::body::Bytes;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioExecutor;
    use std::{convert::Infallible, sync::Arc};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    #[tokio::test(start_paused = true)]
    async fn stalled_proxy_body_releases_the_upstream_exchange_after_headers() {
        use http_body_util::StreamBody;
        use hyper::body::Frame;
        use std::sync::Mutex;
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::ReceiverStream;

        let (client, origin) = tokio::io::duplex(512);
        let (frames, source) = mpsc::channel::<Result<Frame<Bytes>, Infallible>>(1);
        frames.send(Ok(Frame::data(Bytes::from_static(b"first")))).await.unwrap();
        let source = Mutex::new(Some(source));
        let service = service_fn(move |_| {
            let body = StreamBody::new(ReceiverStream::new(source.lock().unwrap().take().unwrap()));
            async move { Ok::<_, Infallible>(Response::new(body)) }
        });
        let origin = tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(origin), service));
        let (mut client, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client)).await.unwrap();
        let connection = tokio::spawn(connection);
        let request = hyper::Request::builder().uri("/").header("host", "localhost").body(Empty::<Bytes>::new()).unwrap();
        let upstream = client.send_request(request).await.unwrap();
        let response = streaming_proxy_response(upstream, None, Vec::new());
        assert_eq!(response.get_status(), 200);
        let mut body = response.into_hyper().into_body();
        assert_eq!(body.frame().await.unwrap().unwrap().into_data().unwrap(), "first");

        let start = tokio::time::Instant::now();
        let failure = body.frame().await.unwrap().unwrap_err();
        assert_eq!(failure.downcast_ref::<std::io::Error>().unwrap().kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() >= UPSTREAM_BODY_IDLE);
        timeout(Duration::from_secs(1), frames.closed()).await.unwrap();
        let _ = timeout(Duration::from_secs(1), connection).await.unwrap().unwrap();
        let _ = timeout(Duration::from_secs(1), origin).await.unwrap().unwrap();
    }

    #[test]
    fn head_retains_upstream_content_length() {
        let mut response = Response::builder()
            .header(hyper::header::CONTENT_LENGTH, "1234")
            .header(hyper::header::CONNECTION, "x-hop")
            .header("x-hop", "local")
            .body(())
            .unwrap();
        ProxyProcessor::clean_hop_by_hop_headers_in_response(&mut response, false, true);
        assert_eq!(response.headers()[hyper::header::CONTENT_LENGTH], "1234");
        assert!(!response.headers().contains_key("x-hop"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn proxy_selects_upstream_from_the_site_load_balancer_registry() {
        let mut proxy = ProxyProcessor::new();
        proxy.upstream_servers = vec!["http://127.0.0.1:1".to_string()];
        proxy.health_check_path = String::new();

        let mut site = Site::new();
        let mut handler = RequestHandler::new();
        handler.processor = Processor::Proxy(proxy.clone());
        site.request_handlers = vec![handler];
        let processors = ProcessorManager::from_site(&site);

        let binding_runtime = BindingRuntime::new(Binding::new());

        // A buffered body cannot be streamed upstream, so reaching Internal proves an upstream was selected (otherwise UpstreamUnavailable)
        let request = hyper::Request::builder().uri("/").header("Host", "localhost").body(Bytes::new()).unwrap();
        let mut gruxi_request = GruxiRequest::new(request);
        let error = proxy.handle_request(&mut gruxi_request, &site, &binding_runtime, &processors).await.unwrap_err();
        assert!(matches!(error.kind, GruxiErrorKind::ProxyProcessor(ProxyProcessorError::Internal)), "unexpected error: {:?}", error.kind);
    }

    #[tokio::test]
    async fn proxy_health_checks_use_configured_tls_verification() {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let tls = rustls::ServerConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut proxy = ProxyProcessor::new();
        proxy.upstream_servers = vec![format!("https://{}", upstream.local_addr().unwrap())];

        timeout(Duration::from_secs(5), async {
            {
                let mut verified_balancer = proxy.get_load_balancer_service();
                verified_balancer.check_health();
                let (stream, _) = upstream.accept().await.unwrap();
                assert!(acceptor.accept(stream).await.is_err(), "health check accepted an untrusted certificate");
                while verified_balancer.get_next_server().is_some() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }

            proxy.verify_tls_certificates = false;
            let mut unverified_balancer = proxy.get_load_balancer_service();
            unverified_balancer.check_health();
            let (stream, _) = upstream.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            let service = service_fn(|request: hyper::Request<hyper::body::Incoming>| async move {
                assert_eq!(request.uri().path(), "/health");
                Ok::<_, Infallible>(Response::builder().status(204).body(Empty::<Bytes>::new()).unwrap())
            });
            hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await
                .unwrap();
        })
        .await
        .expect("HTTPS health checks did not complete");
    }

    #[tokio::test]
    async fn recording_upstream_sees_consistent_authority_and_only_trusted_forwarding_chains() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut proxy = ProxyProcessor::new();
        proxy.upstream_servers = vec![format!("http://{}", upstream.local_addr().unwrap())];
        proxy.health_check_path.clear();
        proxy.preserve_host_header = true;

        let (record, mut recorded) = tokio::sync::mpsc::unbounded_channel();
        let upstream_task = tokio::spawn(async move {
            let (stream, _) = upstream.accept().await.unwrap();
            let service = service_fn(|request: hyper::Request<hyper::body::Incoming>| {
                record.send(request.into_parts().0.headers).unwrap();
                async {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(204)
                            .header("connection", "x-upstream-first")
                            .header("connection", "X-Upstream-Second")
                            .header("x-upstream-first", "local")
                            .header("x-upstream-second", "local")
                            .header("trailer", "x-checksum")
                            .header("x-end-to-end", "preserved")
                            .body(Empty::<Bytes>::new())
                            .unwrap(),
                    )
                }
            });
            hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).await.unwrap();
        });

        let mut site = Site::new();
        let mut handler = RequestHandler::new();
        handler.processor = Processor::Proxy(proxy.clone());
        site.request_handlers = vec![handler];
        let processors = ProcessorManager::from_site(&site);
        let binding = BindingRuntime::new(Binding::new());

        timeout(Duration::from_secs(5), async {
            for (trusted_proxy_ips, trusted) in [(vec![], false), (vec!["192.0.2.99".parse().unwrap()], false), (vec!["127.0.0.1".parse().unwrap()], true)] {
                let settings = ServerSettings {
                    trusted_proxy_ips,
                    ..ServerSettings::default()
                };
                let frontend = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut client = TcpStream::connect(frontend.local_addr().unwrap()).await.unwrap();
                let (stream, peer) = frontend.accept().await.unwrap();
                let service = service_fn(|request| async {
                    let mut request = GruxiRequest::from_hyper(request);
                    request.set_remote_ip(peer);
                    request.set_tls_connection(false);
                    assert_eq!(request.get_hostname(), "example.test");
                    assert_eq!(request.get_server_port(), 8080);
                    let response = proxy.forward_request(&mut request, &binding, &processors, &settings.trusted_proxy_ips).await.unwrap();
                    Ok::<_, Infallible>(response.into_hyper())
                });
                let front = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                let exchange = async {
                    client
                        .write_all(
                            b"GET http://example.test:8080/ HTTP/1.1\r\nHost: other.test:9090\r\n\
                        Connection: x-client-first, X-Forwarded-Port\r\nConnection: close, x-client-second\r\n\
                        X-Client-First: local\r\nX-Client-Second: local\r\nTrailer: x-checksum\r\n\
                        Forwarded: for=192.0.2.10\r\nForwarded: for=192.0.2.20\r\n\
                        X-Forwarded-For: 192.0.2.10\r\nX-Forwarded-For: 192.0.2.20\r\n\
                        X-Forwarded-Host: other.test\r\nX-Forwarded-Proto: https\r\nX-Forwarded-Port: 9090\r\nX-Real-IP: 192.0.2.10\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    let headers = read_response_headers(&mut tokio::io::BufReader::new(&mut client), "HTTP/1.1 204").await;
                    assert!(headers.contains("x-end-to-end: preserved"));
                    assert!(!headers.contains("x-upstream-"));
                    assert!(!headers.contains("\r\ntrailer:"));
                };
                let (result, ()) = tokio::join!(front, exchange);
                result.unwrap();

                let headers = recorded.recv().await.unwrap();
                for name in ["connection", "x-client-first", "x-client-second", "trailer", "x-forwarded-port", "x-real-ip"] {
                    assert!(!headers.contains_key(name), "unexpected upstream header: {name}");
                }
                assert_eq!(headers["host"], "example.test:8080");
                assert_eq!(headers["x-forwarded-host"], "example.test:8080");
                assert_eq!(headers["x-forwarded-proto"], "http");
                let forwarded = "for=127.0.0.1;proto=http;host=\"example.test:8080\"";
                if trusted {
                    assert_eq!(headers["x-forwarded-for"], "192.0.2.10, 192.0.2.20, 127.0.0.1");
                    assert_eq!(headers["forwarded"], format!("for=192.0.2.10, for=192.0.2.20, {forwarded}"));
                } else {
                    assert_eq!(headers["x-forwarded-for"], "127.0.0.1");
                    assert_eq!(headers["forwarded"], forwarded);
                }
            }
        })
        .await
        .unwrap();
        upstream_task.abort();
    }

    #[tokio::test]
    async fn websocket_upgrade_uses_http1_even_with_a_pooled_http2_connection() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let mut tls = rustls::ServerConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())
            .unwrap();
        tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut proxy = ProxyProcessor::new();
        proxy.upstream_servers = vec![format!("https://{}", upstream.local_addr().unwrap())];
        proxy.verify_tls_certificates = false;
        proxy.health_check_path.clear();
        let upstream_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = upstream.accept().await.unwrap();
                let stream = acceptor.accept(stream).await.unwrap();
                let service = service_fn(|mut request: hyper::Request<hyper::body::Incoming>| async move {
                    let mut response = Response::builder();
                    if request.uri().path() == "/ws" {
                        assert_eq!(request.version(), Version::HTTP_11);
                        assert_eq!(request.headers()[hyper::header::UPGRADE], "websocket");
                        assert_eq!(request.headers()[hyper::header::CONNECTION], "upgrade");
                        assert!(!request.headers().contains_key("x-client-hop"));
                        let upgrade = hyper::upgrade::on(&mut request);
                        tokio::spawn(async move {
                            let mut socket = TokioIo::new(upgrade.await.unwrap());
                            let mut data = [0; 4];
                            socket.read_exact(&mut data).await.unwrap();
                            socket.write_all(&data).await.unwrap();
                        });
                        response = response.status(101)
                            .header("connection", "Upgrade")
                            .header("connection", "x-upstream-hop")
                            .header("x-upstream-hop", "local")
                            .header("upgrade", "websocket")
                            .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
                    } else {
                        assert_eq!(request.version(), Version::HTTP_2);
                        response = response.status(204);
                    }
                    Ok::<_, Infallible>(response.body(Empty::<Bytes>::new()).unwrap())
                });
                tokio::spawn(async move {
                    let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                    builder.serve_connection_with_upgrades(TokioIo::new(stream), service).await.unwrap();
                });
            }
        });

        let frontend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(frontend.local_addr().unwrap()).await.unwrap();
        let front_task = tokio::spawn(async move {
            let mut site = Site::new();
            let mut handler = RequestHandler::new();
            handler.processor = Processor::Proxy(proxy.clone());
            site.request_handlers = vec![handler];
            let processors = ProcessorManager::from_site(&site);
            let binding = BindingRuntime::new(Binding::new());
            let (stream, _) = frontend.accept().await.unwrap();
            let service = service_fn(|request| async {
                let response = proxy.handle_request(&mut GruxiRequest::from_hyper(request), &site, &binding, &processors).await.unwrap();
                Ok::<_, Infallible>(response.into_hyper())
            });
            hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).with_upgrades().await.unwrap();
        });

        timeout(Duration::from_secs(5), async {
            let mut client = tokio::io::BufReader::new(&mut client);
            client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
            read_response_headers(&mut client, "HTTP/1.1 204").await;
            client.write_all(b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nConnection: x-client-hop\r\nX-Client-Hop: local\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").await.unwrap();
            let headers = read_response_headers(&mut client, "HTTP/1.1 101").await;
            assert!(headers.contains("connection: upgrade\r\n"));
            assert!(headers.contains("upgrade: websocket\r\n"));
            assert!(!headers.contains("x-upstream-hop"));
            client.write_all(b"ping").await.unwrap();
            let mut echoed = [0; 4];
            client.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, b"ping");
        })
        .await
        .unwrap();
        front_task.await.unwrap();
        upstream_task.await.unwrap();
    }

    async fn read_response_headers(client: &mut (impl tokio::io::AsyncBufRead + Unpin), status: &str) -> String {
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        let mut headers = String::new();
        client.read_line(&mut line).await.unwrap();
        assert!(line.starts_with(status), "unexpected response: {line}");
        loop {
            line.clear();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                return headers;
            }
            headers.push_str(&line);
        }
    }
}
