use http::HeaderValue;
use std::{
    io::{self, SeekFrom},
    pin::Pin,
    task::{Context, Poll, ready},
    time::SystemTime,
};

use crate::{
    http::{
        caching::range::{
            RangeParseResult, coalesce_overlapping_ranges, format_content_range, generate_multipart_boundary, get_range_header, multipart_closing_boundary, multipart_part_header, parse_range_header,
            should_process_range,
        },
        request_response::{
            body_error::{BodyError, box_err},
            gruxi_request::GruxiRequest,
        },
    },
    trace,
};

use futures::{Stream, stream};
use http_body_util::BodyExt;
use http_body_util::Full;
use http_body_util::combinators::BoxBody;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use tokio_util::io::ReaderStream;

const FILE_STREAM_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug)]
pub struct FileEntry {
    pub meta: FileMeta,
    pub content: ContentCache,
}

#[derive(Debug)]
pub struct ContentCache {
    pub raw: Option<Bytes>,
    pub gzip: Option<Bytes>,
}

#[derive(Clone, Debug)]
pub struct FileMeta {
    pub file_path: String,
    pub is_directory: bool,
    pub exists: bool,
    pub length: u64,
    pub mime_type: HeaderValue,
    pub last_modified: SystemTime,
    // Response caching headers
    pub etag_header: Option<HeaderValue>,
    pub last_modified_header: Option<HeaderValue>,
    pub expires_header: Option<HeaderValue>,
    pub cache_control_header: Option<HeaderValue>,
}

pub enum ContentResult {
    Full { encoding: Option<String>, buffered_content: Option<Bytes> },
    SingleRange { content_range: String },
    MultipartRange { content_type: String },
    RangeNotSatisfiable,
    Error,
}

impl FileEntry {
    /// Result type for range request handling
    /// Contains the body, encoding, optional content-range header, and status code
    pub async fn get_content_stream(&self, gruxi_request: &mut GruxiRequest) -> (BoxBody<Bytes, BodyError>, ContentResult) {
        // Check if this is a range request - clone the header value to avoid borrow issues
        let range_header_value = get_range_header(gruxi_request).and_then(|h| h.to_str().ok()).map(|s| s.to_string());

        if let Some(range_str) = range_header_value {
            // Check If-Range precondition before processing range
            if should_process_range(gruxi_request, self.meta.etag_header.as_ref().and_then(|value| value.to_str().ok()), &self.meta.last_modified) {
                let range_result = self.handle_range_request(&range_str).await;
                if let Some(result) = range_result {
                    return result;
                }
                // If range_result is None, fall through to serve full content
            }
        }

        // Serve full content (no range request or range not applicable)
        self.get_full_content_stream(gruxi_request).await
    }

    /// Handle a range request, returning None if we should serve full content instead
    async fn handle_range_request(&self, range_str: &str) -> Option<(BoxBody<Bytes, BodyError>, ContentResult)> {
        let content_length = self.meta.length;

        match parse_range_header(range_str) {
            RangeParseResult::NoRangeHeader | RangeParseResult::InvalidSyntax | RangeParseResult::UnsupportedUnit => {
                // Serve full content
                None
            }
            RangeParseResult::Ranges(ranges) => {
                let resolved_ranges = coalesce_overlapping_ranges(ranges.iter().filter_map(|range| range.resolve(content_length)).enumerate().collect());

                if resolved_ranges.is_empty() {
                    // No satisfiable ranges - this will be handled by the caller with 416 response
                    // Return a special marker (empty body with encoding indicating unsatisfiable)
                    trace!("No satisfiable ranges found");
                    return Some((empty_body(), ContentResult::RangeNotSatisfiable));
                }

                if resolved_ranges.len() == 1 {
                    let (start, end) = resolved_ranges[0];
                    Some(self.get_single_range_content(start, end).await)
                } else {
                    Some(self.get_multipart_range_content(&resolved_ranges).await)
                }
            }
        }
    }

