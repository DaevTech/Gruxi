use http::Uri;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{RwLock, mpsc, oneshot};
use tokio::time::{self, Duration};

use crate::core::running_state_manager;
use crate::core::triggers::get_trigger_handler;
use crate::{debug, error, trace};

// Commands sent to a load balancer task
pub enum LoadBalancerCommand {
    GetNextServer { respond_to: oneshot::Sender<Option<String>> },
    Shutdown,
}

// Trait implemented by concrete load balancer algorithms
pub trait LoadBalancerImpl: Send + 'static {
    fn get_next_server(&mut self) -> Option<String>;
    fn check_health(&mut self);
    fn check_uri_health(&self, uri: &str, health_register: Arc<AtomicBool>, request_timeout_secs: u64) {
        let uri_parsed_result: Result<Uri, _> = uri.parse();
        let server_uri = match uri_parsed_result {
            Ok(u) => u,
            Err(e) => {
                health_register.store(false, Ordering::SeqCst);
                error!("Health check failed: Invalid URI for server '{}': {}", uri, e);
                return;
            }
        };

        tokio::spawn(async move {
            // Get a client from the running state
            let running_state_manager = running_state_manager::get_running_state_manager().await;
            let running_state = running_state_manager.get_running_state();
            let client = running_state.get_http_client().get_client(false);

            // Make the request and make sure it times out after X seconds
            let start_time = tokio::time::Instant::now();
            let resp = tokio::time::timeout(Duration::from_secs(request_timeout_secs), client.get(server_uri.clone())).await;
            let elapsed = start_time.elapsed().as_secs_f32();
            let is_healthy = resp.ok().and_then(|r| r.ok()).map(|r| r.status().is_success()).unwrap_or(false);
            debug!(
                "Health check for server '{}': {} - Request was done in {:.3} seconds",
                server_uri,
                if is_healthy { "Healthy" } else { "Unhealthy" },
                elapsed
            );
            health_register.store(is_healthy, Ordering::SeqCst);
        });
    }
    fn get_health_check_interval_secs(&self) -> u64;
}

// Actor task that owns a single load balancer instance
async fn load_balancer_task<T: LoadBalancerImpl>(mut lb: T, mut rx: mpsc::Receiver<LoadBalancerCommand>) {
    let mut interval = time::interval(Duration::from_secs(lb.get_health_check_interval_secs().max(1)));

    // Get a token for shutdown
    let triggers = get_trigger_handler();

    let shutdown_token_option = triggers.get_token("shutdown").await;
    let shutdown_token = match shutdown_token_option {
        Some(token) => token,
        None => {
            error!("Failed to get shutdown token - Could not start load balancer task. Please report a bug");
            return;
        }
    };

    let stop_services_token_option = triggers.get_token("stop_services").await;
    let stop_services_token = match stop_services_token_option {
        Some(token) => token,
        None => {
            error!("Failed to get stop_services token - Could not start load balancer task. Please report a bug");
            return;
        }
    };

    loop {
        tokio::select! {
            _ = interval.tick() => {
                lb.check_health();
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(LoadBalancerCommand::GetNextServer { respond_to }) => {
                        let _ = respond_to.send(lb.get_next_server());
                    }
                    Some(LoadBalancerCommand::Shutdown) | None => {
                        break;
                    }
                }
            }
            _ = shutdown_token.cancelled() => {
                trace!("Shutting down load balancer task because of shutdown trigger");
                return;
            },
            _ = stop_services_token.cancelled() => {
                trace!("Shutting down load balancer task because of stop_services trigger");
                return;

            }
        }
    }
}

// Registry that manages load balancer instances
pub struct LoadBalancerRegistry {
    inner: RwLock<HashMap<String, mpsc::Sender<LoadBalancerCommand>>>,
}

impl Default for LoadBalancerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadBalancerRegistry {
    pub fn new() -> Self {
        Self { inner: RwLock::new(HashMap::new()) }
    }

    pub fn create_initial<T: LoadBalancerImpl>(&mut self, id: String, lb: T) {
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(load_balancer_task(lb, rx));
        self.inner.get_mut().insert(id, tx);
    }

    pub async fn create<T: LoadBalancerImpl>(&self, id: String, lb: T) {
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(load_balancer_task(lb, rx));
        self.inner.write().await.insert(id, tx);
    }

    pub async fn get_next_server(&self, id: &str) -> Option<String> {
        let tx = self.inner.read().await.get(id)?.clone();
        let (resp_tx, resp_rx) = oneshot::channel();
        let _ = tx.send(LoadBalancerCommand::GetNextServer { respond_to: resp_tx }).await;
        resp_rx.await.ok().flatten()
    }

    pub async fn remove(&self, id: &str) {
        if let Some(tx) = self.inner.write().await.remove(id) {
            let _ = tx.send(LoadBalancerCommand::Shutdown).await;
        }
    }
}

static LOAD_BALANCER_REGISTRY_MANAGER: OnceLock<LoadBalancerRegistry> = OnceLock::new();

pub fn get_load_balancer_registry_manager() -> &'static LoadBalancerRegistry {
    LOAD_BALANCER_REGISTRY_MANAGER.get_or_init(|| LoadBalancerRegistry::new())
}
