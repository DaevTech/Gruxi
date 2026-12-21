use http::HeaderValue;
use http::header::HOST;
use http::request::Parts;
use http::uri::Authority;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, StreamBody};
use hyper::body::{Body, Bytes, Frame};
use hyper::{HeaderMap, Request};
use std::fmt;
use std::mem;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

use crate::config::server_settings::DEFAULT_MAX_BODY_SIZE;
use crate::error::gruxi_error::GruxiError;
use super::body_error::BodyError;
use super::request_upload::{BodyBufferBudget, RequestBodyError, UPLOAD_IDLE, UPLOAD_TOTAL, UploadBody, UploadState, body_budget, collect};
use crate::error::gruxi_error_enums::GruxiErrorKind;
use crate::error::gruxi_error_enums::GruxiRequestError;
use crate::http::request_response::gruxi_request_processor_data::GruxiRequestProcessorData;

enum RequestBody {
    Buffered(Bytes),
    EmptyIncoming,
    Incoming(UploadBody),
    Failed(RequestBodyError),
    Collected { bytes: Bytes, trailers: Option<HeaderMap> },
}

impl fmt::Debug for RequestBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Buffered(bytes) | Self::Collected { bytes, .. } => write!(f, "RequestBody::Buffered(len={})", bytes.len()),
            Self::EmptyIncoming => f.write_str("RequestBody::EmptyIncoming"),
            Self::Failed(error) => write!(f, "RequestBody::Failed({error})"),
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
    max_body_size: u64,
    forwarded_upload: Option<Arc<UploadState>>,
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
    authority: Result<Option<Authority>, ()>,
    hostname: String,
    remote_ip: Option<SocketAddr>,
    is_tls_connection: Option<bool>,
}