    async fn get_single_range_content(&self, start: u64, end: u64) -> (BoxBody<Bytes, BodyError>, ContentResult) {
        let content_range = format_content_range(start, end, self.meta.length);
        self.stream_ranges(vec![RangeSegment::Range { start, length: end - start + 1 }], ContentResult::SingleRange { content_range })
            .await
    }

    async fn get_multipart_range_content(&self, resolved_ranges: &[(u64, u64)]) -> (BoxBody<Bytes, BodyError>, ContentResult) {
        let boundary = generate_multipart_boundary();
        let mut segments = Vec::with_capacity(resolved_ranges.len() * 3 + 1);
        for &(start, end) in resolved_ranges {
            let header = multipart_part_header(&boundary, self.meta.mime_type.to_str().unwrap_or_default(), start, end, self.meta.length);
            segments.push(RangeSegment::Framing(Bytes::from(header)));
            segments.push(RangeSegment::Range { start, length: end - start + 1 });
            segments.push(RangeSegment::Framing(Bytes::from_static(b"\r\n")));
        }
        segments.push(RangeSegment::Framing(Bytes::from(multipart_closing_boundary(&boundary))));

        let content_type = format!("multipart/byteranges; boundary={boundary}");
        self.stream_ranges(segments, ContentResult::MultipartRange { content_type }).await
    }

    async fn stream_ranges(&self, segments: Vec<RangeSegment>, result: ContentResult) -> (BoxBody<Bytes, BodyError>, ContentResult) {
        let Some(length) = segments.iter().try_fold(0u64, |total, segment| total.checked_add(segment.len())) else {
            trace!("Range response length overflow for {}", self.meta.file_path);
            return (empty_body(), ContentResult::Error);
        };

        if let Some(raw) = &self.content.raw
            && raw.len() as u64 >= self.meta.length
        {
            let raw = raw.clone();
            let chunks = stream::iter(segments.into_iter().map(move |segment| {
                let bytes = match segment {
                    RangeSegment::Framing(bytes) => bytes,
                    RangeSegment::Range { start, length } => raw.slice(start as usize..(start + length) as usize),
                };
                Ok(bytes)
            }));
            return (SizedFileBody::boxed(chunks, length), result);
        }

        let file = match File::open(&self.meta.file_path).await {
            Ok(file) => file,
            Err(error) => {
                trace!("Failed to open file {} for range response: {}", self.meta.file_path, error);
                return (empty_body(), ContentResult::Error);
            }
        };

        let chunks = stream::try_unfold((file, segments.into_iter(), 0u64), |(mut file, mut segments, mut remaining)| async move {
            if remaining == 0 {
                match segments.next() {
                    Some(RangeSegment::Framing(bytes)) => return Ok(Some((bytes, (file, segments, remaining)))),
                    Some(RangeSegment::Range { start, length }) => {
                        file.seek(SeekFrom::Start(start)).await?;
                        remaining = length;
                    }
                    None => return Ok(None),
                }
            }

            let chunk_size = remaining.min(FILE_STREAM_CHUNK_SIZE as u64) as usize;
            let mut chunk = vec![0; chunk_size];
            // Report a truncated file as a body error instead of ending the part early.
            file.read_exact(&mut chunk).await?;
            Ok(Some((Bytes::from(chunk), (file, segments, remaining - chunk_size as u64))))
        });
        (SizedFileBody::boxed(chunks, length), result)
    }

