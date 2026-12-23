use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;
use tokio::{
    process::{Child, Command},
    select,
};
use tokio_util::sync::CancellationToken;

use crate::file::normalized_path::NormalizedPath;
use crate::{
    core::triggers::get_trigger_handler,
    error,
    network::port_manager::{PortManager, get_port_manager},
    trace, warn,
};

#[derive(Debug, Serialize, Deserialize)]
pub struct PhpCgi {
    // Unique identifier for the external system
    pub id: String,
    // Inputs from configuration
    pub name: String,
    pub concurrent_threads: u32,
    pub executable: String,

    // Internal state
    #[serde(skip)]
    process: Option<Child>,
    #[serde(skip)]
    restart_count: u32,
    #[serde(skip)]
    shared_port: Arc<AtomicU16>,
    #[serde(skip)]
    port_manager: PortManager,
}

impl PhpCgi {
    pub fn new(id: String, name: String, concurrent_threads: u32, executable: String) -> Self {
        // Get the singleton port manager instance
        let port_manager = get_port_manager().clone();

        Self {
            id,
            name,
            concurrent_threads,
            executable,
            process: None,
            restart_count: 0,
            shared_port: Arc::new(AtomicU16::new(0)),
            port_manager,
        }
    }

    pub fn sanitize(&mut self) {
        // Clean up executable path
        let normalized_executable = NormalizedPath::new(&self.executable, "", true);
        self.executable = match normalized_executable {
            Ok(ne) => {
                if ne.is_empty() {
                    "".to_string()
                } else {
                    ne.get_full_path().to_string()
                }
            }
            Err(_) => self.executable.trim().to_string(), // if normalization fails, we pick it up in validation
        };

        // Clean up name
        self.name = self.name.trim().to_string();
    }

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();

        // Validate that ID is not empty
        if self.id.is_empty() {
            errors.push("PHP-CGI ID cannot be empty.".to_string());
        }

        // Should have non-empty name
        if self.name.is_empty() {
            errors.push("PHP-CGI name cannot be empty.".to_string());
        }

        // Verify that it can be normalized
        let normalized_executable_result = NormalizedPath::new(&self.executable, "", true);
        let normalized_executable = match normalized_executable_result {
            Ok(exec) => exec,
            Err(e) => {
                errors.push(format!("PHP-CGI executable path is invalid. Cause: {:?}", e));
                return Err(errors);
            }
        };

        // Validate executable path
        if normalized_executable.is_empty() {
            errors.push("PHP-CGI executable path cannot be empty.".to_string());
            return Err(errors);
        }

        let normalized_full_path = normalized_executable.get_full_path();

        // Check that path ends with "php-cgi.exe" (case-insensitive)
        if !normalized_full_path.to_lowercase().ends_with("php-cgi.exe") {
            errors.push(format!("PHP-CGI executable path must end with 'php-cgi.exe'. Current path: {}", normalized_full_path));
            return Err(errors);
        }

