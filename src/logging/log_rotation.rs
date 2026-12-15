use crate::{config::core::Core, error, file::app_paths::get_app_paths, info, runtime::configuration_manager::get_configuration_manager, trace, warn};
use arc_swap::ArcSwap;
use std::sync::Arc;
use std::{path::PathBuf, sync::OnceLock};
use tokio::select;

pub struct LogRotation {
    _log_thread: tokio::task::JoinHandle<()>,
}

impl LogRotation {
    pub fn new() -> Self {
        let config_manager = get_configuration_manager();
        let core = config_manager.get_core();

        // Create pathbuf to logs dir from environment
        let app_paths = get_app_paths();
        let log_dir = app_paths.logs_dir.clone();

        LogRotation {
            _log_thread: tokio::spawn(Self::do_rotation_wait(Arc::clone(&core), log_dir)),
        }
    }

    async fn do_rotation_wait(core_config: Arc<ArcSwap<Core>>, log_dir: PathBuf) {
        let interval_for_check = tokio::time::Duration::from_secs(60);

        trace!("Starting log rotation task, with check interval of {} seconds", interval_for_check.as_secs());

        loop {
            select! {
                _ = tokio::time::sleep(interval_for_check) => {
                    // So, for every interval, we check the files in the log rotation dir
                    trace!("Checking log files for rotation needs");
                    Self::perform_rotation_as_needed(Arc::clone(&core_config), &log_dir).await;
                },

            }
        }
    }

    async fn perform_rotation_as_needed(core_config: Arc<ArcSwap<Core>>, log_dir: &PathBuf) {
        let core_config = core_config.load();
        let logging_config = &core_config.logging;

        if !logging_config.log_rotation_enabled {
            // Log rotation is disabled; exit the task
            return;
        }

        let max_age = if logging_config.rotate_by_time {
            match logging_config.log_time_rotation_type.as_str() {
                "daily" => Some(1),
                "weekly" => Some(7),
                "monthly" => Some(30),
                _ => {
                    warn!("Invalid log time rotation type: {} - Skipping time-based rotation", logging_config.log_time_rotation_type);
                    None
                }
            }
        } else {
            None
        };

        // Read the files in the log directory
        let read_dir_result = tokio::fs::read_dir(log_dir).await;
        let mut read_dir = match read_dir_result {
            Ok(dir) => dir,
            Err(e) => {
                error!("Failed to read log directory for rotation: {}", e);
                return;
            }
        };

        while let Some(entry_result) = read_dir.next_entry().await.transpose() {
            let entry = match entry_result {
                Ok(e) => e,
                Err(e) => {
                    error!("Failed to read log directory entry for rotation: {}", e);
                    continue;
                }
            };

            // Make sure it ends with .log and not .rotated.log
            let file_path = entry.path();
            let file_path_str = match file_path.to_str() {
                Some(s) => s,
                None => {
                    error!("Failed to convert log file path to string for rotation: {:?}", file_path);
                    continue;
                }
            };
            if !file_path_str.ends_with(".log") {
                trace!("Skipping non-log file in log rotation: {:?}", file_path);
                continue;
            }
            if file_path_str.ends_with(".rotated.log") {
                trace!("Skipping already rotated log file in log rotation: {:?}", file_path);
                if logging_config.delete_old_logs {
                    Self::check_if_rotated_log_should_be_deleted(&file_path, logging_config.max_log_age_days).await;
                }
                continue;
            }

            // Get the metadata on the file
            let metadata_result = entry.metadata().await;
            let metadata = match metadata_result {
                Ok(m) => m,
                Err(e) => {
                    error!("Failed to get metadata for log file {:?}: {}", file_path, e);
                    continue;
                }
            };

            trace!("Checking log file {:?} for rotation needs", file_path);
            // Check if we need to rotate by size first
            if logging_config.rotate_by_size {
                let file_size = metadata.len();
                let max_file_size_bytes = logging_config.max_log_file_size_mb * 1024 * 1024;
                trace!("Log file {:?} considered for rotation with size: {} bytes and max: {} bytes", file_path, file_size, max_file_size_bytes);
                if file_size >= max_file_size_bytes {
                    // Perform rotation
                    let file_path = file_path.clone();
                    Self::rotate_file(&file_path).await;
                    continue;
                }
            }

            // Second up, we check if we need to rotate by age
            if let Some(max_age) = max_age {
                let created_time = match metadata.created() {
                    Ok(t) => t,
                    Err(e) => {
                        warn!("Failed to get creation time for log file {:?}; skipping time-based rotation: {}", file_path, e);
                        continue;
                    }
                };

                let age_duration = chrono::Duration::from_std(std::time::SystemTime::now().duration_since(created_time).unwrap_or_default()).unwrap_or_default();
                trace!("Log file {:?} age duration: {:?}", entry.path(), age_duration);

                let should_rotate = age_duration.num_days() >= max_age;

                if should_rotate {
                    // Perform rotation
                    let file_path = file_path.clone();
                    Self::rotate_file(&file_path).await;
                    continue;
                }
            }
        }
    }