    /// Get the full content stream
    async fn get_full_content_stream(&self, gruxi_request: &mut GruxiRequest) -> (BoxBody<Bytes, BodyError>, ContentResult) {
        if self.content.raw.is_none() && self.content.gzip.is_none() {
            trace!("No cached file data content is present, so we return from the filesystem instead (full if small and stream if big)");

            // For smaller files (<= 128 KB), return full content, otherwise stream
            if self.meta.length <= 128 * 1024 {
                // Small file, return full
                let file_bytes = match tokio::fs::read(&self.meta.file_path).await {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        trace!("Failed to read file {} for full content: {}", self.meta.file_path, e);
                        return (empty_body(), ContentResult::Error);
                    }
                };
                let bytes = Bytes::from(file_bytes);
                let full_body = Full::new(bytes.clone()).map_err(|never| -> BodyError { match never {} });
                return (
                    BoxBody::new(full_body),
                    ContentResult::Full {
                        encoding: None,
                        buffered_content: Some(bytes),
                    },
                );
            }

            // Otherwise we stream, to maintain low memory usage by not loading the full file into memory
            let file = match File::open(&self.meta.file_path).await {
                Ok(f) => f,
                Err(e) => {
                    trace!("Failed to open file {} for streaming: {}", self.meta.file_path, e);
                    return (empty_body(), ContentResult::Error);
                }
            };

            let length = match file.metadata().await {
                Ok(metadata) => metadata.len(),
                Err(error) => {
                    trace!("Failed to get length of open file {}: {}", self.meta.file_path, error);
                    return (empty_body(), ContentResult::Error);
                }
            };
            let chunks = ReaderStream::with_capacity(file.take(length), FILE_STREAM_CHUNK_SIZE);
            return (
                SizedFileBody::boxed(chunks, length),
                ContentResult::Full {
                    encoding: None,
                    buffered_content: None,
                },
            );
        }

        // We prefer gzip if the client accepts it
        if gruxi_request.check_accepted_encoding("gzip")
            && let Some(gzip_content) = &self.content.gzip
        {
            trace!("Serving gzipped content from cache");
            let gzipped_bytes = gzip_content.clone();
            let boxbody = BoxBody::new(Full::new(gzipped_bytes.clone()).map_err(|never| -> BodyError { match never {} }));
            return (
                boxbody,
                ContentResult::Full {
                    encoding: Some("gzip".to_string()),
                    buffered_content: Some(gzipped_bytes),
                },
            );
        }

        // Otherwise serve raw content
        if let Some(raw_content) = &self.content.raw {
            trace!("Serving raw content from cache");
            let raw_bytes = raw_content.clone();
            let boxbody = BoxBody::new(Full::new(raw_bytes.clone()).map_err(|never| -> BodyError { match never {} }));
            return (
                boxbody,
                ContentResult::Full {
                    encoding: None,
                    buffered_content: Some(raw_bytes),
                },
            );
        }

        // If nothing falls to taste, return empty
        (empty_body(), ContentResult::Error)
    }
}

enum RangeSegment {
    Framing(Bytes),
    Range { start: u64, length: u64 },
}

impl RangeSegment {
    fn len(&self) -> u64 {
        match self {
            Self::Framing(bytes) => bytes.len() as u64,
            Self::Range { length, .. } => *length,
        }
    }
}

// Report the remaining length so Hyper can send Content-Length for file streams.
struct SizedFileBody<S> {
    chunks: Pin<Box<S>>,
    remaining: u64,
}

impl<S: Stream<Item = io::Result<Bytes>> + Send + Sync + 'static> SizedFileBody<S> {
    fn boxed(chunks: S, remaining: u64) -> BoxBody<Bytes, BodyError> {
        BoxBody::new(Self { chunks: Box::pin(chunks), remaining })
    }
}

impl<S: Stream<Item = io::Result<Bytes>>> Body for SizedFileBody<S> {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }

        let frame = match ready!(self.chunks.as_mut().poll_next(cx)) {
            Some(Ok(bytes)) => {
                self.remaining -= bytes.len() as u64;
                Ok(Frame::data(bytes))
            }
            Some(Err(error)) => Err(box_err(error)),
            None => Err(box_err(io::Error::new(io::ErrorKind::UnexpectedEof, "file stream ended before its declared length"))),
        };
        if frame.is_err() {
            self.remaining = 0;
        }
        Poll::Ready(Some(frame))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

