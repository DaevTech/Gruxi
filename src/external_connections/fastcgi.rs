use crate::error;
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::FastCgiError;
use crate::http::request_response::body_error::box_err;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_request_processor_data::GruxiRequestProcessorData::PhpProcessorFastCgi;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::logging::logging_util::log_upstream_failure;
use crate::{trace, warn};
use bytes::{Buf, BytesMut};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use http_body_util::{BodyExt, StreamBody};
use hyper::body::Frame;
use std::collections::HashMap;
use std::io;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_stream::wrappers::ReceiverStream;

const MAX_IDLE_CONNECTIONS: usize = 32;
// An idle FastCGI connection can reserve a backend worker.
const IDLE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_HEADER_BYTES: usize = 64 * 1024;

struct IdleConnection {
    endpoint: String,
    stream: TcpStream,
    expires_at: Instant,
}

struct FastCgiPool {
    idle: Vec<IdleConnection>,
    cleanup: Option<JoinHandle<()>>,
}

static POOL: LazyLock<Mutex<FastCgiPool>> = LazyLock::new(|| Mutex::new(FastCgiPool { idle: Vec::new(), cleanup: None }));

impl FastCgiPool {
    fn checkout(endpoint: &str) -> Option<TcpStream> {
        loop {
            let connection = {
                let mut pool = POOL.lock().unwrap();
                let index = pool.idle.iter().rposition(|connection| connection.endpoint == endpoint)?;
                pool.idle.swap_remove(index)
            };
            if connection.expires_at <= Instant::now() {
                continue;
            }
            // A readable idle socket has either closed or sent unexpected data.
            if let Err(error) = connection.stream.try_read(&mut [0])
                && error.kind() == io::ErrorKind::WouldBlock
            {
                return Some(connection.stream);
            }
        }
    }

    fn put_back(endpoint: String, stream: TcpStream, has_worker_limit: bool) {
        let mut pool = POOL.lock().unwrap();
        // For external backends the worker count is unknown. Keep at most one
        // idle connection there so this server does not reserve several workers.
        if pool.idle.len() >= MAX_IDLE_CONNECTIONS || (!has_worker_limit && pool.idle.iter().any(|connection| connection.endpoint == endpoint)) {
            return;
        }
        pool.idle.push(IdleConnection {
            endpoint,
            stream,
            expires_at: Instant::now() + IDLE_TIMEOUT,
        });
        if pool.cleanup.as_ref().is_none_or(JoinHandle::is_finished) {
            pool.cleanup = Some(tokio::spawn(Self::expire_idle_connections()));
        }
    }

    async fn expire_idle_connections() {
        loop {
            let next_expiry = {
                let mut pool = POOL.lock().unwrap();
                let now = Instant::now();
                pool.idle.retain(|connection| connection.expires_at > now);
                match pool.idle.iter().map(|connection| connection.expires_at).min() {
                    Some(expiry) => expiry,
                    None => {
                        pool.cleanup = None;
                        return;
                    }
                }
            };
            sleep_until(next_expiry).await;
        }
    }
}

struct FastCgiReader {
    stream: TcpStream,
    buffer: BytesMut,
    stdout_ended: bool,
}

