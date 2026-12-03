use crate::error;
use crate::file::file_entry::ContentResult;
use crate::file::file_reader_cache::get_file_reader_cache;
use crate::http::http_util::trailing_slash_check;
use crate::http::request_handlers::processors::processor_manager::ProcessorManager;
use crate::runtime::binding_manager::BindingRuntime;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::{
    config::site::Site,
    error::{
        gruxi_error::GruxiError,
        gruxi_error_enums::{GruxiErrorKind, StaticFileProcessorError},
    },
    file::{file_util::check_path_secure, normalized_path::NormalizedPath},
    http::{
        caching::{
            etag::handle_conditional_headers,
            range::{accept_ranges_bytes, format_content_range_unsatisfiable},
        },
        request_handlers::processor_trait::ProcessorTrait,
        request_response::{gruxi_request::GruxiRequest, gruxi_response::GruxiResponse},
    },
    trace, warn,
};
use http::HeaderName;
use hyper::header::HeaderValue;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StaticFileProcessor {
    pub id: String,                            // Unique identifier for the processor
    pub web_root: String,                      // Web root directory for static files
    pub web_root_index_file_list: Vec<String>, // List of index files to look for in directories

    // Calculated fields (not serialized)
    #[serde(skip)]
    normalized_web_root: Option<NormalizedPath>,
}

impl StaticFileProcessor {
    pub fn new(web_root: String, web_root_index_file_list: Vec<String>) -> Self {
        let id = Uuid::new_v4().to_string();
        Self {
            id,
            web_root,
            web_root_index_file_list,
            normalized_web_root: None,
        }
    }
}

impl ProcessorTrait for StaticFileProcessor {
    fn initialize(&mut self) {
        self.normalized_web_root = match NormalizedPath::new(&self.web_root, "", true) {
            Ok(path) => Some(path),
            Err(_) => {
                error!("Failed to normalize web root path: {}", self.web_root);
                None
            }
        };
    }

    fn sanitize(&mut self) {
        // Trim whitespace from web root
        self.web_root = self.web_root.trim().to_string();

        // Convert backslashes to forward slashes in web root (for Windows paths)
        self.web_root = self.web_root.replace("\\", "/");

        // Trim whitespace from each index file and remove empty entries
        self.web_root_index_file_list = self.web_root_index_file_list.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();

        // For index files, remove any non-allowed characters (basic sanitization)
        for file in &mut self.web_root_index_file_list {
            *file = file.replace("..", ""); // Prevent directory traversal
            *file = file.replace("\\", "/"); // Normalize slashes
            *file = file.replace("//", "/"); // Remove double slashes
        }
    }

    fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        // Validate web root
        if self.web_root.trim().is_empty() {
            errors.push("Web root cannot be empty".to_string());
        }

        // Validate that web root can be normalized
        let normalized_path_result = NormalizedPath::new(&self.web_root, "", true);
        if normalized_path_result.is_err() {
            errors.push(format!("Web root path is invalid: '{}' - Check strange characters and path format", self.web_root));
        }

