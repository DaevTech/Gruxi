use crate::http::request_response::body_error::BodyError;
use http_body_util::{BodyExt, combinators::BoxBody};
use hyper::body::{Body, Bytes, Frame, SizeHint};
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::{AccessLoggingError, GruxiErrorKind};
use crate::file::app_paths::get_app_paths;
use crate::file::normalized_path::NormalizedPath;
use crate::{error, trace};
use dashmap::DashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Instant;
use tokio::select;

use crate::logging::access_log_entry::AccessLogEntry;
use crate::logging::buffered_log::BufferedLog;

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};

// AccessLogBuffer manages buffered access logs for multiple sites, ensuring that log writing does not block request handling.
pub struct AccessLogBuffer {
    buffered_logs: DashMap<String, BufferedLog>,
    // We store the raw log entries in the channel, as we want to keep the formatting and file writing separate
    // so that the formatting does not block the request handling, and the file writing does not block the formatting
    sender: Sender<AccessLogEntry>,
    receiver: Receiver<AccessLogEntry>,
    default_log_path: Option<String>,
    site_log_full_paths: DashMap<String, String>,
}

const LOG_BATCH_SIZE: usize = 1024;

impl AccessLogBuffer {
    pub fn new() -> Self {
        let (sender, receiver) = bounded(100000);
        let mut access_log_buffer = AccessLogBuffer {
            buffered_logs: DashMap::new(),
            sender,
            receiver,
            default_log_path: None,
            site_log_full_paths: DashMap::new(),
        };

        // Have a fallback log path in case it could not be resolved
        let app_paths = get_app_paths();
        let default_log_path_result = NormalizedPath::new(&app_paths.logs_dir.display().to_string(), "", true);

        let default_log_path = match default_log_path_result {
            Ok(norm) => norm.get_full_path().to_string(),
            Err(_) => {
                error!("Failed to resolve default log path, using trying to use site-specific log paths.");
                return access_log_buffer;
            }
        };
        access_log_buffer.default_log_path = Some(default_log_path);

        access_log_buffer
    }

    pub fn update_site_log_path(&self, site_id: &str, log_path: &str) -> Result<(), GruxiError> {
        // We try to figure out if the access file from configuration is relative or absolute path
        let test_path = Path::new(log_path);
        let log_file_path_result = if test_path.is_absolute() {
            // Absolute path
            NormalizedPath::new(log_path, "", true)
        } else if self.default_log_path.is_some() {
            // Relative path, so we add the logs directory in front of it
            NormalizedPath::new(self.default_log_path.as_ref().unwrap(), log_path, true)
        } else {
            // Could not determine a valid log path
            Err(GruxiError::new(
                GruxiErrorKind::AccessLogging(AccessLoggingError::InitializationFailed),
                format!("Failed to resolve log path: {}", log_path),
            ))
        };

        let log_file_path = match log_file_path_result {
            Ok(path) => path.get_full_path().to_string(),
            Err(_) => {
                error!("Invalid access log path for site '{}': {}. Using default '{:?}'.", site_id, log_path, self.default_log_path);
                // We check if the default log path is available
                if self.default_log_path.is_none() {
                    return Err(GruxiError::new(
                        GruxiErrorKind::AccessLogging(AccessLoggingError::InitializationFailed),
                        format!(
                            "Default log path '{:?}' and the specified access log path '{}' are both not available.",
                            self.default_log_path, log_path
                        ),
                    ));
                }

                format!("{}/{}.log", self.default_log_path.as_ref().unwrap(), site_id)
            }
        };

        let mut log_path_buf = PathBuf::from(&log_file_path);

        // Create the log file and path if it does not exist
        if let Some(parent) = log_path_buf.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return Err(GruxiError::new(
                GruxiErrorKind::AccessLogging(AccessLoggingError::InitializationFailed),
                format!("Failed to create log directory {}: {}", parent.display(), e),
            ));
        }

        // Check if log file is indeed a file or a directory, if directory, add a default filename
        if log_path_buf.exists() && log_path_buf.is_dir() {
            // If it's a directory, append a default log filename
            log_path_buf.push(site_id.to_string() + ".log");
        }

        // Create the log file if it does not exist
        if !log_path_buf.exists()
            && let Err(e) = std::fs::File::create(&log_path_buf)
        {
            return Err(GruxiError::new(
                GruxiErrorKind::AccessLogging(AccessLoggingError::InitializationFailed),
                format!("Failed to create log file {}: {}", log_path_buf.display(), e),
            ));
        }

        let log_file_path = log_path_buf.to_string_lossy().into_owned();
        self.site_log_full_paths.insert(site_id.to_string(), log_file_path.clone());

        // Update the buffered log for this site ID if it exists otherwise create it
        if self.buffered_logs.contains_key(site_id) {
            if let Some(mut buffered_log) = self.buffered_logs.get_mut(site_id) {
                buffered_log.update_log_path(log_file_path);
            }
        } else {
            self.buffered_logs.insert(site_id.to_string(), BufferedLog::new(log_file_path.to_string(), 20000));
        }

