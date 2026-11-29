use std::path::PathBuf;

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use tokio::io::AsyncWriteExt;

use crate::logging::logging_util::sanitize_log_entry;

pub struct BufferedLog {
    log_file_path: PathBuf,
    sender: Sender<String>,
    receiver: Receiver<String>,
}

impl BufferedLog {
    /// Use a file path; the file is opened or created when buffered entries are flushed.
    pub fn new(full_file_path: String, capacity: u64) -> Self {
        let (sender, receiver) = bounded(capacity as usize);
        let buffered_log = BufferedLog {
            log_file_path: PathBuf::from(&full_file_path),
            sender,
            receiver,
        };

        buffered_log
    }

    /// Update the log file path for this buffered log
    pub fn update_log_path(&mut self, full_file_path: String) {
        self.log_file_path = PathBuf::from(full_file_path);
    }

    /// Add a log entry to the buffer (lock-free)
    pub fn add_log(&self, log: String) {
        // try_send is non-blocking; if channel is full, we drop the log
        // This prevents backpressure from slowing down request handling
        if let Err(TrySendError::Disconnected(_)) = self.sender.try_send(log) {
            // Channel disconnected - this shouldn't happen in normal operation
            eprintln!("Log channel disconnected");
        }
        // If Full, we silently drop - acceptable for logging under extreme load
    }

    /// Flush all pending log entries to disk
    /// If `force_flush` is true, also sync data to disk (for shutdown)
    pub async fn flush(&self, force_flush: bool) {
        // Drain all available logs from the channel (non-blocking)
        let mut logs_to_write = Vec::with_capacity(self.receiver.len().min(10));
        while let Ok(log) = self.receiver.try_recv() {
            logs_to_write.push(log);
        }

        // If nothing to write, we're done
        if logs_to_write.is_empty() {
            return;
        }

        // Build log data efficiently with pre-calculated capacity
        let total_len: usize = logs_to_write.iter().map(|s| s.len() + 1).sum();
        let mut log_data = String::with_capacity(total_len);
        for entry in &logs_to_write {
            // Sanitize log entry before writing to disk to prevent log injection attacks
            log_data.push_str(&sanitize_log_entry(entry));
            log_data.push('\n');
        }

        // Append the log to the file path using async I/O
        let write_result = async {
            let mut file = tokio::fs::OpenOptions::new().create(true).append(true).open(&self.log_file_path).await?;
            file.write_all(log_data.as_bytes()).await?;
            // Only sync to disk on force flush (shutdown), otherwise let OS buffer
            if force_flush {
                file.sync_data().await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await;

        if let Err(e) = write_result {
            eprintln!("Failed to write buffered log to file {}: {}", self.log_file_path.display(), e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_buffered_log_creates_file_on_flush() {
        let dir = std::env::temp_dir().join(format!("gruxi-buffered-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("access.log");
        let log = BufferedLog::new(path.to_string_lossy().into_owned(), 100);
        assert_eq!(log.log_file_path, path);
        assert!(!path.exists());
        log.add_log("entry".to_string());
        log.flush(true).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "entry\n");
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }
}