        // Validate index file list
        for (idx, file) in self.web_root_index_file_list.iter().enumerate() {
            if file.trim().is_empty() {
                errors.push(format!("Index file at position {} cannot be empty", idx + 1));
            }
        }

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }

    async fn handle_request(&self, gruxi_request: &mut GruxiRequest, site: &Site, _binding_runtime: &BindingRuntime, _processors: &ProcessorManager) -> Result<GruxiResponse, GruxiError> {
        let Some(web_root) = self.normalized_web_root.as_ref() else {
            error!("StaticFileProcessor web root is not initialized as expected for id: '{}'", self.id);
            return Err(static_file_not_found());
        };
        let web_root = web_root.get_full_path();
        let path = gruxi_request.get_path();
        let mut normalized_path = NormalizedPath::new(web_root, path, false).map_err(|_| {
            trace!("Failed or rejected to normalize request path: {}", path);
            static_file_not_found()
        })?;

        let core_config = get_configuration_manager().get_core().load();
        let blocked_patterns = &core_config.server_settings.blocked_file_patterns;
        if !check_path_secure(web_root, &normalized_path, blocked_patterns).await {
            return Err(GruxiError::new_with_kind_only(GruxiErrorKind::StaticFileProcessor(StaticFileProcessorError::FileBlockedDueToSecurity(
                normalized_path.get_full_path().to_string(),
            ))));
        }

        let file_reader_cache = get_file_reader_cache();
        let mut file_data = file_reader_cache.get_file_metadata(normalized_path.get_full_path()).await;

        if let Err(response) = trailing_slash_check(file_data.clone(), path) {
            return Ok(response);
        }

        if !file_data.meta.exists && site.has_rewrite_function("OnlyWebRootIndexForSubdirs") {
            trace!("[OnlyWebRootIndexForSubdirs] Rewriting request path {} to root dir due to rewrite function", path);
            normalized_path.set_path("/", true).map_err(|_| static_file_not_found())?;
            file_data = file_reader_cache.get_file_metadata(normalized_path.get_full_path()).await;
        }

        if !file_data.meta.exists {
            trace!("File does not exist: {}", normalized_path.get_full_path());
            return Err(static_file_not_found());
        }

        if file_data.meta.is_directory {
            let directory_path = normalized_path.get_path().trim_end_matches('/').to_string();
            for file in &self.web_root_index_file_list {
                let index_path = format!("{}/{}", directory_path, file);
                if normalized_path.set_path(&index_path, false).is_err()
                    || !check_path_secure(web_root, &normalized_path, blocked_patterns).await
                {
                    continue;
                }

                let candidate = file_reader_cache.get_file_metadata(normalized_path.get_full_path()).await;
                if candidate.meta.exists && !candidate.meta.is_directory {
                    file_data = candidate;
                    break;
                }
            }

            if file_data.meta.is_directory {
                trace!("Did not find index file in: {}", directory_path);
                return Err(static_file_not_found());
            }
        }

        if !matches!(gruxi_request.get_http_method(), "GET" | "HEAD") {
            let mut response = GruxiResponse::new_empty_with_status(hyper::StatusCode::METHOD_NOT_ALLOWED.as_u16());
            response.headers_mut().insert(hyper::header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return Ok(response);
        }

        // Evaluate preconditions before loading content or selecting a range.
        if let Some(etag) = file_data.meta.etag_header.as_ref() {
            let mut response = GruxiResponse::new_empty_with_status(200);
            if handle_conditional_headers(gruxi_request, &mut response, etag, &file_data.meta.last_modified) {
                return Ok(response);
            }
        }

        let file_data = file_reader_cache.load_file_content(file_data).await;
        // Get a stream of the file content, based on the accept-encoding header and range requests
        let (stream, content_result) = file_data.get_content_stream(gruxi_request).await;

        // Determine response status and handle range-specific logic
        let (status_code, content_type_override, content_range_header, encoding, buffered_content) = match content_result {
            ContentResult::SingleRange { content_range } => {
                // Single range - 206 Partial Content
                (206, None, Some(content_range), None, None)
            }
            ContentResult::MultipartRange { content_type } => {
                // Multiple ranges - 206 Partial Content with multipart/byteranges
                (206, Some(content_type), None, None, None)
            }
            ContentResult::RangeNotSatisfiable => {
                // 416 Range Not Satisfiable
                let mut response = GruxiResponse::new_empty_with_status(416);
                // Add Content-Range header with unsatisfiable indicator
                let content_range = format_content_range_unsatisfiable(file_data.meta.length);
                if let Ok(header_value) = HeaderValue::from_str(&content_range) {
                    response.headers_mut().insert(hyper::header::CONTENT_RANGE, header_value);
                }
                // Add Accept-Ranges header
                response.headers_mut().insert(hyper::header::ACCEPT_RANGES, accept_ranges_bytes());
                return Ok(response);
            }
            ContentResult::Full { encoding, buffered_content } => {
                // Normal 200 OK response
                (200, None, None, encoding, buffered_content)
            }
            ContentResult::Error => {
                // If there was an error getting the content, we return a 404 Not Found to avoid revealing information
                trace!("Error getting content stream for file: {}", normalized_path.get_full_path());
                return Err(static_file_not_found());
            }
        };

        let mut response = match buffered_content {
            Some(bytes) => GruxiResponse::new_with_bytes(status_code, bytes),
            None => GruxiResponse::new_with_body(status_code, stream),
        };

        // Set a resource id on the response, for caching
        response.set_resource_id(normalized_path.get_full_path().to_string());

        // Set Content-Range header for single range responses
        if let Some(content_range) = content_range_header
            && let Ok(header_value) = HeaderValue::from_str(&content_range)
        {
            response.headers_mut().insert(hyper::header::CONTENT_RANGE, header_value);
        }

        // Set content type (override for multipart ranges)
        let content_type = content_type_override.as_deref().unwrap_or(&file_data.meta.mime_type);
        let header_value = HeaderValue::from_str(content_type);
        match header_value {
            Err(e) => {
                warn!(
                    "Failed to set content type header for file: {} with mime type: {}. Error: {}",
                    normalized_path.get_full_path(),
                    content_type,
                    e
                );
            }
            Ok(value) => {
                response.headers_mut().insert(hyper::header::CONTENT_TYPE, value);
            }
        }

        // Set content encoding if gzipped (only for non-range requests)
        if let Some(encoding) = encoding
            && encoding == "gzip"
        {
            let header_value = HeaderValue::from_str("gzip");
            match header_value {
                Err(e) => {
                    warn!("Failed to set content encoding header for file: {} with gzip. Error: {}", normalized_path.get_full_path(), e);
                }
                Ok(value) => {
                    response.headers_mut().insert(hyper::header::CONTENT_ENCODING, value);
                }
            }
        }

        // Always add Accept-Ranges header to indicate range request support
        response.headers_mut().insert(hyper::header::ACCEPT_RANGES, accept_ranges_bytes());

        // Set ETag header, if available
        StaticFileProcessor::add_caching_headers(file_data.meta.etag_header.as_ref(), hyper::header::ETAG, &mut response, normalized_path.get_full_path());

        // Set Last-Modified header, if available
        StaticFileProcessor::add_caching_headers(
            file_data.meta.last_modified_header.as_ref(),
            hyper::header::LAST_MODIFIED,
            &mut response,
            normalized_path.get_full_path(),
        );

        // Set Expires header, if available
        StaticFileProcessor::add_caching_headers(file_data.meta.expires_header.as_ref(), hyper::header::EXPIRES, &mut response, normalized_path.get_full_path());

        // Set cache-control header, if available
        StaticFileProcessor::add_caching_headers(
            file_data.meta.cache_control_header.as_ref(),
            hyper::header::CACHE_CONTROL,
            &mut response,
            normalized_path.get_full_path(),
        );

        Ok(response)
    }

    fn get_type(&self) -> String {
        "static".to_string()
    }

    fn get_default_pretty_name(&self) -> String {
        "Static File Processor".to_string()
    }
}