    async fn rotate_file(file_path: &PathBuf) {
        // Perform rotation
        let rotated_file_path = file_path.with_extension(format!("{}.rotated.log", chrono::Local::now().format("%Y%m%d.%H%M%S")));
        let rename_result = tokio::fs::rename(&file_path, &rotated_file_path).await;
        match rename_result {
            Ok(_) => {
                info!("Rotated log file {:?} to {:?}", file_path, rotated_file_path);
            }
            Err(e) => {
                error!("Failed to rotate log file {:?}: {}", file_path, e);
            }
        }
    }

    async fn check_if_rotated_log_should_be_deleted(file_path: &PathBuf, max_age_days: u32) {
        let metadata_result = tokio::fs::metadata(file_path).await;
        let metadata = match metadata_result {
            Ok(m) => m,
            Err(e) => {
                error!("Failed to get metadata for rotated log file {:?}: {}", file_path, e);
                return;
            }
        };

        let modified_time = match metadata.modified() {
            Ok(t) => t,
            Err(e) => {
                error!("Failed to get modified time for rotated log file {:?}: {}", file_path, e);
                return;
            }
        };

        let age_duration = chrono::Duration::from_std(std::time::SystemTime::now().duration_since(modified_time).unwrap_or_default()).unwrap_or_default();
        if age_duration.num_days() >= max_age_days as i64 {
            let delete_result = tokio::fs::remove_file(file_path).await;
            match delete_result {
                Ok(_) => {
                    info!("Deleted old rotated log file {:?} (age: {} days)", file_path, age_duration.num_days());
                }
                Err(e) => {
                    error!("Failed to delete old rotated log file {:?}: {}", file_path, e);
                }
            }
        }
    }
}

impl Default for LogRotation {
    fn default() -> Self {
        Self::new()
    }
}

static LOG_ROTATION_SINGLETON: OnceLock<LogRotation> = OnceLock::new();

pub fn get_log_rotation() -> &'static LogRotation {
    LOG_ROTATION_SINGLETON.get_or_init(LogRotation::new)
}

#[cfg(test)]
mod tests {
    use crate::config::logging::Logging;

    use super::*;
    use std::fs;
    use std::io::Write;