        // Validate that executable exists
        if !normalized_full_path.is_empty() && !std::path::Path::new(&normalized_full_path).exists() {
            errors.push(format!("PHP-CGI executable not found at path: {}", normalized_full_path));
            return Err(errors);
        }

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }

    pub fn get_max_children_processes(&self) -> u32 {
        // Determine the concurrent threads. Can be set in config or we determine it based on CPU cores
        // 0 = automatically based on CPU cores
        if self.concurrent_threads == 0 {
            let cpus = num_cpus::get_physical();
            cpus as u32
        } else {
            self.concurrent_threads
        }
    }

    /// Returns a shared reference to the port atomic. The handler can hold this
    /// Arc and always read the current port even after process restarts.
    pub fn get_shared_port(&self) -> Arc<AtomicU16> {
        self.shared_port.clone()
    }

    // Start the PHP-CGI process and returns the assigned port
    pub async fn start(&mut self) -> Result<u16, String> {
        if cfg!(target_os = "linux") {
            return Err("PHP-CGI external system should only be used on Windows - On Linux, use PHP-FPM or similar.".to_string());
        }

        // Allocate a port if we don't have one
        if self.shared_port.load(Ordering::SeqCst) == 0 {
            match self.port_manager.allocate_port("php-main-process".to_string()).await {
                Some(p) => self.shared_port.store(p, Ordering::SeqCst),
                None => return Err("Failed to allocate port for PHP-CGI process".to_string()),
            }
        }
        let port = self.shared_port.load(Ordering::SeqCst);

        let mut cmd = Command::new(&self.executable);
        cmd.kill_on_drop(true);

        // Setup command line arguments for PHP-CGI
        cmd.arg("-b").arg(format!("127.0.0.1:{}", port));

        // Set environment variable for FastCGI children
        cmd.env("PHP_FCGI_CHILDREN", self.get_max_children_processes().to_string());
        cmd.env("PHP_FCGI_MAX_REQUESTS", "10000"); // Request limit before restart the child process

        match cmd.spawn() {
            Ok(child) => {
                self.process = Some(child);
                self.restart_count += 1;
                trace!("PHP-CGI process started successfully on port {} (restart count: {})", port, self.restart_count);
            }
            Err(e) => {
                error!("Failed to start PHP-CGI process: {}", e);
                // Release the port if process failed to start
                let port = self.shared_port.load(Ordering::SeqCst);
                if port != 0 {
                    self.port_manager.release_port(port).await;
                    self.shared_port.store(0, Ordering::SeqCst);
                }
                return Err(format!("Failed to start PHP-CGI: {}", e));
            }
        }

        Ok(port)
    }

    pub async fn start_monitoring_thread(mut instance: PhpCgi, stop_token: CancellationToken) {
        let triggers = get_trigger_handler();

        let shutdown_token_option = triggers.get_token("shutdown").await;
        let shutdown_token = match shutdown_token_option {
            Some(token) => token,
            None => {
                error!("Failed to get shutdown token - PHP-CGI monitoring thread exiting - Please report a bug");
                instance.stop().await;
                return;
            }
        };

        select! {
            biased;
            _ = shutdown_token.cancelled() => trace!("Shutdown signal received, stopping PHP processes if running"),
            _ = stop_token.cancelled() => trace!("Managed system stop requested, stopping PHP process if running"),
            _ = instance.monitor_process() => {},
        }
        instance.stop().await;
    }

    async fn monitor_process(&mut self) {
        // A FastCGI probe can fail when workers or local sockets are saturated.
        // Wait for the child process to exit before restarting it.
        loop {
            if let Some(process) = self.process.as_mut() {
                match process.wait().await {
                    Ok(status) => {
                        warn!("PHP-CGI process {} exited with {}; restarting", self.id, status);
                        self.process = None;
                        let port = self.shared_port.swap(0, Ordering::SeqCst);
                        if port != 0 {
                            self.port_manager.release_port(port).await;
                        }
                    }
                    Err(e) => error!("Failed to wait for PHP-CGI process {}: {}", self.id, e),
                }
            }

            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.process.is_none()
                && let Err(e) = self.start().await
            {
                error!("Failed to restart PHP-CGI process {}: {}", self.id, e);
            }
        }
    }

    pub async fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            trace!("Stopping PHP-CGI process");
            if let Err(e) = process.kill().await {
                error!("Failed to kill PHP-CGI process: {}", e);
            }
        }

        // Release the assigned port
        let port = self.shared_port.swap(0, Ordering::SeqCst);
        if port != 0 {
            self.port_manager.release_port(port).await;
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[tokio::test(start_paused = true)]
    async fn monitor_keeps_port_while_child_is_alive_without_a_fastcgi_response() {
        // Keep the child alive on stdin without answering any FastCGI probes.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut instance = PhpCgi::new("test".into(), "PHP".into(), 1, String::new());
        instance.port_manager = PortManager::new(port, port);
        assert_eq!(instance.port_manager.allocate_port(instance.id.clone()).await, Some(port));
        let port_manager = instance.port_manager.clone();
        instance.shared_port.store(port, Ordering::SeqCst);
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", "pause"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let _stdin = child.stdin.take().unwrap();
        instance.process = Some(child);

        let shared_port = instance.get_shared_port();
        let stop = CancellationToken::new();
        let monitor = tokio::spawn(PhpCgi::start_monitoring_thread(instance, stop.clone()));
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(shared_port.load(Ordering::SeqCst), port);
        stop.cancel();
        monitor.await.unwrap();
        assert_eq!(shared_port.load(Ordering::SeqCst), 0);
        assert_eq!(port_manager.available_port_count().await, 1);
    }

    #[tokio::test]
    async fn monitor_releases_port_when_child_exits() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let mut instance = PhpCgi::new("test".into(), "PHP".into(), 1, String::new());
        instance.port_manager = PortManager::new(port, port);
        assert_eq!(instance.port_manager.allocate_port(instance.id.clone()).await, Some(port));
        instance.shared_port.store(port, Ordering::SeqCst);
        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        instance.process = Some(Command::new("cmd.exe").args(["/d", "/c", "exit", "0"]).kill_on_drop(true).spawn().unwrap());

        let shared_port = instance.get_shared_port();
        let port_manager = instance.port_manager.clone();
        let monitor = tokio::spawn(async move { instance.monitor_process().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while shared_port.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(port_manager.get_allocation_info().await.is_empty());
        assert_eq!(port_manager.allocate_port("other".into()).await, None);
        monitor.abort();
        drop(listener);
    }
}
