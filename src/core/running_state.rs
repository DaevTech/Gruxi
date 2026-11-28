use crate::{compression::compression_cache::CompressionCache, debug, file::file_reader_cache::FileReaderCache, http::client::http_client::HttpClient};

pub struct RunningState {
    file_reader_cache: FileReaderCache,
    http_client: HttpClient,
    compression_cache: CompressionCache,
}

impl RunningState {
    pub async fn new() -> Self {
        // Start file read cache
        let file_reader_cache = FileReaderCache::new();
        debug!("File reader cache initialized");

        // Initialize http clients
        let http_client = HttpClient::new();
        debug!("HTTP client initialized");

        // Start compression cache
        let compression_cache = CompressionCache::new();
        debug!("Compression cache initialized");

        RunningState {
            file_reader_cache,
            http_client,
            compression_cache,
        }
    }

    pub fn get_file_reader_cache(&self) -> &FileReaderCache {
        &self.file_reader_cache
    }

    pub fn get_http_client(&self) -> &HttpClient {
        &self.http_client
    }

    pub fn get_compression_cache(&self) -> &CompressionCache {
        &self.compression_cache
    }
}
