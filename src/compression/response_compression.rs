use crate::compression::compression_cache::get_compression_cache;
use crate::file::file_reader_cache::FileReaderCache;
use crate::http::request_response::gruxi_body::GruxiBody::Buffered;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::util::access_counters::ACCESS_COUNTERS;
use crate::{debug, trace};
use flate2::write::GzEncoder;
use http::{HeaderValue, header};
use hyper::body::Bytes;
use std::io::Write;

pub async fn maybe_compress_response(request: &GruxiRequest, response: &mut GruxiResponse, is_short_lived_caches_allowed: bool, file_reader_cache: &FileReaderCache) {
    // Responses without a body must never be touched
    let status = response.get_status();
    if status < 200 || status == 204 || status == 205 || status == 206 || status == 304 {
        return;
    }

    // Do not collect streamed bodies here: doing so would defeat streaming and can stall endless responses such as SSE.
    let Some(body_bytes) = response.get_buffered_body() else {
        return;
    };

    let content_encoding_header_option = response.headers().get(hyper::header::CONTENT_ENCODING);
    trace!("Checking if response should be compressed. Content-Encoding header: {:?}", content_encoding_header_option);

    match content_encoding_header_option {
        Some(_) => {
            // If content encoding is already present, we skip compression
            trace!("Content-Encoding header is already present, skipping compression");
            return;
        }
        None => {
            let headers = response.headers();
            // If cache control header has no-transform, we skip compression
            let cache_control_header_option = headers.get(hyper::header::CACHE_CONTROL);
            if let Some(cache_control_header) = cache_control_header_option
                && cache_control_header
                    .to_str()
                    .unwrap_or("")
                    .split(',')
                    .any(|directive| directive.trim().eq_ignore_ascii_case("no-transform"))
            {
                // If no-transform is present, we skip compression
                trace!("Cache-Control header contains no-transform, skipping compression");
                return;
            }
            // If content range is present, we skip compression
            let content_range_header_option = headers.get(hyper::header::CONTENT_RANGE);
            if content_range_header_option.is_some() {
                // If content range is present, we skip compression
                trace!("Content-Range header is present, skipping compression");
                return;
            }

            // If content encoding is not present, we consider compressing if it's a compressible type and size
            let content_type_header_option = headers.get(hyper::header::CONTENT_TYPE);
            if let Some(content_type_header) = content_type_header_option
                && request.check_accepted_encoding("gzip")
            {
                let content_length = body_bytes.len() as u64;
                let content_type = content_type_header.to_str().unwrap_or("");
                trace!("Compression check: Content-Type header: {}, Content-Length: {}", content_type, content_length);
                if !is_event_stream(content_type) && file_reader_cache.should_compress(content_type, content_length) {
                    trace!("Content is eligible for compression, will compress response");
                    compress_response(response, body_bytes, is_short_lived_caches_allowed).await;
                }
            }
        }
    }
}

fn is_event_stream(content_type: &str) -> bool {
    content_type.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/event-stream")
}

fn compression_cache_key(resource_id: &str, etag: Option<&str>) -> Option<String> {
    if resource_id.is_empty() {
        return None;
    }

    etag.filter(|etag| !etag.starts_with("W/")).map(|etag| format!("{}:{}", resource_id, etag))
}

async fn compress_response(response: &mut GruxiResponse, body_bytes: Bytes, is_short_lived_caches_allowed: bool) {
    // We hit the access counter for this resource, which will help us determine what to keep in the compression cache
    let mut should_cache = false;
    let resource_id = response.get_resource_id();
    let etag = response.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).map(str::to_owned);
    let cache_key = compression_cache_key(&resource_id, etag.as_deref());

    // If we have a resource ID, we record the access and check if we have a cached compressed version
    if is_short_lived_caches_allowed && let Some(cache_key) = &cache_key {
        let hits_ceiling = ACCESS_COUNTERS.compression_access_counter.record_access(&resource_id);
        trace!("Recorded access for resource ID {}. Hits ceiling: {}", resource_id, hits_ceiling);
        should_cache = hits_ceiling;

        if should_cache && let Some(cached_compressed_response) = get_compression_cache().get(cache_key).await {
            trace!("Found cached compressed response for resource ID {}, using cached version", resource_id);
            apply_compressed_representation(response, cached_compressed_response);
            return;
        }
    }

    // Compression is CPU-bound, so keep it off the async runtime worker.
    let compressed_bytes = match tokio::task::spawn_blocking(move || compress_content(&body_bytes)).await {
        Ok(Ok(bytes)) => Bytes::from(bytes),
        Ok(Err(e)) => {
            debug!("Gzip compression failed: {}", e);
            return;
        }
        Err(e) => {
            debug!("Gzip compression task failed: {}", e);
            return;
        }
    };

    if should_cache && let Some(cache_key) = cache_key {
        trace!("Caching compressed response for resource ID {}", resource_id);
        get_compression_cache().insert(cache_key, compressed_bytes.clone()).await;
    }

    apply_compressed_representation(response, compressed_bytes);
}

fn apply_compressed_representation(response: &mut GruxiResponse, compressed_bytes: Bytes) {
    response.set_body(Buffered(compressed_bytes));
    let headers = response.headers_mut();
    headers.remove(header::CONTENT_LENGTH);
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    weaken_etag(headers);
    ensure_vary_accept_encoding(headers);
}

