use http::HeaderValue;
use http::header::HOST;
use http::request::Parts;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, LengthLimitError, Limited, StreamBody};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::{HeaderMap, Request, StatusCode};
use std::fmt;
use std::mem;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Semaphore;

use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::GruxiErrorKind;
use crate::error::gruxi_error_enums::GruxiRequestError;
use crate::http::request_response::gruxi_request_processor_data::GruxiRequestProcessorData;

enum RequestBody {
    Buffered(Bytes),
    Incoming(Incoming),
    Collected { bytes: Bytes, trailers: Option<HeaderMap> },
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Buffered(bytes) | Self::Collected { bytes, .. } => write!(f, "RequestBody::Buffered(len={})", bytes.len()),
            Self::Incoming(_) => f.write_str("RequestBody::Incoming(..)"),
        }
    }
}

// Wrapper around hyper Request to add calculated data and serve as a request in Gruxi
#[derive(Debug)]
pub struct GruxiRequest {
    // Parts of the original request
    parts: Parts,
    body: RequestBody,
    // Additional computed request data, primarily derived from request data
    data: GruxiRequestData,
    // Optional connection semaphore for limiting concurrent requests, such as towards PHP
    pub connection_semaphore: Option<Arc<Semaphore>>,
    // Upgrade future for handling protocol upgrades
    upgrade_future: Option<hyper::upgrade::OnUpgrade>,
    // Data for specific processor can be stored, to be carried along the request
    processor_data: Option<GruxiRequestProcessorData>,
}

#[derive(Debug)]
struct GruxiRequestData {
    body_size_hint: u64,
    hostname: String,
    remote_ip: Option<SocketAddr>,
    is_tls_connection: Option<bool>,
}

impl GruxiRequestData {
    pub fn new(body_size_hint: u64, hostname: String) -> Self {
        GruxiRequestData {
            body_size_hint,
            hostname,
            remote_ip: None,
            is_tls_connection: None,
        }
    }
}

impl GruxiRequest {
    // Created new buffered request from hyper Request<Bytes>
    pub fn new(hyper_request: Request<Bytes>) -> Self {
        let (mut parts, body) = hyper_request.into_parts();

        // Check if this request has the Upgrade header - if so, we need to extract the upgrade extensions
        let upgrade_future = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();

        let body_size_hint = body.len() as u64;
        let hostname = Self::extract_hostname(&parts);
        let data = GruxiRequestData::new(body_size_hint, hostname);

        Self {
            parts,
            body: RequestBody::Buffered(body),
            data,
            connection_semaphore: None,
            upgrade_future,
            processor_data: None,
        }
    }

    // Created new streaming request from hyper Request<Incoming>
    pub fn from_hyper(hyper_request: Request<hyper::body::Incoming>) -> Self {
        let body_size_hint = hyper_request.body().size_hint().upper().unwrap_or(0);

        let (mut parts, body) = hyper_request.into_parts();
        let body = RequestBody::Incoming(body);

        // Check if this request has the Upgrade header - if so, we need to extract the upgrade extensions
        let upgrade_future = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();

        let hostname = Self::extract_hostname(&parts);
        let data = GruxiRequestData::new(body_size_hint, hostname);

        Self {
            parts,
            body,
            data,
            connection_semaphore: None,
            upgrade_future,
            processor_data: None,
        }
    }

    pub fn set_processor_data(&mut self, processor_data: GruxiRequestProcessorData) {
        self.processor_data = Some(processor_data);
    }

    pub fn get_processor_data(&self) -> Option<&GruxiRequestProcessorData> {
        self.processor_data.as_ref()
    }

    // Extract hostname from request parts (Host header or URI authority)
    fn extract_hostname(parts: &Parts) -> String {
        if let Some(authority) = parts.uri.authority() {
            return authority.host().to_lowercase();
        }

        parts
            .headers
            .get(HOST)
            .and_then(|host| host.to_str().ok())
            .and_then(|host| host.parse::<http::uri::Authority>().ok())
            .map(|authority| authority.host().to_lowercase())
            .unwrap_or_default()
    }

    // The host (including port, if any) as the client sent it: Host header (HTTP/1.x) or URI authority (HTTP/2 :authority)
    pub fn get_original_host(&self) -> String {
        if let Some(host) = self.parts.headers.get(HOST)
            && let Ok(host) = host.to_str()
            && !host.is_empty()
        {
            return host.to_string();
        }
        if let Some(authority) = self.parts.uri.authority() {
            return authority.as_str().to_string();
        }
        self.data.hostname.clone()
    }

    pub fn get_headers(&self) -> &HeaderMap {
        &self.parts.headers
    }

