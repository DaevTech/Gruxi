use http::HeaderValue;
use std::{
    fs::{File, Metadata},
    io::{self, Read},
    sync::Arc,
    time::{Duration, SystemTime},
};

use crate::{
    compression::{compression_policy::CompressionPolicy, response_compression::compress_content},
    config::{file_cache::FileCache, gzip::Gzip, http_caching::HttpCaching},
    file::file_entry::{ContentCache, FileEntry, FileMeta},
    http::caching::etag::etag_strong_from_metadata,
    trace,
    util::access_counters::ACCESS_COUNTERS,
    warn,
};

use dashmap::DashMap;
use hyper::body::Bytes;
use moka::future::Cache;
use tokio::sync::OnceCell;

pub(crate) const DEFAULT_CACHE_CAPACITY: u64 = 1000;
const DEFAULT_CACHE_TTL: u64 = 60; // in seconds
const DEFAULT_MAX_FILE_SIZE: u64 = 1024 * 1024; // 1 MB

#[derive(Debug)]
pub struct FileReaderCache {
    // General cache settings
    is_caching_enabled: bool,
    max_file_size: u64,

    // Metadata and its lazily loaded content share one cache entry and expiration.
    cache: Cache<String, Arc<CachedFile>>,

    // 404 cache
    cache_404: Cache<String, ()>,

    // Short lived cache when primary cache is disabled
    cache_short_lived: Option<Cache<String, Arc<FileEntry>>>,

    // Compression related
    gzip_enabled: bool,
    compression_policy: CompressionPolicy,

    // Caching related headers
    etag_enabled: bool,
    last_modified_header_enabled: bool,
    expires_header_enabled: bool,
    cache_control_header_enabled: bool,
    cache_control_header_cache: DashMap<String, HeaderValue>,
}

#[derive(Debug)]
struct CachedFile {
    metadata: Arc<FileEntry>,
    loaded: OnceCell<Arc<FileEntry>>,
}

impl CachedFile {
    fn new(metadata: Arc<FileEntry>) -> Self {
        Self { metadata, loaded: OnceCell::new() }
    }

    fn entry(&self) -> Arc<FileEntry> {
        self.loaded.get().unwrap_or(&self.metadata).clone()
    }
}

impl Default for FileReaderCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FileReaderCache {
    pub fn new() -> Self {
        FileReaderCache {
            is_caching_enabled: false,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            cache: Cache::builder().max_capacity(DEFAULT_CACHE_CAPACITY).time_to_live(Duration::from_secs(DEFAULT_CACHE_TTL)).build(),
            cache_404: Cache::builder().max_capacity(DEFAULT_CACHE_CAPACITY).time_to_live(Duration::from_secs(DEFAULT_CACHE_TTL)).build(),
            cache_short_lived: None,
            gzip_enabled: false,
            compression_policy: CompressionPolicy::new(Vec::new()),
            etag_enabled: false,
            last_modified_header_enabled: false,
            expires_header_enabled: false,
            cache_control_header_enabled: false,
            cache_control_header_cache: DashMap::new(),
        }
    }