fn weaken_etag(headers: &mut http::HeaderMap) {
    let Some(etag) = headers.get(header::ETAG) else {
        return;
    };
    if etag.as_bytes().starts_with(b"W/") {
        return;
    }
    let mut weak_etag = Vec::with_capacity(etag.as_bytes().len() + 2);
    weak_etag.extend_from_slice(b"W/");
    weak_etag.extend_from_slice(etag.as_bytes());
    if let Ok(weak_etag) = HeaderValue::from_bytes(&weak_etag) {
        headers.insert(header::ETAG, weak_etag);
    }
}

fn ensure_vary_accept_encoding(headers: &mut http::HeaderMap) {
    let has_accept_encoding = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|token| token.trim() == "*" || token.trim().eq_ignore_ascii_case("accept-encoding"));

    if !has_accept_encoding {
        headers.append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
}

// Compress content using gzip
pub fn compress_content(content: &[u8]) -> Result<Vec<u8>, std::io::Error> {
    let mut compressed_bytes = Vec::with_capacity(content.len() / 2);
    let mut encoder = GzEncoder::new(&mut compressed_bytes, flate2::Compression::new(2));
    encoder.write_all(content)?;
    encoder.finish()?;
    Ok(compressed_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{file_cache::FileCache, gzip::Gzip, http_caching::HttpCaching};
    use crate::http::request_response::body_error::BodyError;
    use flate2::read::GzDecoder;
    use http_body_util::{BodyExt, Full};
    use hyper::Request;
    use std::io::Read;

    fn gzip_request() -> GruxiRequest {
        GruxiRequest::new(Request::builder().uri("/").header("Host", "localhost").header("Accept-Encoding", "gzip").body(Bytes::new()).unwrap())
    }

    fn compressible_body() -> Bytes {
        Bytes::from(vec![b'a'; 2048])
    }

    fn gzip_file_reader_cache() -> FileReaderCache {
        let gzip = Gzip {
            is_enabled: true,
            compressible_content_types: vec!["text/".into(), "Text/Event-Stream".into()],
        };
        FileReaderCache::from_settings(Some(&FileCache::new()), Some(&HttpCaching::new()), false, &gzip)
    }

    #[tokio::test]
    async fn streamed_responses_are_not_buffered_or_compressed() {
        let body = Full::new(compressible_body()).map_err(|never| -> BodyError { match never {} }).boxed();
        let mut response = GruxiResponse::new_with_body(200, body);
        response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
        response.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from_static("2048"));
        let file_reader_cache = gzip_file_reader_cache();
        maybe_compress_response(&gzip_request(), &mut response, false, &file_reader_cache).await;

        assert!(response.get_buffered_body().is_none());
        assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "2048");
        let bytes = response.into_hyper().into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes, compressible_body());
    }

    #[tokio::test]
    async fn event_streams_are_not_compressed() {
        let body = compressible_body();
        let mut response = GruxiResponse::new_with_bytes(200, body.clone());
        response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("Text/Event-Stream; charset=utf-8"));

        let file_reader_cache = gzip_file_reader_cache();
        assert!(file_reader_cache.should_compress("Text/Event-Stream; charset=utf-8", body.len() as u64));
        maybe_compress_response(&gzip_request(), &mut response, false, &file_reader_cache).await;

        assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(response.get_buffered_body().unwrap(), body);
    }

    #[tokio::test]
    async fn compression_updates_representation_headers_without_discarding_vary() {
        let file_reader_cache = gzip_file_reader_cache();
        let mut response = GruxiResponse::new_with_bytes(200, compressible_body());
        response.set_resource_id("asset.css".to_string());
        response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/css"));
        response.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from_static("2048"));
        response.headers_mut().insert(header::ETAG, HeaderValue::from_static("\"v1\""));
        response.headers_mut().insert(header::VARY, HeaderValue::from_static("Origin"));

        maybe_compress_response(&gzip_request(), &mut response, false, &file_reader_cache).await;

        assert_eq!(response.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());
        assert_eq!(response.headers().get(header::ETAG).unwrap(), "W/\"v1\"");
        let vary: Vec<_> = response.headers().get_all(header::VARY).iter().map(|value| value.to_str().unwrap()).collect();
        assert_eq!(vary, vec!["Origin", "Accept-Encoding"]);
        let compressed = response.get_buffered_body().unwrap();
        let mut decoder = GzDecoder::new(compressed.as_ref());
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).unwrap();
        assert_eq!(decompressed, compressible_body());
    }

    #[tokio::test]
    async fn existing_accept_encoding_vary_is_not_duplicated() {
        let mut response = GruxiResponse::new_with_bytes(200, compressible_body());
        response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/css"));
        response.headers_mut().insert(header::VARY, HeaderValue::from_static("Origin, accept-encoding"));

        let file_reader_cache = gzip_file_reader_cache();
        maybe_compress_response(&gzip_request(), &mut response, false, &file_reader_cache).await;

        assert_eq!(response.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
        let vary: Vec<_> = response.headers().get_all(header::VARY).iter().map(|value| value.to_str().unwrap()).collect();
        assert_eq!(vary, vec!["Origin, accept-encoding"]);
    }

    #[test]
    fn compression_cache_key_includes_the_representation_etag() {
        let old_version = compression_cache_key("asset.css", Some("\"v1\"")).unwrap();
        let new_version = compression_cache_key("asset.css", Some("\"v2\"")).unwrap();
        assert_ne!(old_version, new_version);
        assert_eq!(compression_cache_key("asset.css", Some("W/\"v1\"")), None);
        assert_eq!(compression_cache_key("asset.css", None), None);
    }
}