impl FastCgiReader {
    async fn fill(&mut self, length: usize) -> io::Result<()> {
        while self.buffer.len() < length {
            if self.buffer.len() == self.buffer.capacity() {
                self.buffer.reserve(length.saturating_sub(self.buffer.len()).max(8192));
            }
            if self.stream.read_buf(&mut self.buffer).await? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "FastCGI connection closed before END_REQUEST"));
            }
        }
        Ok(())
    }

    async fn next_stdout(&mut self) -> io::Result<Option<BytesMut>> {
        loop {
            self.fill(8).await?;
            let [version, kind, id_hi, id_lo, len_hi, len_lo, padding, ..] = self.buffer[..8] else {
                unreachable!()
            };
            if version != 1 || [id_hi, id_lo] != [0, 1] {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid FastCGI record header"));
            }
            let length = usize::from(u16::from_be_bytes([len_hi, len_lo]));
            self.fill(8 + length + usize::from(padding)).await?;
            self.buffer.advance(8);
            let record = self.buffer.split_to(length);
            self.buffer.advance(usize::from(padding));

            match kind {
                6 if length == 0 => self.stdout_ended = true,
                6 if !self.stdout_ended => return Ok(Some(record)),
                7 if length != 0 => error!("FastCGI STDERR: {}", String::from_utf8_lossy(&record)),
                7 => {}
                // PHP-CGI can end a request without an empty STDOUT record.
                3 if length == 8 && record[4] == 0 => return Ok(None),
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "Unexpected FastCGI response record")),
            }
        }
    }

    async fn read_headers(&mut self) -> io::Result<(BytesMut, BytesMut, bool)> {
        let mut data = BytesMut::new();
        let mut scanned = 0;
        while let Some(record) = self.next_stdout().await? {
            if data.is_empty() {
                data = record;
            } else {
                data.extend_from_slice(&record);
            }

            // Only check newly arrived bytes, plus the overlap for a split delimiter.
            let end = data.len().min(MAX_HEADER_BYTES);
            let search = &data[scanned..end];
            let delimiter = search.windows(2).enumerate().find_map(|(index, window)| {
                if window == b"\n\n" {
                    Some((index, 2))
                } else if search.get(index..index + 4) == Some(b"\r\n\r\n") {
                    Some((index, 4))
                } else {
                    None
                }
            });
            if let Some((index, length)) = delimiter {
                let index = scanned + index;
                let body = data.split_off(index + length);
                data.truncate(index);
                return Ok((data, body, false));
            }
            if end == MAX_HEADER_BYTES {
                // Preserve support for CGI output without a header block.
                return Ok((BytesMut::new(), data, false));
            }
            scanned = end.saturating_sub(3);
        }
        Ok((BytesMut::new(), data, true))
    }

    fn recycle(self, endpoint: String, has_worker_limit: bool) {
        if self.buffer.is_empty() {
            FastCgiPool::put_back(endpoint, self.stream, has_worker_limit);
        }
    }
}

pub struct FastCgi;

impl Default for FastCgi {
    fn default() -> Self {
        Self::new()
    }
}

impl FastCgi {
    pub fn new() -> Self {
        FastCgi
    }

    pub async fn send_fastcgi_keep_alive(ip_and_port: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Connect to the FastCGI server with a short timeout
        let stream = tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(ip_and_port)).await??;

        // Send a minimal FastCGI request just to test connectivity
        let mut stream = stream;
        let begin_request = Self::create_fastcgi_begin_request();
        stream.write_all(&begin_request).await?;

        // Send empty params to signal end
        let empty_params = Self::create_fastcgi_params(&HashMap::new());
        stream.write_all(&empty_params).await?;

        // Send empty stdin to signal end
        let empty_stdin = Self::create_fastcgi_stdin(&[]);
        stream.write_all(&empty_stdin).await?;