impl GruxiRequestData {
    fn new(body_size_hint: u64, parts: &Parts) -> Self {
        let authority = GruxiRequest::effective_authority(parts);
        let hostname = match &authority {
            Ok(Some(authority)) => authority.host().to_ascii_lowercase(),
            _ => String::new(),
        };
        GruxiRequestData {
            body_size_hint,
            authority,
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
        let data = GruxiRequestData::new(body_size_hint, &parts);

        Self {
            parts,
            body: RequestBody::Buffered(body),
            data,
            max_body_size: DEFAULT_MAX_BODY_SIZE,
            forwarded_upload: None,
            connection_semaphore: None,
            upgrade_future,
            processor_data: None,
        }
    }

    // Created new streaming request from hyper Request<Incoming>
    pub fn from_hyper(hyper_request: Request<hyper::body::Incoming>) -> Self {
        Self::from_hyper_with_deadlines(hyper_request, UPLOAD_IDLE, UPLOAD_TOTAL)
    }

    fn from_hyper_with_deadlines(hyper_request: Request<hyper::body::Incoming>, idle: Duration, total: Duration) -> Self {
        let body_size_hint = hyper_request.body().size_hint().upper().unwrap_or(0);

        let (mut parts, body) = hyper_request.into_parts();
        let body = if body.is_end_stream() {
            RequestBody::EmptyIncoming
        } else {
            RequestBody::Incoming(UploadBody::new(body, idle, total, DEFAULT_MAX_BODY_SIZE))
        };

        // Check if this request has the Upgrade header - if so, we need to extract the upgrade extensions
        let upgrade_future = parts.extensions.remove::<hyper::upgrade::OnUpgrade>();

        let data = GruxiRequestData::new(body_size_hint, &parts);

        Self {
            parts,
            body,
            data,
            max_body_size: DEFAULT_MAX_BODY_SIZE,
            forwarded_upload: None,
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

    fn effective_authority(parts: &Parts) -> Result<Option<Authority>, ()> {
        let mut hosts = parts.headers.get_all(HOST).iter();
        let host = match hosts.next() {
            Some(value) => Some(Self::parse_authority(value.to_str().map_err(|_| ())?).ok_or(())?),
            None if parts.version == http::Version::HTTP_11 => return Err(()),
            None => None,
        };
        if hosts.next().is_some() {
            return Err(());
        }

        let Some(target) = parts.uri.authority() else {
            return Ok(host);
        };
        if !Self::valid_authority(target) {
            return Err(());
        }
        // HTTP/1.1 uses the absolute request-target. HTTP/2 requires Host to agree with :authority.
        if matches!(parts.version, http::Version::HTTP_2 | http::Version::HTTP_3)
            && let Some(host) = host
        {
            let default_port = match parts.uri.scheme_str() {
                Some("http") => Some(80),
                Some("https") => Some(443),
                _ => None,
            };
            let ipv6 = |name: &str| name.strip_prefix('[')?.strip_suffix(']')?.parse::<Ipv6Addr>().ok();
            let same_host = target.host().eq_ignore_ascii_case(host.host()) || ipv6(target.host()).is_some_and(|ip| Some(ip) == ipv6(host.host()));
            if !same_host || target.port_u16().or(default_port) != host.port_u16().or(default_port) {
                return Err(());
            }
        }
        Ok(Some(target.clone()))
    }

    fn parse_authority(value: &str) -> Option<Authority> {
        let authority = value.parse().ok()?;
        Self::valid_authority(&authority).then_some(authority)
    }

    fn valid_authority(authority: &Authority) -> bool {
        let host = authority.host();
        if host.is_empty() || authority.as_str().contains(['@', ',']) || (host.contains('[') && !host.starts_with('[')) {
            return false;
        }
        match authority.as_str().strip_prefix(host) {
            Some("" | ":") => true,
            Some(suffix) => suffix
                .strip_prefix(':')
                .is_some_and(|port| port.bytes().all(|byte| byte.is_ascii_digit()) && port.parse::<u16>().is_ok()),
            None => false,
        }
    }

    pub(crate) fn has_valid_authority(&self) -> bool {
        self.data.authority.is_ok()
    }

    fn authority(&self) -> Option<&Authority> {
        self.data.authority.as_ref().ok()?.as_ref()
    }

    pub fn get_original_host(&self) -> String {
        self.authority().map_or_else(String::new, ToString::to_string)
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
        if let Some(port) = self.authority().and_then(Authority::port_u16) {
            return port;
        }
        if self.is_https() { 443 } else { 80 }
    }
    pub(super) async fn buffer_unknown_length_body(&mut self, max_body_size: u64) -> Result<(), RequestBodyError> {
        self.max_body_size = if max_body_size == 0 { u64::MAX } else { max_body_size };
        if let RequestBody::Incoming(body) = &mut self.body {
            body.set_limit(self.max_body_size);
            if max_body_size > 0 && body.size_hint().upper().is_none() {
                self.get_body_bytes().await?;
            }
        }
        Ok(())
    }

    pub async fn get_body_bytes(&mut self) -> Result<Bytes, RequestBodyError> {
        self.collect_body(body_budget()).await
    }

    async fn collect_body(&mut self, budget: &Arc<BodyBufferBudget>) -> Result<Bytes, RequestBodyError> {
        match &self.body {
            RequestBody::Buffered(bytes) | RequestBody::Collected { bytes, .. } => return Ok(bytes.clone()),
            RequestBody::EmptyIncoming => return Ok(Bytes::new()),
            RequestBody::Failed(error) => return Err(*error),
            RequestBody::Incoming(_) => {}
        }
        let RequestBody::Incoming(upload) = mem::replace(&mut self.body, RequestBody::Failed(RequestBodyError::Invalid)) else {
            unreachable!("checked incoming body")
        };
        match collect(upload, self.max_body_size, budget).await {
            Ok((bytes, trailers)) => {
                self.data.body_size_hint = bytes.len() as u64;
                self.body = RequestBody::Collected { bytes: bytes.clone(), trailers };
                Ok(bytes)
            }
            Err(error) => {
                self.body = RequestBody::Failed(error);
                Err(error)
            }
        }
    }

    pub(crate) fn forwarded_upload(&self) -> Option<Arc<UploadState>> {
        self.forwarded_upload.clone()
    }

    pub(crate) fn body_failed(&self) -> bool {
        matches!(self.body, RequestBody::Failed(_)) || self.forwarded_upload.as_ref().is_some_and(|upload| upload.error().is_some())
    }

    pub fn get_streaming_http_request(&mut self) -> Result<Request<BoxBody<Bytes, BodyError>>, GruxiError> {
        let body = match mem::replace(&mut self.body, RequestBody::Buffered(Bytes::new())) {
            RequestBody::EmptyIncoming => Empty::<Bytes>::new().map_err(|never| match never {}).boxed(),
            RequestBody::Incoming(upload) => {
                self.forwarded_upload = Some(upload.state());
                upload.enforce_deadline_while_forwarding();
                upload.boxed()
            }
            RequestBody::Collected { bytes, trailers } => {
                // Keep the size hint unknown on replay so HTTP/1.1 can forward trailers.
                let data = (!bytes.is_empty()).then_some(Frame::data(bytes));
                let frames = data.into_iter().chain(trailers.map(Frame::trailers)).map(Ok);
                StreamBody::new(futures::stream::iter(frames)).boxed()
            }
            RequestBody::Failed(error) => {
                self.body = RequestBody::Failed(error);
                return Err(error.into());
            }
            other => {
                self.body = other;
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::GruxiRequest(GruxiRequestError::GetStreamingBodyError)));
            }
        };
        let mut request = Request::new(body);
        *request.method_mut() = self.parts.method.clone();
        *request.uri_mut() = self.parts.uri.clone();
        *request.version_mut() = self.parts.version;
        *request.headers_mut() = mem::take(&mut self.parts.headers);
        *request.extensions_mut() = mem::take(&mut self.parts.extensions);
        Ok(request)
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
        let Some(authority) = Self::parse_authority(new_hostname) else {
            return;
        };
        self.parts
            .headers
            .insert(HOST, HeaderValue::from_str(authority.as_str()).expect("validated authority is a valid header value"));
        self.data.hostname = authority.host().to_ascii_lowercase();
        self.data.authority = Ok(Some(authority));
    }

    pub fn remove_header(&mut self, header_name: &str) {
        self.parts.headers.remove(header_name);
    }

    pub fn clean_hop_by_hop_headers(&mut self, allow_upgrade: bool) -> Vec<http::HeaderName> {
        crate::http::http_util::remove_hop_by_hop_headers(&mut self.parts.headers, allow_upgrade, false)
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

    pub fn add_forwarded_headers(&mut self, trusted_proxy_ips: &[IpAddr]) {
        let peer = self.get_remote_ip().map(|addr| addr.ip().to_canonical());
        let trusted = peer.is_some_and(|ip| trusted_proxy_ips.iter().any(|trusted| trusted.to_canonical() == ip));
        let scheme = if self.is_https() { "https" } else { "http" };
        let authority = self.get_original_host();
        let forwarded_host = HeaderValue::from_str(&authority).ok().filter(|value| !value.is_empty());
        let node = match peer {
            Some(IpAddr::V4(ip)) => ip.to_string(),
            Some(IpAddr::V6(ip)) => format!("\"[{ip}]\""),
            None => "unknown".to_string(),
        };
        let mut forwarded = format!("for={node};proto={scheme}");
        if forwarded_host.is_some() {
            forwarded.push_str(&format!(";host=\"{authority}\""));
        }

        let xff = peer.map(|peer| Self::forwarding_chain(&self.parts.headers, "x-forwarded-for", trusted, &peer.to_string()));
        let forwarded = Self::forwarding_chain(&self.parts.headers, "forwarded", trusted, &forwarded);
        let headers = &mut self.parts.headers;
        Self::strip_forwarding_headers(headers);
        if let Some(xff) = xff {
            headers.insert("x-forwarded-for", xff);
        }
        headers.insert("forwarded", forwarded);
        headers.insert("x-forwarded-proto", HeaderValue::from_static(scheme));
        if let Some(host) = forwarded_host {
            headers.insert("x-forwarded-host", host);
        }
    }

    fn forwarding_chain(headers: &HeaderMap, name: &'static str, trusted: bool, local: &str) -> HeaderValue {
        let mut chain = String::new();
        if trusted {
            for value in headers.get_all(name).iter().filter_map(|value| value.to_str().ok()).map(str::trim).filter(|value| !value.is_empty()) {
                chain.push_str(value);
                chain.push_str(", ");
            }
        }
        chain.push_str(local);
        HeaderValue::from_str(&chain).expect("forwarding chain consists of valid header values")
    }

    pub(crate) fn strip_forwarding_headers(headers: &mut HeaderMap) {
        let forwarding_fields: Vec<_> = headers
            .keys()
            .filter(|name| {
                let name = name.as_str();
                matches!(name, "forwarded" | "x-real-ip") || name.starts_with("x-forwarded-")
            })
            .cloned()
            .collect();
        for name in forwarding_fields {
            headers.remove(name);
        }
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
    use hyper::StatusCode;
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
                    Err(error) => error.status(),
                    Ok(()) => {
                        assert_eq!(request.get_body_size(), 6);
                        assert_eq!(request.get_body_bytes().await.unwrap(), Bytes::from_static(b"abcdef"));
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

    async fn assert_budget_usage(budget: &BodyBufferBudget, available: u64) {
        for _ in 0..100 {
            if budget.available_bytes() == available {
                return;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(budget.available_bytes(), available);
    }

    #[tokio::test(start_paused = true)]
    async fn upload_idle_and_total_deadlines_release_buffer_capacity() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Instant, advance};

        for (headers, trickle) in [("Transfer-Encoding: chunked", false), ("Content-Length: 8", false), ("Content-Length: 8", true)] {
            let budget = Arc::new(BodyBufferBudget::new(8));
            let (mut client, server) = tokio::io::duplex(512);
            let service = hyper::service::service_fn({
                let budget = budget.clone();
                move |request| {
                    let budget = budget.clone();
                    async move {
                        let mut request = GruxiRequest::from_hyper_with_deadlines(request, Duration::from_secs(5), Duration::from_secs(12));
                        let error = request.collect_body(&budget).await.unwrap_err();
                        assert_eq!(error, RequestBodyError::Timeout);
                        Ok::<_, Infallible>(http::Response::builder().status(error.status()).body(Empty::<Bytes>::new()).unwrap())
                    }
                }
            });
            let connection = tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(server), service));
            let first_data = if headers.starts_with("Transfer") { "1\r\na\r\n" } else { "a" };
            client.write_all(format!("POST / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\r\n\r\n{first_data}").as_bytes()).await.unwrap();
            assert_budget_usage(&budget, 7).await;
            let start = Instant::now();
            if trickle {
                for remaining in [6, 4] {
                    advance(Duration::from_secs(4)).await;
                    client.write_all(b"b").await.unwrap();
                    assert_budget_usage(&budget, remaining).await;
                    assert!(!connection.is_finished());
                }
            }
            let mut response = Vec::new();
            tokio::time::timeout(Duration::from_secs(15), client.read_to_end(&mut response)).await.unwrap().unwrap();
            assert!(response.starts_with(b"HTTP/1.1 408"));
            let expected = Duration::from_secs(if trickle { 12 } else { 5 });
            assert!((expected..expected + Duration::from_millis(10)).contains(&start.elapsed()));
            assert_eq!(budget.available_bytes(), 8);
            connection.await.unwrap().unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn saturated_body_budget_leaves_other_http2_streams_available() {
        use hyper_util::rt::TokioExecutor;
        use tokio::sync::mpsc;
        use tokio_stream::wrappers::ReceiverStream;
        use http_body_util::Full;

        let budget = Arc::new(BodyBufferBudget::new(4));
        let (client, server) = tokio::io::duplex(1024);
        let service = hyper::service::service_fn({
            let budget = budget.clone();
            move |request| {
                let budget = budget.clone();
                async move {
                    let mut request = GruxiRequest::from_hyper(request);
                    let status = request.collect_body(&budget).await.map_or_else(RequestBodyError::status, |_| StatusCode::OK);
                    Ok::<_, Infallible>(http::Response::builder().status(status).body(Empty::<Bytes>::new()).unwrap())
                }
            }
        });
        let server = tokio::spawn(hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(server), service));
        let (mut sender, connection) = hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(client)).await.unwrap();
        let connection = tokio::spawn(connection);
        let make_request = |body: BoxBody<Bytes, Infallible>| Request::builder().method("POST").uri("http://localhost/").body(body).unwrap();
        let (frames, upload) = mpsc::channel(1);
        frames.send(Ok(Frame::data(Bytes::from_static(b"hold")))).await.unwrap();
        let response = sender.send_request(make_request(StreamBody::new(ReceiverStream::new(upload)).boxed()));
        let stalled = tokio::spawn(response);
        assert_budget_usage(&budget, 0).await;

        let start = tokio::time::Instant::now();
        let full = Full::new(Bytes::from_static(b"data"));
        let status = sender.send_request(make_request(full.clone().boxed())).await.unwrap().status();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let status = sender.send_request(make_request(Empty::new().boxed())).await.unwrap().status();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(budget.available_bytes(), 0);

        stalled.abort();
        assert!(stalled.await.unwrap_err().is_cancelled());
        assert_budget_usage(&budget, 4).await;
        let status = sender.send_request(make_request(full.boxed())).await.unwrap().status();
        assert_eq!(status, StatusCode::OK);
        drop(frames);
        connection.abort();
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn forwarded_upload_expires_even_when_its_body_is_never_polled() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut client, server) = tokio::io::duplex(512);
        let service = hyper::service::service_fn(|request| async {
            let mut request = GruxiRequest::from_hyper_with_deadlines(request, Duration::from_secs(5), Duration::from_secs(12));
            let mut upstream = request.get_streaming_http_request().unwrap().into_body();
            let error = request.forwarded_upload().unwrap().wait_failed().await;
            assert_eq!(error, RequestBodyError::Timeout);
            assert!(upstream.frame().await.unwrap().is_err());
            assert!(upstream.frame().await.is_none());
            Ok::<_, Infallible>(http::Response::builder().status(error.status()).body(Empty::<Bytes>::new()).unwrap())
        });
        let server = tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(server), service));
        client.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 8\r\n\r\na").await.unwrap();
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(15), client.read_to_end(&mut response)).await.unwrap().unwrap();
        assert!(response.starts_with(b"HTTP/1.1 408"));
        server.await.unwrap().unwrap();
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