    pub fn from_settings(file_cache_config: Option<&FileCache>, http_caching_config: Option<&HttpCaching>, is_short_lived_caches_allowed: bool, gzip_config: &Gzip) -> Self {
        // Get some data from file cache config
        let is_caching_enabled = file_cache_config.is_some();
        let defaults = FileCache::new();
        let file_cache_config = file_cache_config.unwrap_or(&defaults);
        let max_file_size = file_cache_config.cache_max_size_per_file;
        let capacity = file_cache_config.cache_item_size;
        let max_item_lifetime = file_cache_config.max_item_lifetime;

        // Compression
        let gzip_enabled = gzip_config.is_enabled;
        let compression_policy = CompressionPolicy::new(gzip_config.compressible_content_types.clone());

        // HTTP caching related settings
        let cache_control_header_cache = DashMap::new();

        // Create the actual caches
        let cache = Cache::builder().max_capacity(capacity).time_to_live(Duration::from_secs(max_item_lifetime)).build();

        // 404 cache
        let cache_404 = Cache::builder().max_capacity(DEFAULT_CACHE_CAPACITY).time_to_live(Duration::from_secs(max_item_lifetime)).build();

        // Short lived cache when primary cache is disabled
        let cache_short_lived = if !is_caching_enabled && is_short_lived_caches_allowed {
            let cache = Cache::builder().max_capacity(capacity).time_to_live(Duration::from_secs(10)).build();
            Some(cache) // Initialize short-lived cache
        } else {
            None
        };

        FileReaderCache {
            cache,
            cache_404,
            is_caching_enabled,
            max_file_size,
            gzip_enabled,
            compression_policy,
            etag_enabled: http_caching_config.is_some_and(HttpCaching::is_etag_enabled),
            last_modified_header_enabled: http_caching_config.is_some_and(HttpCaching::is_last_modified_enabled),
            expires_header_enabled: http_caching_config.is_some_and(HttpCaching::is_expires_enabled),
            cache_control_header_enabled: http_caching_config.is_some_and(HttpCaching::is_cache_control_enabled),
            cache_control_header_cache,
            cache_short_lived,
        }
    }
    pub fn get_cache_max_capacity(&self) -> u64 {
        self.cache.policy().max_capacity().unwrap_or_default()
    }

    pub fn get_current_item_count(&self) -> u64 {
        self.cache.entry_count()
    }

    pub fn get_404_cache_item_count(&self) -> u64 {
        self.cache_404.entry_count()
    }

    pub fn get_404_cache_max_capacity(&self) -> u64 {
        self.cache_404.policy().max_capacity().unwrap_or_default()
    }

    pub async fn clear_cache(&self) {
        // Clear primary cache and 404 cache
        self.cache.invalidate_all();
        self.cache_404.invalidate_all();
        if let Some(cache) = &self.cache_short_lived {
            cache.invalidate_all();
        }

        // Await for the pending tasks to complete, to ensure that the cache is fully cleared before proceeding
        self.cache.run_pending_tasks().await;
        self.cache_404.run_pending_tasks().await;
        if let Some(cache) = &self.cache_short_lived {
            cache.run_pending_tasks().await;
        }

        // Clear compression policy cache, which caches whether a MIME type is compressible or not
        self.compression_policy.clear_cache();

        trace!("File reader cache cleared");
    }

    fn get_empty_file_with_path(&self, file_path: &str) -> Arc<FileEntry> {
        Arc::new(FileEntry {
            meta: FileMeta {
                file_path: file_path.to_string(),
                is_directory: false,
                exists: false,
                length: 0,
                mime_type: HeaderValue::from_static(""),
                last_modified: SystemTime::now(),
                etag_header: None,
                last_modified_header: None,
                expires_header: None,
                cache_control_header: None,
            },
            content: ContentCache { raw: None, gzip: None },
        })
    }

    pub async fn get_file(&self, file_path: &str) -> Arc<FileEntry> {
        let entry = self.get_file_metadata(file_path).await;
        self.load_file_content(entry).await
    }

    pub async fn get_file_metadata(&self, file_path: &str) -> Arc<FileEntry> {
        self.try_get_file_metadata(file_path).await.unwrap_or_else(|_| self.get_empty_file_with_path(file_path))
    }