fn empty_body() -> BoxBody<Bytes, BodyError> {
    BoxBody::new(Full::new(Bytes::new()).map_err(|never| -> BodyError { match never {} }))
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, sync::Arc, time::Duration};

    use http_body_util::Empty;
    use hyper_util::rt::TokioIo;

    use super::*;
    use crate::http::request_response::gruxi_response::GruxiResponse;

    fn file_entry(length: u64, raw: Option<Bytes>) -> FileEntry {
        FileEntry {
            meta: FileMeta {
                file_path: std::env::temp_dir().join(format!("gruxi-range-{}", uuid::Uuid::new_v4())).to_string_lossy().into_owned(),
                is_directory: false,
                exists: true,
                length,
                mime_type: HeaderValue::from_static("text/plain"),
                last_modified: SystemTime::UNIX_EPOCH,
                etag_header: None,
                last_modified_header: None,
                expires_header: None,
                cache_control_header: None,
            },
            content: ContentCache { raw, gzip: None },
        }
    }

    #[tokio::test]
    async fn full_disk_stream_has_exact_length_and_preserves_it_for_head() {
        let bytes = Bytes::from(vec![b'a'; 128 * 1024 + 7]);
        let entry = file_entry(bytes.len() as u64, None);
        tokio::fs::write(&entry.meta.file_path, &bytes).await.unwrap();

        let entry = Arc::new(entry);
        for (method, version) in [("GET", "HTTP/1.0"), ("GET", "HTTP/1.1"), ("HEAD", "HTTP/1.1")] {
            use tokio::io::AsyncWriteExt;

            let (mut client, server) = tokio::io::duplex(FILE_STREAM_CHUNK_SIZE);
            let service_entry = Arc::clone(&entry);
            let service = hyper::service::service_fn(move |request| {
                let entry = Arc::clone(&service_entry);
                async move {
                    let mut request = GruxiRequest::from_hyper(request);
                    let (body, result) = entry.get_content_stream(&mut request).await;
                    assert!(matches!(result, ContentResult::Full { buffered_content: None, .. }));
                    assert_eq!(body.size_hint().exact(), Some(entry.meta.length));
                    let mut response = GruxiResponse::new_with_body(200, body);
                    if request.get_http_method() == "HEAD" {
                        response.omit_head_body();
                    }
                    Ok::<_, Infallible>(response.into_hyper())
                }
            });
            let server = tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(server), service));
            client.write_all(format!("{method} / {version}\r\nHost: localhost\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut response)).await.unwrap().unwrap();
            let delimiter = response.windows(4).position(|bytes| bytes == b"\r\n\r\n").unwrap();
            let headers = String::from_utf8_lossy(&response[..delimiter]).to_ascii_lowercase();
            assert!(headers.lines().any(|header| header == format!("content-length: {}", bytes.len())), "{headers}");
            assert!(!headers.contains("transfer-encoding"));
            assert_eq!(&response[delimiter + 4..], if method == "HEAD" { &[][..] } else { bytes.as_ref() });
            server.await.unwrap().unwrap();
        }

        tokio::fs::remove_file(&entry.meta.file_path).await.unwrap();
    }

    #[tokio::test]
    async fn single_disk_range_is_chunked_and_has_an_exact_length() {
        let length = FILE_STREAM_CHUNK_SIZE as u64 + 7;
        let content = [b"prefix".as_slice(), &vec![b'a'; length as usize], b"suffix"].concat();
        let entry = file_entry(content.len() as u64, None);
        tokio::fs::write(&entry.meta.file_path, &content).await.unwrap();

        let (mut body, result) = entry.handle_range_request(&format!("bytes=6-{}", 6 + length - 1)).await.unwrap();
        assert!(matches!(result, ContentResult::SingleRange { .. }));
        assert_eq!(body.size_hint().exact(), Some(length));
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first, content[6..6 + FILE_STREAM_CHUNK_SIZE]);
        assert_eq!(body.size_hint().exact(), Some(7));
        assert_eq!(body.collect().await.unwrap().to_bytes(), content[6 + FILE_STREAM_CHUNK_SIZE..6 + length as usize]);

        let entry = Arc::new(entry);
        let (client, server) = tokio::io::duplex(FILE_STREAM_CHUNK_SIZE);
        let service_entry = Arc::clone(&entry);
        let service = hyper::service::service_fn(move |request| {
            let entry = Arc::clone(&service_entry);
            async move {
                let (body, result) = entry.get_content_stream(&mut GruxiRequest::from_hyper(request)).await;
                assert!(matches!(result, ContentResult::SingleRange { .. }));
                Ok::<_, Infallible>(GruxiResponse::new_with_body(206, body).into_hyper())
            }
        });
        let server = tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(server), service));
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client)).await.unwrap();
        let client = tokio::spawn(connection);
        let request = http::Request::builder()
            .uri("/")
            .header("Host", "example.com")
            .header("Connection", "close")
            .header("Range", format!("bytes=6-{}", 6 + length - 1))
            .body(Empty::<Bytes>::new())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.status(), http::StatusCode::PARTIAL_CONTENT);
            assert_eq!(response.headers()[http::header::CONTENT_LENGTH], length.to_string());
            assert_eq!(response.into_body().collect().await.unwrap().to_bytes(), content[6..6 + length as usize]);
            client.await.unwrap().unwrap();
            server.await.unwrap().unwrap();
        })
        .await
        .unwrap();

        tokio::fs::remove_file(&entry.meta.file_path).await.unwrap();
    }

    #[tokio::test]
    async fn multipart_ranges_preserve_order_framing_and_cached_slices() {
        let content = Bytes::from_static(b"0123456789");
        for cached in [false, true] {
            let entry = file_entry(content.len() as u64, cached.then(|| content.clone()));
            if !cached {
                tokio::fs::write(&entry.meta.file_path, &content).await.unwrap();
            }

            let (mut body, result) = entry.handle_range_request("bytes=7-8,1-2,2-3").await.unwrap();
            let ContentResult::MultipartRange { content_type } = result else {
                panic!("expected a multipart response")
            };
            let boundary = content_type.strip_prefix("multipart/byteranges; boundary=").unwrap();
            let first_header = format!("--{boundary}\r\nContent-Type: text/plain\r\nContent-Range: bytes 7-8/10\r\n\r\n");
            let rest = format!("\r\n--{boundary}\r\nContent-Type: text/plain\r\nContent-Range: bytes 1-3/10\r\n\r\n123\r\n--{boundary}--\r\n");
            assert_eq!(body.size_hint().exact(), Some((first_header.len() + 2 + rest.len()) as u64));
            assert_eq!(body.frame().await.unwrap().unwrap().into_data().unwrap(), first_header.as_bytes());
            let first_part = body.frame().await.unwrap().unwrap().into_data().unwrap();
            assert_eq!(first_part, "78");
            if cached {
                assert_eq!(first_part.as_ptr(), content.slice(7..9).as_ptr());
            }
            assert_eq!(body.collect().await.unwrap().to_bytes(), rest.as_bytes());

            if !cached {
                tokio::fs::remove_file(&entry.meta.file_path).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn disk_range_reports_unexpected_eof() {
        let entry = file_entry(10, None);
        tokio::fs::write(&entry.meta.file_path, b"012").await.unwrap();

        let (body, result) = entry.handle_range_request("bytes=1-7,1-5").await.unwrap();
        let ContentResult::SingleRange { content_range } = result else {
            panic!("expected overlapping ranges to coalesce")
        };
        assert_eq!(content_range, "bytes 1-7/10");
        let error = body.collect().await.unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::UnexpectedEof);

        tokio::fs::remove_file(&entry.meta.file_path).await.unwrap();
    }
}