    pub fn get_connection_semaphore(&self) -> Option<Arc<Semaphore>> {
        self.connection_semaphore.clone()
    }

    pub fn set_connection_semaphore(&mut self, semaphore: Arc<Semaphore>) {
        self.connection_semaphore = Some(semaphore);
    }

    pub fn set_remote_ip(&mut self, remote_ip: SocketAddr) {
        self.data.remote_ip = Some(remote_ip);
    }

    // Records whether the connection the request arrived on is TLS, as the URI scheme is absent for HTTP/1.x
    pub fn set_tls_connection(&mut self, is_tls: bool) {
        self.data.is_tls_connection = Some(is_tls);
    }

    pub fn get_remote_ip(&self) -> Option<SocketAddr> {
        self.data.remote_ip
    }

    pub fn get_remote_ip_string(&self) -> String {
        if let Some(remote_ip) = self.get_remote_ip() {
            // Strip port from the remote IP for the X-Forwarded-For header, as it should only contain the IP address
            match remote_ip {
                SocketAddr::V4(addr) => addr.ip().to_string(),
                SocketAddr::V6(addr) => addr.ip().to_string(),
            }
        } else {
            String::new()
        }
    }

    pub fn get_remote_ip_pretty(&self) -> String {
        if let Some(remote_ip) = self.get_remote_ip() {
            remote_ip.to_string()
        } else {
            "<unknown>".to_string()
        }
    }

    pub fn get_hostname(&self) -> &str {
        &self.data.hostname
    }

    pub fn get_scheme(&self) -> &str {
        match self.data.is_tls_connection {
            Some(true) => "https",
            Some(false) => "http",
            // Origin-form requests (HTTP/1.x) carry no scheme, so it is only a fallback when the connection type is unknown
            None => self.parts.uri.scheme_str().unwrap_or("http"),
        }
    }