    pub(crate) async fn try_get_file_metadata(&self, file_path: &str) -> io::Result<Arc<FileEntry>> {
        let error = if self.is_caching_enabled {
            if let Some(entry) = self.cache.get(file_path).await {
                return Ok(entry.entry());
            }
            if self.cache_404.get(file_path).await.is_some() {
                return Ok(self.get_empty_file_with_path(file_path));
            }

            let result = self
                .cache
                .try_get_with_by_ref(file_path, async {
                    match self.get_fresh_metadata(file_path).await {
                        Ok(metadata) => Ok(Arc::new(CachedFile::new(metadata))),
                        Err(error) => {
                            if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
                                self.cache_404.insert(file_path.to_string(), ()).await;
                            }
                            Err(error)
                        }
                    }
                })
                .await;
            match result {
                Ok(entry) => return Ok(entry.entry()),
                Err(error) => io::Error::new(error.kind(), error),
            }
        } else {
            if let Some(cache) = &self.cache_short_lived
                && let Some(entry) = cache.get(file_path).await
            {
                return Ok(entry);
            }
            match self.get_fresh_metadata(file_path).await {
                Ok(entry) => return Ok(entry),
                Err(error) => error,
            }
        };

        match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(self.get_empty_file_with_path(file_path)),
            _ => Err(error),
        }
    }

    pub async fn load_file_content(&self, entry: Arc<FileEntry>) -> Arc<FileEntry> {
        if !entry.meta.exists || entry.meta.is_directory || entry.meta.length > self.max_file_size || entry.content.raw.is_some() {
            return entry;
        }

        let file_path = &entry.meta.file_path;
        if self.is_caching_enabled {
            if let Some(cached) = self.cache.get(file_path).await {
                return match cached.loaded.get_or_try_init(|| self.read_file_content(&cached.metadata)).await {
                    Ok(loaded) => loaded.clone(),
                    Err(_) => cached.entry(),
                };
            }
        } else if let Some(cache) = &self.cache_short_lived
            && ACCESS_COUNTERS.file_access_counter.record_access(file_path)
        {
            return cache.optionally_get_with_by_ref(file_path, async { self.read_file_content(&entry).await.ok() }).await.unwrap_or(entry);
        }
        entry
    }

    async fn get_fresh_metadata(&self, file_path: &str) -> io::Result<Arc<FileEntry>> {
        let metadata = tokio::fs::metadata(file_path).await?;
        Ok(Arc::new(FileEntry {
            meta: self.build_file_meta(file_path, &metadata, metadata.len()),
            content: ContentCache { raw: None, gzip: None },
        }))
    }

    fn build_file_meta(&self, file_path: &str, metadata: &Metadata, length: u64) -> FileMeta {
        let is_directory = metadata.is_dir();
        let last_modified = metadata.modified().unwrap_or_else(|_| SystemTime::now());

        // Determine MIME type, if we have a file
        let mut mime_type = String::new();
        if !is_directory {
            mime_type = mime_guess::from_path(file_path).first_or_octet_stream().to_string();
            trace!("Guessed MIME type for {}: {}", file_path, mime_type);
        }

        // Calculate ETag if enabled
        let etag_header = if self.etag_enabled && !is_directory {
            let etag_value = etag_strong_from_metadata(length, last_modified);
            HeaderValue::try_from(etag_value).ok()
        } else {
            None
        };

        // Prepare last modified header if enabled
        let last_modified_header_value = if self.last_modified_header_enabled {
            // String based on syntax from last modified: Last-Modified: <day-name>, <day> <month> <year> <hour>:<minute>:<second> GMT
            HeaderValue::try_from(httpdate::fmt_http_date(last_modified)).ok()
        } else {
            None
        };

        // Prepare expires header if enabled
        let expires_header_value = if self.expires_header_enabled {
            // Expires one year from now
            HeaderValue::try_from(httpdate::fmt_http_date(SystemTime::now() + std::time::Duration::from_secs(31557600))).ok()
        } else {
            None
        };

        // Cache control header if enabled
        let cache_control_header_value = self.get_cache_control_header(&mime_type);

        FileMeta {
            file_path: file_path.to_string(),
            is_directory,
            exists: true,
            length,
            mime_type: HeaderValue::try_from(mime_type).unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
            last_modified,
            etag_header,
            last_modified_header: last_modified_header_value,
            expires_header: expires_header_value,
            cache_control_header: cache_control_header_value,
        }
    }

    async fn read_file_content(&self, entry: &FileEntry) -> io::Result<Arc<FileEntry>> {
        let file_path = entry.meta.file_path.clone();
        let max_file_size = self.max_file_size;
        // The metadata-only lookup may have preceded the first body request by
        // several seconds. Read the metadata and bytes from the same open file.
        let result = tokio::task::spawn_blocking(move || {
            let file = File::open(file_path)?;
            let mut metadata = file.metadata()?;
            if metadata.is_dir() {
                return Err(io::Error::other("File became a directory"));
            }
            if metadata.len() > max_file_size {
                return Ok((metadata, None));
            }

            let mut reader = file.take(max_file_size.saturating_add(1));
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes)?;
            if bytes.len() as u64 != metadata.len() {
                metadata = reader.get_ref().metadata()?;
            }
            let raw = (bytes.len() as u64 <= max_file_size).then(|| Bytes::from(bytes));
            Ok((metadata, raw))
        })
        .await
        .map_err(io::Error::other)?;
        let (metadata, raw) = result.inspect_err(|error| {
            trace!("Failed to read file {}: {}", entry.meta.file_path, error);
        })?;

        let length = raw.as_ref().map_or_else(|| metadata.len(), |bytes| bytes.len() as u64);
        let meta = if length == entry.meta.length && metadata.modified().is_ok_and(|modified| modified == entry.meta.last_modified) {
            entry.meta.clone()
        } else {
            self.build_file_meta(&entry.meta.file_path, &metadata, length)
        };
        let gzip = if let Some(bytes) = &raw
            && self.should_compress(meta.mime_type.to_str().unwrap_or_default(), meta.length)
        {
            match compress_content(bytes) {
                Ok(compressed_bytes) => Some(Bytes::from(compressed_bytes)),
                Err(error) => {
                    warn!("Failed to compress file {}: {}", meta.file_path, error);
                    None
                }
            }
        } else {
            None
        };
        if raw.is_some() {
            trace!("File content cached for file: {}", meta.file_path);
        }
        Ok(Arc::new(FileEntry {
            meta,
            content: ContentCache { raw, gzip },
        }))
    }

    // Check if a MIME type should be compressed
    pub fn should_compress(&self, mime_type: &str, content_length: u64) -> bool {
        if self.gzip_enabled {
            return self.compression_policy.should_compress(mime_type, content_length);
        }
        false
    }

    fn get_cache_control_header(&self, mime_type: &str) -> Option<HeaderValue> {
        if !self.cache_control_header_enabled {
            return None;
        }
        // Check if we have a cached value for this MIME type
        if let Some(cached_value) = self.cache_control_header_cache.get(mime_type) {
            return Some(cached_value.value().clone());
        }

        let control_value = if mime_type == "text/css"
            || mime_type == "text/javascript"
            || mime_type == "application/javascript"
            || mime_type == "application/wasm"
            || mime_type.starts_with("font/")
            || mime_type.starts_with("image/")
            || mime_type.starts_with("video/")
            || mime_type.starts_with("audio/")
        {
            "public, max-age=31536000, immutable" // 1 year for static files
        } else if mime_type == "text/html" {
            "no-cache" // Always revalidate HTML files
        } else {
            "public, max-age=86400" // 1 day for other files
        };

        // Cache the computed value for future use
        let control_value = HeaderValue::from_static(control_value);
        self.cache_control_header_cache.insert(mime_type.to_string(), control_value.clone());
        Some(control_value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_file_cache_uses_default_short_lived_limits_and_independent_http_gzip() {
        let small = std::env::temp_dir().join(format!("gruxi-short-small-{}.txt", uuid::Uuid::new_v4()));
        let large = std::env::temp_dir().join(format!("gruxi-short-large-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&small, "abc").unwrap();
        std::fs::write(&large, vec![b'a'; FileCache::new().cache_max_size_per_file as usize + 1]).unwrap();
        let cache = FileReaderCache::from_settings(None, None, true, &Gzip::new());

        assert!(cache.should_compress("text/css", 2048));
        assert!(cache.get_file_metadata(small.to_str().unwrap()).await.meta.etag_header.is_none());
        for _ in 0..7 {
            cache.get_file(small.to_str().unwrap()).await;
            cache.get_file(large.to_str().unwrap()).await;
        }
        assert_eq!(cache.get_file(small.to_str().unwrap()).await.content.raw.as_deref(), Some(&b"abc"[..]));
        assert!(cache.get_file(large.to_str().unwrap()).await.content.raw.is_none());
        std::fs::remove_file(small).unwrap();
        std::fs::remove_file(large).unwrap();
    }

    #[tokio::test]
    async fn site_caches_do_not_share_metadata_or_http_header_policy() {
        let file = std::env::temp_dir().join(format!("gruxi-isolated-cache-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&file, "first").unwrap();
        let path = file.to_str().unwrap();
        let settings = FileCache::new();
        let http_caching = HttpCaching {};
        let first = FileReaderCache::from_settings(Some(&settings), Some(&http_caching), false, &Gzip::new());
        let second = FileReaderCache::from_settings(Some(&settings), None, false, &Gzip::new());
        let original = first.get_file_metadata(path).await;
        assert!(original.meta.etag_header.is_some());
        std::fs::write(&file, "second version").unwrap();
        let separate = second.get_file_metadata(path).await;
        assert!(separate.meta.etag_header.is_none());
        assert_eq!(separate.meta.length, 14);
        assert_eq!(first.get_file_metadata(path).await.meta.length, 5);
        second.clear_cache().await;
        assert_eq!(first.get_file_metadata(path).await.meta.length, 5);
        std::fs::remove_file(file).unwrap();
    }

    #[tokio::test]
    async fn directory_metadata_is_shared_until_cache_clear() {
        let directory = std::env::temp_dir().join(format!("gruxi-directory-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.to_str().unwrap();
        let cache = FileReaderCache::from_settings(Some(&FileCache::new()), Some(&HttpCaching::new()), true, &Gzip::new());

        let (first, second) = tokio::join!(cache.get_file_metadata(path), cache.get_file_metadata(path));
        assert!(first.meta.is_directory);
        assert!(Arc::ptr_eq(&first, &second));

        std::fs::remove_dir(&directory).unwrap();
        let warm = cache.get_file_metadata(path).await;
        assert!(Arc::ptr_eq(&first, &warm));

        cache.clear_cache().await;
        assert!(!cache.get_file_metadata(path).await.meta.exists);
    }

    #[tokio::test]
    async fn metadata_failures_are_never_cached_as_missing_files() {
        let cache = FileReaderCache::from_settings(Some(&FileCache::new()), None, false, &Gzip::new());
        for _ in 0..2 {
            let error = cache.try_get_file_metadata("invalid\0path").await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[tokio::test]
    async fn deferred_content_load_refreshes_metadata_and_shares_the_result() {
        let file = std::env::temp_dir().join(format!("gruxi-content-cache-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&file, "old").unwrap();
        let path = file.to_str().unwrap();
        let http_caching = HttpCaching::new();
        let cache = FileReaderCache::from_settings(Some(&FileCache::new()), Some(&http_caching), true, &Gzip::new());

        let metadata = cache.get_file_metadata(path).await;
        assert_eq!(metadata.meta.length, 3);
        assert!(metadata.content.raw.is_none());

        let contents = Bytes::from_static(b"new contents");
        std::fs::write(&file, &contents).unwrap();
        let (first, second) = tokio::join!(cache.load_file_content(metadata.clone()), cache.load_file_content(metadata.clone()));
        std::fs::remove_file(&file).unwrap();

        assert_eq!(first.meta.length, contents.len() as u64);
        assert_ne!(first.meta.etag_header, metadata.meta.etag_header);
        assert_eq!(first.content.raw.as_ref(), Some(&contents));
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &cache.get_file_metadata(path).await));
    }
}