fn static_file_not_found() -> GruxiError {
    GruxiError::new_with_kind_only(GruxiErrorKind::StaticFileProcessor(StaticFileProcessorError::FileNotFound))
}

impl StaticFileProcessor {
    fn add_caching_headers(header_value_option: Option<&String>, header_name: HeaderName, response: &mut GruxiResponse, file_path: &str) {
        if let Some(header_value_string) = header_value_option {
            let header_value = HeaderValue::from_str(header_value_string);
            match header_value {
                Err(e) => {
                    warn!("Failed to set header: {} for file: {} with value: {}. Error: {}", header_name, file_path, header_value_string, e);
                }
                Ok(value) => {
                    response.headers_mut().insert(header_name, value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::binding::Binding;
    use hyper::body::Bytes;

    fn test_binding_runtime() -> BindingRuntime {
        BindingRuntime::new(Binding::new())
    }

    #[tokio::test]
    async fn blocked_directories_do_not_redirect() {
        let dir = std::env::temp_dir().join(format!("gruxi-static-blocked-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let mut processor = StaticFileProcessor::new(dir.to_string_lossy().to_string(), vec![]);
        processor.initialize();
        let site = Site::new();
        let binding = test_binding_runtime();
        let processors = ProcessorManager::from_site(&site);

        for name in [".git", "private.CoNf"] {
            for exists in [false, true] {
                if exists {
                    std::fs::create_dir(dir.join(name)).unwrap();
                }
                let request = hyper::Request::builder().uri(format!("/{name}")).body(Bytes::new()).unwrap();
                let mut request = GruxiRequest::new(request);
                assert!(processor.handle_request(&mut request, &site, &binding, &processors).await.is_err());
            }
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn conditional_range_request_does_not_load_file_content() {
        let dir = std::env::temp_dir().join(format!("gruxi-static-conditional-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("sample.txt"), "file content").unwrap();

        let mut processor = StaticFileProcessor::new(dir.to_string_lossy().to_string(), vec![]);
        processor.initialize();
        let site = Site::new();
        let file_path = NormalizedPath::new(dir.to_str().unwrap(), "/sample.txt", false).unwrap();
        let file_path = file_path.get_full_path();
        let cache = get_file_reader_cache();
        let etag = cache.get_file_metadata(file_path).await.meta.etag_header.clone().unwrap();
        let request = hyper::Request::builder()
            .uri("/sample.txt")
            .header(hyper::header::IF_NONE_MATCH, &etag)
            .header(hyper::header::RANGE, "bytes=0-1")
            .body(Bytes::new())
            .unwrap();
        let mut request = GruxiRequest::new(request);
        let response = processor.handle_request(&mut request, &site, &test_binding_runtime(), &ProcessorManager::from_site(&site)).await.unwrap();
        assert_eq!(response.get_status(), 304);
        assert_eq!(response.headers()[hyper::header::ETAG], etag);
        assert!(cache.get_file_metadata(file_path).await.content.raw.is_none());

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn later_index_files_are_found_when_earlier_ones_are_missing() {
        let dir = std::env::temp_dir().join(format!("gruxi-static-index-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("index.htm"), "root").unwrap();
        std::fs::write(dir.join("sub").join("default.html"), "sub").unwrap();

        let mut processor = StaticFileProcessor::new(dir.to_string_lossy().to_string(), vec!["index.html".to_string(), "index.htm".to_string(), "default.html".to_string()]);
        processor.initialize();
        let site = Site::new();
        let binding_runtime = test_binding_runtime();
        let processors = ProcessorManager::from_site(&site);

        for (uri, expected) in [("http://localhost/", "root"), ("http://localhost/sub/", "sub")] {
            let request = hyper::Request::builder().uri(uri).header("Host", "localhost").body(Bytes::new()).unwrap();
            let mut gruxi_request = GruxiRequest::new(request);
            let mut response = processor.handle_request(&mut gruxi_request, &site, &binding_runtime, &processors).await.unwrap();
            assert_eq!(response.get_status(), 200, "uri {}", uri);
            assert_eq!(response.get_body_bytes().await, Bytes::from(expected), "uri {}", uri);
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn reinitializing_static_processor_updates_web_root() {
    let mut processor = StaticFileProcessor::new("./www-default".into(), vec![]);
    processor.initialize();
    processor.web_root = "./www-testing".into();
    processor.initialize();
    let expected = NormalizedPath::new("./www-testing", "", true).unwrap();
    assert_eq!(processor.normalized_web_root.as_ref().unwrap().get_full_path(), expected.get_full_path());
}