    fn make_temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gruxi-log-rotation-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).expect("Failed to create temp test directory");
        dir
    }

    fn create_file_with_size(path: &PathBuf, size_bytes: usize) {
        let mut file = fs::File::create(path).expect("Failed to create test log file");
        let data = vec![0u8; size_bytes];
        file.write_all(&data).expect("Failed to write test log file");
    }

    #[tokio::test]
    async fn test_rotate_file_creates_rotated_log() {
        let temp_dir = make_temp_dir();
        let log_file = temp_dir.join("test.log");
        create_file_with_size(&log_file, 10);

        LogRotation::rotate_file(&log_file).await;

        assert!(!log_file.exists());

        let mut rotated_found = false;
        for entry in fs::read_dir(&temp_dir).expect("Failed to read temp dir") {
            let entry = entry.expect("Failed to read temp dir entry");
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            if file_name.starts_with("test.") && file_name.ends_with(".rotated.log") {
                rotated_found = true;
                break;
            }
        }

        assert!(rotated_found, "Rotated log file was not created");

        // Clean up directory
        fs::remove_dir_all(&temp_dir).expect("Failed to clean up temp test directory");
    }

    #[tokio::test]
    async fn test_perform_rotation_by_size_rotates_only_log_files() {
        let temp_dir = make_temp_dir();
        let log_file = temp_dir.join("size.log");
        let rotated_log_file = temp_dir.join("already.rotated.log");
        let non_log_file = temp_dir.join("notes.txt");

        create_file_with_size(&log_file, 2 * 1024 * 1024);
        create_file_with_size(&rotated_log_file, 10);
        create_file_with_size(&non_log_file, 10);

        let mut core = Core::new();

        let logging_config = Logging {
            log_rotation_enabled: true,
            rotate_by_size: true,
            max_log_file_size_mb: 1,
            rotate_by_time: false,
            log_time_rotation_type: "daily".to_string(),
            delete_old_logs: false,
            max_log_age_days: 0,
        };
        core.logging = logging_config;
        let core = Arc::new(ArcSwap::new(Arc::new(core)));

        LogRotation::perform_rotation_as_needed(Arc::clone(&core), &temp_dir).await;

        assert!(!log_file.exists(), "Log file was not rotated by size");
        assert!(rotated_log_file.exists(), "Already rotated log file should remain");
        assert!(non_log_file.exists(), "Non-log file should remain");

        let mut rotated_found = false;
        for entry in fs::read_dir(&temp_dir).expect("Failed to read temp dir") {
            let entry = entry.expect("Failed to read temp dir entry");
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            if file_name.starts_with("size.") && file_name.ends_with(".rotated.log") {
                rotated_found = true;
                break;
            }
        }
        assert!(rotated_found, "Rotated log file was not created for size.log");

        // Clean up directory
        fs::remove_dir_all(&temp_dir).expect("Failed to clean up temp test directory");
    }

    #[tokio::test]
    async fn test_invalid_time_type_skips_time_rotation_but_processes_other_files() {
        let temp_dir = make_temp_dir();
        let log_file = temp_dir.join("time.log");
        let large_log_file = temp_dir.join("large.log");
        let old_log_file = temp_dir.join("old.rotated.log");
        create_file_with_size(&log_file, 10);
        create_file_with_size(&large_log_file, 2 * 1024 * 1024);
        create_file_with_size(&old_log_file, 10);

        let mut core = Core::new();

        let logging_config = Logging {
            log_rotation_enabled: true,
            rotate_by_size: true,
            max_log_file_size_mb: 1,
            rotate_by_time: true,
            log_time_rotation_type: "invalid".to_string(),
            delete_old_logs: true,
            max_log_age_days: 0,
        };
        core.logging = logging_config;
        let core = Arc::new(ArcSwap::new(Arc::new(core)));

        LogRotation::perform_rotation_as_needed(Arc::clone(&core), &temp_dir).await;

        assert!(core.load().logging.rotate_by_time, "Rotation must not mutate the configuration");
        assert!(log_file.exists(), "Log file should remain when time rotation is invalid");
        assert!(!large_log_file.exists(), "Size-based rotation should still run");
        assert!(!old_log_file.exists(), "Old rotated logs should still be deleted");

        // Clean up directory
        fs::remove_dir_all(&temp_dir).expect("Failed to clean up temp test directory");
    }
}