        Ok(())
    }

    pub fn add_log(&self, access_log_entry: AccessLogEntry) {
        if let Err(TrySendError::Disconnected(_)) = self.sender.try_send(access_log_entry) {
            // Channel disconnected - this shouldn't happen in normal operation
            error!("Access log channel disconnected - This shouldn't happen under normal operation - Report a bug if you see this");
        }
    }

    pub fn track_body(self: &Arc<Self>, body: BoxBody<Bytes, BodyError>, entry: AccessLogEntry) -> BoxBody<Bytes, BodyError> {
        AccessLogBody { body, entry: Some(entry), logging: Arc::clone(self) }.boxed()
    }

    fn add_logs_to_buffer(&self, limit: usize) {
        for log_entry in self.receiver.try_iter().take(limit) {
            if let Some(buffered_log) = self.buffered_logs.get(&log_entry.site_id) {
                buffered_log.add_log(log_entry.format_for_log());
            } else {
                error!("Received log entry for unknown site ID '{}'", log_entry.site_id);
            }
        }
    }

    async fn flush_batch(&self, limit: usize, force_flush: bool) {
        self.add_logs_to_buffer(limit);
        for log in self.buffered_logs.iter() {
            log.value().flush(force_flush).await;
        }
    }

    pub async fn start_flushing_thread(access_log_buffer: Arc<AccessLogBuffer>) {
        trace!("Starting access log write thread");

        let triggers = crate::core::triggers::get_trigger_handler();

        let shutdown_token_option = triggers.get_token("shutdown").await;
        let shutdown_token = match shutdown_token_option {
            Some(token) => token,
            None => {
                error!("Failed to get shutdown token - Could not start flushing thread for access logging. Please report a bug");
                return;
            }
        };

        loop {
            let next_flush = async {
                if access_log_buffer.receiver.len() >= LOG_BATCH_SIZE {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            };
            select! {
                _ = next_flush => {
                    let start_time = Instant::now();
                    access_log_buffer.flush_batch(LOG_BATCH_SIZE, false).await;
                    let elapsed = start_time.elapsed().as_millis();
                    if elapsed > 0 {
                        trace!("Access log flush cycle completed in {} ms", elapsed);
                    }
                },
                _ = shutdown_token.cancelled() => break,
            }
        }

        trace!("Access log write thread received shutdown signal, so flushing remaining logs and exiting");
        let mut remaining = access_log_buffer.receiver.len();
        while remaining > LOG_BATCH_SIZE {
            access_log_buffer.flush_batch(LOG_BATCH_SIZE, true).await;
            remaining -= LOG_BATCH_SIZE;
            tokio::task::yield_now().await;
        }
        access_log_buffer.flush_batch(remaining, true).await;
    }
}

impl Default for AccessLogBuffer {
    fn default() -> Self {
        Self::new()
    }
}

struct AccessLogBody {
    body: BoxBody<Bytes, BodyError>,
    entry: Option<AccessLogEntry>,
    logging: Arc<AccessLogBuffer>,
}

impl AccessLogBody {
    fn finish(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.logging.add_log(entry);
        }
    }
}

impl Body for AccessLogBody {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(frame) = &result {
            if let Some(Ok(frame)) = frame
                && let Some(data) = frame.data_ref()
                && let Some(entry) = &mut self.entry
            {
                entry.response_size += data.len() as u64;
            }
            if !matches!(frame, Some(Ok(_))) || self.body.is_end_stream() {
                self.finish();
            }
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for AccessLogBody {
    fn drop(&mut self) {
        self.finish();
    }
}

static ACCESS_LOGGING_SINGLETON: OnceLock<Arc<AccessLogBuffer>> = OnceLock::new();

pub fn get_access_logging() -> &'static Arc<AccessLogBuffer> {
    ACCESS_LOGGING_SINGLETON.get_or_init(|| {
        let access_log_buffer = AccessLogBuffer::new();
        let access_log_buffer_arc = Arc::new(access_log_buffer);
        tokio::spawn(AccessLogBuffer::start_flushing_thread(access_log_buffer_arc.clone()));
        access_log_buffer_arc
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn logs_count_data_frames_for_streams_without_a_length() {
        use futures::stream;
        use http_body_util::StreamBody;

        for drop_early in [false, true] {
            let buffer = Arc::new(AccessLogBuffer::new());
            let frames = [
                Ok::<_, BodyError>(Frame::data(Bytes::from_static(b"first"))),
                Ok(Frame::data(Bytes::from_static(b"second"))),
                Ok(Frame::trailers(http::HeaderMap::new())),
            ];
            let mut body = buffer.track_body(StreamBody::new(stream::iter(frames)).boxed(), AccessLogEntry {
                site_id: "site".into(),
                log_time: "2026-01-02T03:04:05.123456Z".parse().unwrap(),
                status_code: 200,
                response_size: 0,
                remote_ip: None,
                http_method: "GET".into(),
                path_and_query: "/".into(),
                http_version: "HTTP/1.1",
            });

            assert!(body.size_hint().exact().is_none());
            assert_eq!(body.frame().await.unwrap().unwrap().into_data().unwrap(), "first");
            assert!(buffer.receiver.try_recv().is_err());
            if !drop_early {
                while body.frame().await.is_some() {}
            }
            drop(body);
            let entry = buffer.receiver.try_recv().unwrap();
            assert_eq!(entry.response_size, if drop_early { 5 } else { 11 });
            assert!(entry.format_for_log().contains("[2026-01-02T03:04:05+0000]"));
            assert!(buffer.receiver.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn directory_log_path_writes_to_site_file_on_create_and_update() {
        let dir = std::env::temp_dir().join(format!("gruxi-access-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let buffer = AccessLogBuffer::new();
        let directory = dir.to_string_lossy();
        for entry in ["first", "second"] {
            buffer.update_site_log_path("site", &directory).unwrap();
            let log = buffer.buffered_logs.get("site").unwrap();
            log.add_log(entry.to_string());
            log.flush(true).await;
        }
        let path = dir.join("site.log");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        assert_eq!(PathBuf::from(buffer.site_log_full_paths.get("site").unwrap().as_str()), path);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }
}