        // Try to read a small response (don't need to parse it fully)
        let mut buffer = [0u8; 64];
        tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buffer)).await??;

        Ok(())
    }

    // Helper functions for FastCGI protocol (moved from main impl)
    pub fn create_fastcgi_begin_request() -> Vec<u8> {
        Self::begin_request(false).to_vec()
    }

    fn begin_request(keep_connection: bool) -> [u8; 16] {
        // FastCGI v1, BEGIN_REQUEST, request ID 1, eight-byte responder body.
        [1, 1, 0, 1, 0, 8, 0, 0, 0, 1, u8::from(keep_connection), 0, 0, 0, 0, 0]
    }

    /// Maximum content length per FastCGI record (FCGI_MAX_LENGTH)
    const FCGI_MAX_CONTENT_LEN: usize = 65535;

    pub fn create_fastcgi_params(params: &HashMap<String, String>) -> Vec<u8> {
        let mut content = Vec::new();

        for (key, value) in params {
            let key_bytes = key.as_bytes();
            let value_bytes = value.as_bytes();

            // Length of key
            if key_bytes.len() < 128 {
                content.push(key_bytes.len() as u8);
            } else {
                content.extend(&((key_bytes.len() as u32) | 0x80000000).to_be_bytes());
            }

            // Length of value
            if value_bytes.len() < 128 {
                content.push(value_bytes.len() as u8);
            } else {
                content.extend(&((value_bytes.len() as u32) | 0x80000000).to_be_bytes());
            }

            content.extend(key_bytes);
            content.extend(value_bytes);
        }

        // Chunk content into records of at most FCGI_MAX_CONTENT_LEN bytes
        Self::create_fastcgi_records(4, &content)
    }

    pub fn create_fastcgi_stdin(data: &[u8]) -> Vec<u8> {
        // Chunk data into records of at most FCGI_MAX_CONTENT_LEN bytes
        Self::create_fastcgi_records(5, data)
    }

    /// Create one or more FastCGI records of the given type, chunking data
    /// into records of at most FCGI_MAX_CONTENT_LEN (65535) bytes each.
    fn create_fastcgi_records(record_type: u8, data: &[u8]) -> Vec<u8> {
        let mut packet = Vec::new();

        if data.is_empty() {
            // Empty record (used as stream terminator)
            packet.push(1); // version
            packet.push(record_type);
            packet.extend(&1u16.to_be_bytes()); // request_id
            packet.extend(&0u16.to_be_bytes()); // content_length = 0
            packet.push(0); // padding_length
            packet.push(0); // reserved
            return packet;
        }

        for chunk in data.chunks(Self::FCGI_MAX_CONTENT_LEN) {
            packet.push(1); // version
            packet.push(record_type);
            packet.extend(&1u16.to_be_bytes()); // request_id
            packet.extend(&(chunk.len() as u16).to_be_bytes()); // content_length
            packet.push(0); // padding_length
            packet.push(0); // reserved
            packet.extend(chunk);
        }

        packet
    }

    pub async fn process_fastcgi_request(gruxi_request: &mut GruxiRequest, timeout: Duration) -> Result<GruxiResponse, FastCgiError> {
        // Collect before acquiring an upstream permit or starting its deadline.
        let body = gruxi_request.get_body_bytes().await.map_err(FastCgiError::RequestBody)?;
        let deadline = Instant::now() + timeout;
        timeout_at(deadline, Self::exchange(gruxi_request, body, deadline)).await.map_err(|_| FastCgiError::Timeout)?
    }

    async fn exchange(gruxi_request: &mut GruxiRequest, body: hyper::body::Bytes, deadline: Instant) -> Result<GruxiResponse, FastCgiError> {
        let PhpProcessorFastCgi(data) = gruxi_request.get_processor_data().ok_or(FastCgiError::Initialization)?;
        let endpoint = data.connect_ip_and_port.clone();
        let permit = match gruxi_request.get_connection_semaphore() {
            Some(semaphore) => Some(semaphore.acquire_owned().await.map_err(|_| FastCgiError::ConnectionPermitAcquisition)?),
            None => None,
        };
        let has_worker_limit = permit.is_some();

        let params = Self::generate_fast_cgi_params(gruxi_request, body.len()).map_err(|_| FastCgiError::Initialization)?;
        let mut stream = match FastCgiPool::checkout(&endpoint) {
            Some(stream) => stream,
            None => match TcpStream::connect(&endpoint).await {
                Ok(stream) => stream,
                Err(error) => {
                    log_upstream_failure("fastcgi", &endpoint, || warn!("Failed to connect to FastCGI server {}: {}", endpoint, error)).await;
                    return Err(FastCgiError::Connection(error));
                }
            },
        };

        // Once a request has been written, never retry it on another socket.
        async {
            stream.write_all(&Self::begin_request(true)).await?;
            let params = Self::create_fastcgi_params(&params);
            stream.write_all(&params).await?;
            if params.len() > 8 {
                stream.write_all(&[1, 4, 0, 1, 0, 0, 0, 0]).await?;
            }
            for chunk in body.chunks(Self::FCGI_MAX_CONTENT_LEN) {
                let [hi, lo] = (chunk.len() as u16).to_be_bytes();
                stream.write_all(&[1, 5, 0, 1, hi, lo, 0, 0]).await?;
                stream.write_all(chunk).await?;
            }
            stream.write_all(&[1, 5, 0, 1, 0, 0, 0, 0]).await
        }
        .await
        .map_err(FastCgiError::Communication)?;

        let mut reader = FastCgiReader {
            stream,
            buffer: BytesMut::new(),
            stdout_ended: false,
        };
        let (header_bytes, first_body, ended) = reader.read_headers().await.map_err(FastCgiError::Communication)?;
        if ended && first_body.is_empty() {
            return Err(FastCgiError::InvalidResponse);
        }
        let (status, mut headers) = Self::parse_headers(&header_bytes);
        let is_head = gruxi_request.get_http_method() == "HEAD";
        let omit_body = is_head || matches!(status.as_u16(), 100..=199 | 204 | 205 | 304);
        let mut response = if ended {
            reader.recycle(endpoint, has_worker_limit);
            GruxiResponse::new_with_bytes(status.as_u16(), first_body.freeze())
        } else if omit_body {
            // HTTP may never poll these bodies. Finish the exchange here so the socket can be reused.
            let mut length = first_body.len() as u64;
            while let Some(chunk) = reader.next_stdout().await.map_err(FastCgiError::Communication)? {
                length += chunk.len() as u64;
            }
            reader.recycle(endpoint, has_worker_limit);
            if is_head && !matches!(status.as_u16(), 100..=199 | 204 | 205 | 304) && length != 0 {
                headers.entry(http::header::CONTENT_LENGTH).or_insert_with(|| length.into());
            }
            GruxiResponse::new_empty_with_status(status.as_u16())
        } else {
            // A bounded queue lets the reader consume END_REQUEST even when HTTP stops polling
            // after receiving the advertised Content-Length.
            let (sender, receiver) = mpsc::channel(2);
            // Reserve room to report errors even if a body frame is waiting for the client.
            let error_slot = sender.clone().try_reserve_owned().map_err(|_| FastCgiError::Internal)?;
            let mut sent = first_body.len() as u64;
            let content_length = headers
                .get(http::header::CONTENT_LENGTH)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok());
            if !first_body.is_empty() {
                let _ = sender.try_send(Ok(Frame::data(first_body.freeze())));
            }
            tokio::spawn(async move {
                let result = timeout_at(deadline, async {
                    loop {
                        let chunk = if content_length == Some(sent) {
                            // Hyper can drop the receiver as soon as the last byte is sent.
                            reader.next_stdout().await?
                        } else {
                            tokio::select! {
                                chunk = reader.next_stdout() => chunk?,
                                _ = sender.closed() => return Ok(false),
                            }
                        };
                        let Some(chunk) = chunk else { return Ok::<_, io::Error>(true) };
                        sent += chunk.len() as u64;
                        if sender.send(Ok(Frame::data(chunk.freeze()))).await.is_err() {
                            return Ok(false);
                        }
                    }
                })
                .await;
                let error = match result {
                    Ok(Ok(true)) => {
                        reader.recycle(endpoint, has_worker_limit);
                        return;
                    }
                    Ok(Ok(false)) => return,
                    Ok(Err(error)) => error,
                    Err(_) => io::Error::new(io::ErrorKind::TimedOut, "FastCGI request timed out"),
                };
                drop(reader);
                drop(permit);
                error_slot.send(Err(box_err(error)));
            });
            GruxiResponse::new_with_body(status.as_u16(), StreamBody::new(ReceiverStream::new(receiver)).boxed())
        };
        *response.headers_mut() = headers;
        Ok(response)
    }

    fn parse_headers(bytes: &[u8]) -> (StatusCode, HeaderMap) {
        let mut status = StatusCode::OK;
        let mut headers = HeaderMap::new();
        let text = String::from_utf8_lossy(bytes);
        for (key, value) in text.lines().filter_map(|line| line.split_once(':')) {
            let value = value.trim();
            if key.eq_ignore_ascii_case("status") {
                if let Some(code) = value.split(' ').next()
                    && let Ok(code) = code.parse::<u16>()
                    && let Ok(parsed) = StatusCode::from_u16(code)
                {
                    status = parsed;
                }
            } else if let Ok(name) = HeaderName::from_bytes(key.as_bytes())
                && let Ok(value) = HeaderValue::from_str(value)
            {
                headers.append(name, value);
            }
        }
        (status, headers)
    }

    pub fn generate_fast_cgi_params(gruxi_request: &mut GruxiRequest, body_length: usize) -> Result<HashMap<String, String>, GruxiError> {
        let mut params: HashMap<String, String> = HashMap::new();

        let path = gruxi_request.get_path().to_string();
        let query = gruxi_request.get_query().to_string();
        let uri = if query.is_empty() { path.clone() } else { format!("{}?{}", path, query) };
        gruxi_request.merge_cookie_headers();
        let headers = gruxi_request.get_headers();

        // Add HTTP headers as CGI variables, prefixed with HTTP_ and uppercased
        for (key, value) in headers.iter() {
            let key_str = key.as_str();
            // Content headers have special CGI handling. Proxy must never become HTTP_PROXY.
            if matches!(key_str, "content-type" | "content-length" | "proxy") {
                continue;
            }

            // Try converting the value to a &str
            if let Ok(value_str) = value.to_str() {
                let key_str = format!("HTTP_{}", key_str.replace("-", "_").to_uppercase());
                // Repeated headers are combined with ", " instead of overwriting each other (cookies were merged with "; " above)
                params.entry(key_str).and_modify(|existing| {
                    existing.push_str(", ");
                    existing.push_str(value_str);
                }).or_insert_with(|| value_str.to_string());
            }
        }

        // Set content type if present (from header)
        if let Some(content_type) = headers.get("content-type")
            && let Ok(content_type) = content_type.to_str()
        {
            params.insert("CONTENT_TYPE".to_string(), content_type.to_string());
        }

        // Handle web root mapping
        let (mut full_script_path, fastcgi_web_root, uri_is_a_dir_with_index_file_inside, server_software_spoof) =
            match gruxi_request.get_processor_data().expect("Processor data should be available for generating FastCgi parameters") {
                PhpProcessorFastCgi(data) => (data.script_file.clone(), data.fastcgi_web_root.clone(), data.uri_is_a_dir_with_index_file_inside, data.server_software_spoof.clone()),
            };

        // If the fastcgi web root is set, we need to replace the local web root in the script path with the fastcgi web root
        if !fastcgi_web_root.is_empty() {
            full_script_path.set_web_root(fastcgi_web_root.get_web_root())?;
        }

        // Request uri (must include query string for PHP's $_SERVER['REQUEST_URI'])
        let (path_only_str, query_part) = if let Some(pos) = uri.find('?') { (&uri[..pos], &uri[pos..]) } else { (uri.as_str(), "") };
        let mut request_uri = uri.clone();
        if uri_is_a_dir_with_index_file_inside {
            // Add forward slash to the end if missing, but before any query string
            let path_only = if !path_only_str.ends_with('/') { &format!("{}/", path_only_str) } else { path_only_str };
            request_uri = format!("{}{}", path_only, query_part);
        }

        let mut server_software = server_software_spoof;
        if server_software.is_empty() {
            server_software = "Gruxi".to_string();
        }

        // Figure out PATH_INFO
        let path_info = Self::compute_path_info(&request_uri, full_script_path.get_path());

        trace!("FastCGI - Directory: {}, Filename: {}", full_script_path.get_web_root(), full_script_path.get_path());

        // Build FastCGI parameters (CGI environment variables)
        let script_name = full_script_path.get_path().to_string();

        // REMOTE_ADDR must be IP only (no port)
        let remote_addr = match gruxi_request.get_remote_ip() {
            Some(addr) => addr.ip().to_string(),
            None => String::new(),
        };
        let remote_port = match gruxi_request.get_remote_ip() {
            Some(addr) => addr.port().to_string(),
            None => String::new(),
        };

        params.insert("REQUEST_METHOD".to_string(), gruxi_request.get_http_method().to_string());
        params.insert("DOCUMENT_URI".to_string(), path_only_str.to_string());
        params.insert("REQUEST_URI".to_string(), request_uri);
        params.insert("SCRIPT_NAME".to_string(), script_name);
        params.insert("SCRIPT_FILENAME".to_string(), full_script_path.get_full_path().to_string());
        params.insert("DOCUMENT_ROOT".to_string(), full_script_path.get_web_root().to_string());
        params.insert("QUERY_STRING".to_string(), gruxi_request.get_query().to_string());
        params.insert("CONTENT_LENGTH".to_string(), body_length.to_string());
        params.insert("SERVER_SOFTWARE".to_string(), server_software);
        params.insert("SERVER_NAME".to_string(), gruxi_request.get_hostname().to_string());
        params.insert("SERVER_PORT".to_string(), gruxi_request.get_server_port().to_string());
        params.insert("HTTPS".to_string(), if gruxi_request.is_https() { "on" } else { "off" }.to_string());
        params.insert("GATEWAY_INTERFACE".to_string(), "CGI/1.1".to_string());
        params.insert("SERVER_PROTOCOL".to_string(), gruxi_request.get_http_version().to_string());
        params.insert("REMOTE_ADDR".to_string(), remote_addr);
        params.insert("REMOTE_PORT".to_string(), remote_port);
        params.insert("REMOTE_HOST".to_string(), "".to_string());
        params.insert("PATH_INFO".to_string(), path_info);
        Ok(params)
    }

    /// Compute PATH_INFO for a request given REQUEST_URI and SCRIPT_NAME
    ///
    /// # Arguments
    /// * `request_uri` - full URI path from the client, e.g., "/wp-admin/foo/bar"
    /// * `script_name` - the SCRIPT_NAME being executed, e.g., "/wp-admin/index.php"
    ///
    /// # Returns
    /// PATH_INFO string (empty if no extra path)
    fn compute_path_info(request_uri: &str, script_name: &str) -> String {
        // Strip query string if present
        let path_only = match request_uri.find('?') {
            Some(pos) => &request_uri[..pos],
            None => request_uri,
        };

        if let Some(path_info) = path_only.strip_prefix(script_name) {
            if path_info.is_empty() {
                "".to_string()
            } else {
                if path_info.starts_with('/') { path_info.to_string() } else { format!("/{}", path_info) }
            }
        } else {
            // If REQUEST_URI does not start with SCRIPT_NAME, PATH_INFO is empty
            "".to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use hyper::body::Bytes;

    use crate::{file::normalized_path::NormalizedPath, http::request_response::{gruxi_request::GruxiRequest, gruxi_request_processor_data::{GruxiRequestProcessorData, PhpProcessorFastCgiData}}};

    use super::{AsyncReadExt, AsyncWriteExt, BodyExt, Duration, FastCgi, TcpStream};
    use tokio::{net::TcpListener, sync::oneshot};

    #[test]
    fn test_path_info() {
        assert_eq!(FastCgi::compute_path_info("/wp-admin", "/wp-admin/index.php"), "");
        assert_eq!(FastCgi::compute_path_info("/wp-admin/", "/wp-admin/index.php"), "");
        assert_eq!(FastCgi::compute_path_info("/wp-admin/index.php", "/wp-admin/index.php"), "");
        assert_eq!(FastCgi::compute_path_info("/wp-admin/index.php/foo", "/wp-admin/index.php"), "/foo");
        assert_eq!(FastCgi::compute_path_info("/wp-admin/index.php/foo/bar", "/wp-admin/index.php"), "/foo/bar");
        assert_eq!(FastCgi::compute_path_info("/wp-admin/abc/def", "/wp-admin/index.php"), ""); // Does not start with script
        assert_eq!(FastCgi::compute_path_info("/wp-admin/index.phpfoo", "/wp-admin/index.php"), "/foo");
        assert_eq!(FastCgi::compute_path_info("/wp-admin/index.php?x=1", "/wp-admin/index.php"), "");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn test_generate_fastcgi_params() {
        // Try with scenario where user requests the root
        let request = hyper::Request::builder()
            .method("POST")
            .uri("/")
            .header("Host", "localhost")
            .header("pRoXy", "proxy.example")
            .body(Bytes::from_static(b"payload"))
            .unwrap();
        let mut gruxi_request = GruxiRequest::new(request);

        let processor_data = PhpProcessorFastCgiData {
            connect_ip_and_port: String::new(),
            script_file: NormalizedPath::new("D:/websites/test1/public", "/index.php", true).unwrap(),
            uri_is_a_dir_with_index_file_inside: false,
            local_web_root: NormalizedPath::new("D:/websites/test1/public", "", true).unwrap(),
            fastcgi_web_root: NormalizedPath::new("", "", true).unwrap(),
            server_software_spoof: String::new(),
        };

        gruxi_request.set_processor_data(GruxiRequestProcessorData::PhpProcessorFastCgi(processor_data));

        let body_bytes = gruxi_request.get_body_bytes().await.unwrap();
        let params_result = FastCgi::generate_fast_cgi_params(&mut gruxi_request, body_bytes.len());

        assert!(params_result.is_ok());
        let params = params_result.unwrap();

        assert_eq!(params.get("REQUEST_METHOD").unwrap(), "POST");
        assert_eq!(params.get("CONTENT_LENGTH").unwrap(), "7");
        assert_eq!(params.get("REQUEST_URI").unwrap(), "/");
        assert_eq!(params.get("DOCUMENT_URI").unwrap(), "/");
        assert_eq!(params.get("SCRIPT_NAME").unwrap(), "/index.php");
        assert_eq!(params.get("SCRIPT_FILENAME").unwrap(), "D:/websites/test1/public/index.php");
        assert_eq!(params.get("DOCUMENT_ROOT").unwrap(), "D:/websites/test1/public");
        assert_eq!(params.get("PATH_INFO").unwrap(), "");
        assert_eq!(params.get("HTTP_HOST").unwrap(), "localhost");
        assert!(!params.contains_key("HTTP_PROXY"));
        // Verify HTTP_CONTENT_TYPE and HTTP_CONTENT_LENGTH are NOT present
        assert!(params.get("HTTP_CONTENT_TYPE").is_none());
        assert!(params.get("HTTP_CONTENT_LENGTH").is_none());
        // Verify REMOTE_ADDR has no port
        let remote_addr = params.get("REMOTE_ADDR").unwrap();
        assert!(!remote_addr.contains(':') || remote_addr.contains("::")); // IPv4 has no colon, IPv6 is fine
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn test_generate_fastcgi_params_with_path_and_query_string() {
        // Try with scenario where user requests a path with query string
        let request = hyper::Request::builder().method("GET").uri("/my-site/index.php?x=1").header("Host", "localhost").body(Bytes::new()).unwrap();
        let mut gruxi_request = GruxiRequest::new(request);

        let processor_data = PhpProcessorFastCgiData {
            connect_ip_and_port: String::new(),
            script_file: NormalizedPath::new("D:/websites/test1/public", "/my-site/index.php", true).unwrap(),
            uri_is_a_dir_with_index_file_inside: false,
            local_web_root: NormalizedPath::new("D:/websites/test1/public", "", true).unwrap(),
            fastcgi_web_root: NormalizedPath::new("", "", true).unwrap(),
            server_software_spoof: String::new(),
        };

        gruxi_request.set_processor_data(GruxiRequestProcessorData::PhpProcessorFastCgi(processor_data));

        let params_result = FastCgi::generate_fast_cgi_params(&mut gruxi_request, 0);

        assert!(params_result.is_ok());
        let params = params_result.unwrap();

        assert_eq!(params.get("REQUEST_METHOD").unwrap(), "GET");
        assert_eq!(params.get("REQUEST_URI").unwrap(), "/my-site/index.php?x=1");
        assert_eq!(params.get("DOCUMENT_URI").unwrap(), "/my-site/index.php");
        assert_eq!(params.get("SCRIPT_NAME").unwrap(), "/my-site/index.php");
        assert_eq!(params.get("SCRIPT_FILENAME").unwrap(), "D:/websites/test1/public/my-site/index.php");
        assert_eq!(params.get("DOCUMENT_ROOT").unwrap(), "D:/websites/test1/public");
        assert_eq!(params.get("PATH_INFO").unwrap(), "");
        // Verify HTTP_CONTENT_TYPE and HTTP_CONTENT_LENGTH are NOT present
        assert!(params.get("HTTP_CONTENT_TYPE").is_none());
        assert!(params.get("HTTP_CONTENT_LENGTH").is_none());
        // Verify REMOTE_ADDR has no port
        let remote_addr = params.get("REMOTE_ADDR").unwrap();
        assert!(!remote_addr.contains(':') || remote_addr.contains("::")); // IPv4 has no colon, IPv6 is fine
    }

    fn request_for_backend(listener: &TcpListener) -> GruxiRequest {
        let root = NormalizedPath::new("/public", "", true).unwrap();
        let mut request = GruxiRequest::new(hyper::Request::new(Bytes::new()));
        request.set_processor_data(GruxiRequestProcessorData::PhpProcessorFastCgi(PhpProcessorFastCgiData {
            connect_ip_and_port: listener.local_addr().unwrap().to_string(),
            script_file: NormalizedPath::new("/public", "/index.php", true).unwrap(),
            uri_is_a_dir_with_index_file_inside: false,
            local_web_root: root.clone(),
            fastcgi_web_root: root,
            server_software_spoof: String::new(),
        }));
        request
    }

    async fn read_request(stream: &mut TcpStream) {
        let mut begin = [0; 16];
        stream.read_exact(&mut begin).await.unwrap();
        assert_eq!(begin, FastCgi::begin_request(true));
        loop {
            let mut header = [0; 8];
            stream.read_exact(&mut header).await.unwrap();
            let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
            let mut data = vec![0; length + usize::from(header[6])];
            stream.read_exact(&mut data).await.unwrap();
            if header[1] == 5 && length == 0 {
                break;
            }
        }
    }

    async fn write_stdout(stream: &mut TcpStream, data: &[u8]) {
        let record = FastCgi::create_fastcgi_records(6, data);
        stream.write_all(&record).await.unwrap();
    }

    async fn finish_response(stream: &mut TcpStream) {
        write_stdout(stream, &[]).await;
        // Include padding on END_REQUEST to catch premature connection reuse.
        stream.write_all(&[1, 3, 0, 1, 0, 8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).await.unwrap();
    }

    #[tokio::test]
    async fn streams_split_records_and_reuses_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut first_request = request_for_backend(&listener);
        let mut second_request = request_for_backend(&listener);
        let (continue_response, wait_for_first_frame) = oneshot::channel();
        let backend = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            write_stdout(&mut stream, b"Status: 201 Created\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\nContent-Length: 5\r\n\r").await;
            let record = FastCgi::create_fastcgi_records(6, b"\nab");
            stream.write_all(&record[..4]).await.unwrap();
            tokio::task::yield_now().await;
            stream.write_all(&record[4..]).await.unwrap();
            wait_for_first_frame.await.unwrap();
            write_stdout(&mut stream, b"\x00\xffz").await;
            finish_response(&mut stream).await;

            read_request(&mut stream).await;
            write_stdout(&mut stream, b"Content-Type: text/plain\n\nagain").await;
            // PHP-CGI can send END_REQUEST directly after its final STDOUT record.
            stream.write_all(&FastCgi::create_fastcgi_records(3, &[0; 8])).await.unwrap();
        });

        let timeout = Duration::from_secs(3);
        let first = FastCgi::process_fastcgi_request(&mut first_request, timeout).await.unwrap();
        assert_eq!(first.get_status(), 201);
        assert_eq!(first.headers().get_all(http::header::SET_COOKIE).iter().count(), 2);
        let mut body = first.into_hyper().into_body();
        assert_eq!(body.frame().await.unwrap().unwrap().into_data().unwrap(), b"ab"[..]);
        continue_response.send(()).unwrap();
        assert_eq!(body.collect().await.unwrap().to_bytes(), b"\x00\xffz"[..]);

        let second = FastCgi::process_fastcgi_request(&mut second_request, timeout).await.unwrap();
        assert_eq!(second.into_hyper().into_body().collect().await.unwrap().to_bytes(), b"again"[..]);
        backend.await.unwrap();
    }

    #[tokio::test]
    async fn reuses_both_connections_after_concurrent_managed_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
        let mut first_request = request_for_backend(&listener);
        let mut second_request = request_for_backend(&listener);
        first_request.set_connection_semaphore(permits.clone());
        second_request.set_connection_semaphore(permits);
        let backend = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.unwrap();
            let (mut second, _) = listener.accept().await.unwrap();
            for _ in 0..2 {
                tokio::join!(read_request(&mut first), read_request(&mut second));
                tokio::join!(write_stdout(&mut first, b"Status: 204 No Content\r\n\r\n"), write_stdout(&mut second, b"Status: 204 No Content\r\n\r\n"));
                tokio::join!(finish_response(&mut first), finish_response(&mut second));
            }
        });

        for _ in 0..2 {
            let timeout = Duration::from_secs(3);
            let (first, second) = tokio::join!(FastCgi::process_fastcgi_request(&mut first_request, timeout), FastCgi::process_fastcgi_request(&mut second_request, timeout));
            assert_eq!(first.unwrap().get_status(), 204);
            assert_eq!(second.unwrap().get_status(), 204);
        }
        backend.await.unwrap();
    }

    #[tokio::test]
    async fn times_out_while_streaming_and_releases_the_connection_permit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut request = request_for_backend(&listener);
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        request.set_connection_semaphore(permits.clone());
        let backend = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            write_stdout(&mut stream, b"Content-Type: text/plain\r\n\r\npartial").await;
            // Keep the response incomplete until the client closes it.
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        });

        let response = FastCgi::process_fastcgi_request(&mut request, Duration::from_secs(1)).await.unwrap();
        assert_eq!(permits.available_permits(), 0);
        let error = response.into_hyper().into_body().collect().await.unwrap_err();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(permits.available_permits(), 1);
        backend.await.unwrap();
    }
}