    pub fn get_http_version(&self) -> &'static str {
        match self.parts.version {
            hyper::Version::HTTP_09 => "HTTP/0.9",
            hyper::Version::HTTP_10 => "HTTP/1.0",
            hyper::Version::HTTP_11 => "HTTP/1.1",
            hyper::Version::HTTP_2 => "HTTP/2",
            hyper::Version::HTTP_3 => "HTTP/3",
            _ => "UNKNOWN",
        }
    }

    pub fn get_http_method(&self) -> &str {
        self.parts.method.as_str()
    }

    pub fn get_uri(&self) -> String {
        self.parts.uri.to_string()
    }

    pub fn get_uri_struct(&self) -> &http::Uri {
        &self.parts.uri
    }

    pub fn get_path(&self) -> &str {
        self.parts.uri.path()
    }

    pub fn get_query(&self) -> &str {
        self.parts.uri.query().unwrap_or("")
    }

    pub fn get_path_and_query(&self) -> &str {
        self.parts.uri.path_and_query().map(|pq| pq.as_str()).unwrap_or(self.parts.uri.path())
    }

    pub fn get_body_size(&self) -> u64 {
        self.data.body_size_hint
    }

    pub fn is_https(&self) -> bool {
        self.get_scheme().eq_ignore_ascii_case("https")
    }

    // The port the client connected to, as given by the URI authority or the Host header, otherwise the default for the scheme
    pub fn get_server_port(&self) -> u16 {
        if let Some(port) = self.parts.uri.port_u16() {
            return port;
        }
        if let Some(host) = self.parts.headers.get(HOST).and_then(|h| h.to_str().ok())
            && let Some(port) = Self::port_from_host(host)
        {
            return port;
        }
        if self.is_https() { 443 } else { 80 }
    }

    fn port_from_host(host: &str) -> Option<u16> {
        // For IPv6 literals ("[::1]:8080") only a colon after the closing bracket separates a port
        let after_host = match host.rfind(']') {
            Some(bracket) => &host[bracket + 1..],
            None => &host[host.find(':')?..],
        };
        after_host.strip_prefix(':')?.parse().ok()
    }
    pub(super) async fn buffer_unknown_length_body(&mut self, max_body_size: u64) -> Result<(), StatusCode> {
        // Hyper enforces its known framing lengths. Unknown-length bodies must be read
        // before dispatch so an oversized body can be rejected without reaching a handler.
        if let RequestBody::Incoming(body) = &mut self.body
            && body.size_hint().upper().is_none()
        {
            let limit = usize::try_from(max_body_size).unwrap_or(usize::MAX);
            let collected = Limited::new(body, limit)
                .collect()
                .await
                .map_err(|err| if err.is::<LengthLimitError>() { StatusCode::PAYLOAD_TOO_LARGE } else { StatusCode::BAD_REQUEST })?;
            let trailers = collected.trailers().cloned();
            let bytes = collected.to_bytes();
            self.data.body_size_hint = bytes.len() as u64;
            self.body = RequestBody::Collected { bytes, trailers };
        }
        Ok(())
    }

    // Returns the full body bytes, consuming the stream if the body was not already buffered.
    pub async fn get_body_bytes(&mut self) -> Bytes {
        match &mut self.body {
            RequestBody::Buffered(bytes) | RequestBody::Collected { bytes, .. } => bytes.clone(),
            RequestBody::Incoming(incoming_body) => {
                let body = incoming_body.collect().await;
                match body {
                    Ok(bytes) => bytes.to_bytes(),
                    Err(_) => Bytes::new(),
                }
            }
        }
    }

    pub fn get_streaming_http_request(&mut self) -> Result<Request<BoxBody<Bytes, hyper::Error>>, GruxiError> {
        let body = match mem::replace(&mut self.body, RequestBody::Buffered(Bytes::new())) {
            RequestBody::Incoming(incoming_body) => incoming_body.boxed(),
            RequestBody::Collected { bytes, trailers } => {
                // Keep the size hint unknown on replay so HTTP/1.1 can forward trailers.
                let data = (!bytes.is_empty()).then_some(Frame::data(bytes));
                let frames = data.into_iter().chain(trailers.map(Frame::trailers)).map(Ok);
                StreamBody::new(futures::stream::iter(frames)).boxed()
            }
            other => {
                self.body = other;
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::GruxiRequest(GruxiRequestError::GetStreamingBodyError)));
            }
        };
        Ok(Request::from_parts(self.parts.clone(), body))
    }

    pub fn take_upgrade(&mut self) -> Option<hyper::upgrade::OnUpgrade> {
        self.upgrade_future.take()
    }

    pub fn set_new_uri(&mut self, new_uri: &str) {
        if let Ok(uri) = new_uri.parse() {
            self.parts.uri = uri;
        }
    }

    pub fn set_new_hostname(&mut self, new_hostname: &str) {
        self.parts
            .headers
            .insert(HOST, hyper::header::HeaderValue::from_str(new_hostname).unwrap_or(hyper::header::HeaderValue::from_static("")));
        self.data.hostname = new_hostname.to_string();
    }

    pub fn remove_header(&mut self, header_name: &str) {
        self.parts.headers.remove(header_name);
    }

    pub fn clean_hop_by_hop_headers(&mut self) {
        let is_upgrade = self.parts.headers.get("Upgrade").is_some();
        let connection_header_option = self.parts.headers.get("Connection");

        let mut hop_by_hop_headers = crate::http::http_util::get_list_of_hop_by_hop_headers(is_upgrade);

        // Check the connection header for any additional hop-by-hop headers, before we remove the connection header itself
        if !is_upgrade
            && let Some(connection_header) = connection_header_option
            && let Ok(connection_header_str) = connection_header.to_str()
        {
            for token in connection_header_str.split(',') {
                let token_trimmed = token.trim();
                if !token_trimmed.is_empty() {
                    hop_by_hop_headers.push(token_trimmed.to_string());
                }
            }
        }

        for header in &hop_by_hop_headers {
            self.remove_header(header);
        }
    }

    // HTTP/2 clients may send each cookie as a separate "cookie" header. When forwarding as HTTP/1.1 or CGI, they must be
    // combined into a single header joined with "; " (RFC 9113 §8.2.3). Otherwise upstreams may join them with ", " or drop all but one.
    pub fn merge_cookie_headers(&mut self) {
        let headers = &self.parts.headers;
        if headers.get_all(hyper::header::COOKIE).iter().count() < 2 {
            return;
        }
        let mut merged: Vec<u8> = Vec::new();
        for value in headers.get_all(hyper::header::COOKIE) {
            let bytes = value.as_bytes();
            if bytes.is_empty() {
                continue;
            }
            if !merged.is_empty() {
                merged.extend_from_slice(b"; ");
            }
            merged.extend_from_slice(bytes);
        }
        if let Ok(value) = HeaderValue::from_bytes(&merged) {
            self.parts.headers.insert(hyper::header::COOKIE, value);
        }
    }

    pub fn add_forwarded_headers(&mut self) {
        // Add X-Forwarded-For header
        let remote_ip = self.get_remote_ip_string();
        if !remote_ip.is_empty() {
            let x_forwarded_for_value = if let Some(existing_xff) = self.parts.headers.get("X-Forwarded-For") {
                format!("{}, {}", existing_xff.to_str().unwrap_or(""), remote_ip)
            } else {
                remote_ip.to_string()
            };
            self.parts
                .headers
                .insert("X-Forwarded-For", HeaderValue::from_str(&x_forwarded_for_value).unwrap_or(HeaderValue::from_static("")));
        }

        // Add X-Forwarded-Proto header
        let scheme = self.get_scheme().to_string();
        self.parts
            .headers
            .insert("X-Forwarded-Proto", HeaderValue::from_str(&scheme).unwrap_or(HeaderValue::from_static("http")));

        // X-Forwarded-Host header
        let hostname_port = self.get_original_host();
        self.parts
            .headers
            .insert("X-Forwarded-Host", HeaderValue::from_str(&hostname_port).unwrap_or(HeaderValue::from_static("")));
    }

    pub fn check_accepted_encoding(&self, encoding: &str) -> bool {
        if let Some(accept_encoding_header) = self.parts.headers.get("Accept-Encoding")
            && let Ok(accept_encoding_str) = accept_encoding_header.to_str()
        {
            return accept_encoding_str.split(',').any(|entry| {
                let mut parts = entry.trim().splitn(2, ';');
                let name = parts.next().unwrap_or("").trim();
                if !name.eq_ignore_ascii_case(encoding) {
                    return false;
                }
                // If there's a quality value of 0, the encoding is explicitly not accepted
                if let Some(params) = parts.next()
                    && let Some(q) = params.trim().strip_prefix("q=").or_else(|| params.trim().strip_prefix("Q="))
                    && let Ok(quality) = q.trim().parse::<f32>()
                {
                    return quality > 0.0;
                }
                true
            });
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, time::Duration};

    use http_body_util::Empty;
    use hyper_util::rt::TokioIo;

    use super::*;

    #[test]
    fn extracts_ipv6_hostname_from_host_and_uri_authority() {
        for (uri, host) in [("/", "[2001:DB8::1]:8080"), ("http://[2001:DB8::1]:8080/", "example.com")] {
            let request = Request::builder().uri(uri).header(HOST, host).body(Bytes::new()).unwrap();
            assert_eq!(GruxiRequest::new(request).get_hostname(), "[2001:db8::1]");
        }
    }

    #[test]
    fn routing_path_decodes_path_segments_and_keeps_query_separate() {
        let request = Request::builder().uri("/assets/%69mages/logo.png?size=large").body(Bytes::new()).unwrap();
        let request = GruxiRequest::new(request);
        assert_eq!(crate::http::http_util::normalize_routing_path(request.get_path()), "/assets/images/logo.png");
        assert_eq!(request.get_path_and_query(), "/assets/%69mages/logo.png?size=large");
    }

    #[tokio::test]
    async fn test_unknown_length_body_limit_and_replay() {
        for (limit, expected_status) in [(5, StatusCode::PAYLOAD_TOO_LARGE), (6, StatusCode::OK)] {
            let (client, server) = tokio::io::duplex(1024);
            let service = hyper::service::service_fn(move |request| async move {
                let mut request = GruxiRequest::from_hyper(request);
                assert_eq!(request.get_body_size(), 0);

                let status = match request.buffer_unknown_length_body(limit).await {
                    Err(status) => status,
                    Ok(()) => {
                        assert_eq!(request.get_body_size(), 6);
                        assert_eq!(request.get_body_bytes().await, Bytes::from_static(b"abcdef"));
                        let replay = request.get_streaming_http_request().unwrap().into_body().collect().await.unwrap();
                        assert_eq!(replay.trailers().unwrap()["x-upload-result"], "ok");
                        assert_eq!(replay.to_bytes(), Bytes::from_static(b"abcdef"));
                        StatusCode::OK
                    }
                };
                Ok::<_, Infallible>(http::Response::builder().status(status).body(Empty::<Bytes>::new()).unwrap())
            });
            let server = tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(server), service));
            let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client)).await.unwrap();
            let client = tokio::spawn(connection);

            let mut trailers = HeaderMap::new();
            trailers.insert("x-upload-result", HeaderValue::from_static("ok"));
            let frames = [Frame::data(Bytes::from_static(b"abc")), Frame::data(Bytes::from_static(b"def")), Frame::trailers(trailers)];
            let request = Request::builder()
                .method("PATCH")
                .uri("/")
                .header("Host", "example.com")
                .header("Connection", "close")
                .header("Trailer", "X-Upload-Result")
                .body(StreamBody::new(futures::stream::iter(frames.map(Ok::<_, Infallible>))))
                .unwrap();
            let response = tokio::time::timeout(Duration::from_secs(2), sender.send_request(request)).await.unwrap().unwrap();
            assert_eq!(response.status(), expected_status);
            client.await.unwrap().unwrap();
            server.await.unwrap().unwrap();
        }
    }

    fn make_request_with_accept_encoding(value: &str) -> GruxiRequest {
        let req = Request::builder().uri("http://localhost/").header("Accept-Encoding", value).body(Bytes::new()).unwrap();
        GruxiRequest::new(req)
    }

    fn make_request_without_accept_encoding() -> GruxiRequest {
        let req = Request::builder().uri("http://localhost/").body(Bytes::new()).unwrap();
        GruxiRequest::new(req)
    }

    #[test]
    fn test_check_accepted_encoding_simple_match() {
        let req = make_request_with_accept_encoding("gzip, deflate, br");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(req.check_accepted_encoding("deflate"));
        assert!(req.check_accepted_encoding("br"));
    }

    #[test]
    fn test_check_accepted_encoding_case_insensitive() {
        let req = make_request_with_accept_encoding("Gzip, Deflate");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(req.check_accepted_encoding("GZIP"));
        assert!(req.check_accepted_encoding("Gzip"));
    }

    #[test]
    fn test_check_accepted_encoding_not_present() {
        let req = make_request_with_accept_encoding("gzip, deflate");
        assert!(!req.check_accepted_encoding("br"));
        assert!(!req.check_accepted_encoding("zstd"));
    }

    #[test]
    fn test_check_accepted_encoding_no_header() {
        let req = make_request_without_accept_encoding();
        assert!(!req.check_accepted_encoding("gzip"));
    }

    #[test]
    fn test_check_accepted_encoding_with_quality_one() {
        let req = make_request_with_accept_encoding("gzip;q=1, br;q=1.0");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(req.check_accepted_encoding("br"));
    }

    #[test]
    fn test_check_accepted_encoding_with_quality_partial() {
        let req = make_request_with_accept_encoding("gzip;q=0.5, br;q=0.1");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(req.check_accepted_encoding("br"));
    }

    #[test]
    fn test_check_accepted_encoding_with_quality_zero_rejected() {
        let req = make_request_with_accept_encoding("gzip;q=0, br;q=0.0, deflate;q=0.000");
        assert!(!req.check_accepted_encoding("gzip"));
        assert!(!req.check_accepted_encoding("br"));
        assert!(!req.check_accepted_encoding("deflate"));
    }

    #[test]
    fn test_check_accepted_encoding_mixed_quality() {
        let req = make_request_with_accept_encoding("gzip;q=1, br;q=0, deflate");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(!req.check_accepted_encoding("br"));
        assert!(req.check_accepted_encoding("deflate"));
    }

    #[test]
    fn test_check_accepted_encoding_with_spaces_around_quality() {
        let req = make_request_with_accept_encoding("gzip ; q=0.8 , br ; q=0");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(!req.check_accepted_encoding("br"));
    }

    #[test]
    fn test_check_accepted_encoding_uppercase_q() {
        let req = make_request_with_accept_encoding("gzip;Q=0.5, br;Q=0");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(!req.check_accepted_encoding("br"));
    }

    #[test]
    fn test_check_accepted_encoding_single_encoding() {
        let req = make_request_with_accept_encoding("gzip");
        assert!(req.check_accepted_encoding("gzip"));
        assert!(!req.check_accepted_encoding("br"));
    }

    #[test]
    fn test_check_accepted_encoding_identity() {
        let req = make_request_with_accept_encoding("identity;q=0, gzip");
        assert!(!req.check_accepted_encoding("identity"));
        assert!(req.check_accepted_encoding("gzip"));
    }

    #[test]
    fn scheme_and_port_follow_the_connection_for_origin_form_requests() {
        let req = Request::builder().uri("/path").header("Host", "example.com").body(Bytes::new()).unwrap();
        let mut req = GruxiRequest::new(req);
        assert_eq!((req.get_scheme(), req.is_https(), req.get_server_port()), ("http", false, 80));

        req.set_tls_connection(true);
        assert_eq!((req.get_scheme(), req.is_https(), req.get_server_port()), ("https", true, 443));
    }

    #[test]
    fn server_port_is_taken_from_the_host_header() {
        let port = |host: &str| GruxiRequest::new(Request::builder().uri("/").header("Host", host).body(Bytes::new()).unwrap()).get_server_port();
        assert_eq!(port("example.com:8080"), 8080);
        assert_eq!(port("[::1]:8443"), 8443);
        assert_eq!(port("[::1]"), 80);
    }
}
