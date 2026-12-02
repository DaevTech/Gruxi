use crate::admin_portal::init::get_admin_portal_binding;
use crate::config::binding::Protocol;
use crate::config::core::Core;
use crate::core::database_connection::get_database_connection;
use crate::error;
use crate::error::gruxi_error_enums::{DatabaseError, GruxiErrorKind, GruxiRuntimeError};
use crate::http::tcp_listener::{create_tcp_listener_with_retry, tcp_connection_handler};
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::telemetry::init::get_telemetry_binding;
use crate::{config::binding::Binding, error::gruxi_error::GruxiError, info};
use arc_swap::ArcSwap;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{net::SocketAddr, sync::OnceLock};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub struct BindingManager {
    binding_runtimes: Vec<Arc<BindingRuntime>>,
    tcp_listeners: HashMap<String, Arc<TcpListener>>,
}

#[derive(Debug, Clone)]
pub struct BindingRuntimeConfiguration {
    pub hard_connection_timeout: Duration,
}

impl Default for BindingRuntimeConfiguration {
    fn default() -> Self {
        // Fetch our current configuration for init
        let core_config = get_configuration_manager().get_core().load();

        Self::from(core_config.as_ref())
    }
}

impl From<&Core> for BindingRuntimeConfiguration {
    fn from(core: &Core) -> Self {
        Self {
            hard_connection_timeout: Duration::from_secs(core.server_settings.max_connection_duration_seconds),
        }
    }
}

impl BindingRuntimeConfiguration {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug)]
pub struct BindingRuntime {
    pub binding: Binding,
    pub config: ArcSwap<BindingRuntimeConfiguration>,
    pub stop_binding_token: CancellationToken,
    pub http_builder: Builder<TokioExecutor>,
}

impl BindingRuntime {
    pub(crate) fn new(binding: Binding, config: BindingRuntimeConfiguration) -> Self {
        let mut http_builder = Builder::new(TokioExecutor::new());
        http_builder.http1().timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(30));
        http_builder
            .http2()
            .timer(TokioTimer::new())
            .max_concurrent_streams(100)
            .max_header_list_size(16 * 1024)
            .keep_alive_interval(Duration::from_secs(20))
            .keep_alive_timeout(Duration::from_secs(10));

        Self {
            binding,
            config: ArcSwap::from_pointee(config),
            stop_binding_token: CancellationToken::new(),
            http_builder,
        }
    }
}

impl BindingManager {
    pub fn new() -> Self {
        Self {
            binding_runtimes: Vec::new(),
            tcp_listeners: HashMap::new(),
        }
    }

    pub fn remove_binding(&mut self, binding_id: &str) {
        if let Some(b_index) = self.binding_runtimes.iter().position(|b| b.binding.id == binding_id) {
            let binding_to_be_removed = &self.binding_runtimes.remove(b_index);
            binding_to_be_removed.stop_binding_token.cancel();
            self.tcp_listeners.remove(binding_id);
        }
    }

    pub fn add_binding(&mut self, binding: Binding, config: BindingRuntimeConfiguration) -> Result<(), GruxiError> {
        let existing = self.binding_runtimes.iter().find(|runtime| runtime.binding.id == binding.id);
        let listener = if existing.is_some_and(|runtime| runtime.binding.ip == binding.ip && runtime.binding.port == binding.port && runtime.binding.protocol == binding.protocol) {
            self.tcp_listeners.get(&binding.id).cloned()
        } else {
            None
        };
        let listener = match listener {
            Some(listener) => listener,
            None => Arc::new(self.start_binding(&binding)?),
        };

        self.remove_binding(&binding.id);
        let arc_binding_runtime = Arc::new(BindingRuntime::new(binding, config));
        tokio::spawn(tcp_connection_handler(arc_binding_runtime.clone(), listener.clone()));
        self.tcp_listeners.insert(arc_binding_runtime.binding.id.clone(), listener);
        self.binding_runtimes.push(arc_binding_runtime);
        Ok(())
    }

    fn start_binding(&self, binding: &Binding) -> Result<TcpListener, GruxiError> {
        let ip_result = binding.ip.parse::<std::net::IpAddr>();
        let ip = match ip_result {
            Ok(ip_addr) => ip_addr,
            Err(e) => {
                error!("Invalid IP address for binding {}: {}. Could not start server", binding.ip, e);
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Runtime(GruxiRuntimeError::BindingError(format!(
                    "Invalid IP address for binding {}: {}",
                    binding.ip, e
                )))));
            }
        };
        let port = binding.port;
        let addr = SocketAddr::new(ip, port);

        info!("Starting server on {}", addr);

        match binding.protocol {
            Protocol::Tcp => {
                // Start TCP listener
                return create_tcp_listener_with_retry(ip, port);
            }
            Protocol::Udp => {
                // Start UDP listener (for HTTP3)
                // Not implemented yet
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Runtime(GruxiRuntimeError::BindingError(
                    "UDP protocol not implemented yet".to_string(),
                ))));
            }
        };
    }

    pub fn get_binding_runtimes(&self) -> &Vec<Arc<BindingRuntime>> {
        &self.binding_runtimes
    }

    pub fn update_config_on_bindings(&self) {
        let config = Arc::new(BindingRuntimeConfiguration::default());
        for binding_runtime in &self.binding_runtimes {
            binding_runtime.config.store(Arc::clone(&config));
        }
    }

    pub fn get_configuration_bindings(&self) -> Result<Vec<Binding>, GruxiError> {
        // Load all bindings from the db
        let connection = match get_database_connection() {
            Ok(conn) => conn,
            Err(_) => {
                return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Database(DatabaseError::ConnectionFailed)));
            }
        };

        let mut bindings = match self.load_bindings_from_db(&connection) {
            Ok(bindings) => bindings,
            Err(e) => {
                return Err(GruxiError::new(
                    GruxiErrorKind::Database(DatabaseError::QueryFailed),
                    format!("Failed to load bindings from database: {}", e),
                ));
            }
        };

        // Add the admin bindings
        let admin_binding = get_admin_portal_binding();
        bindings.push(admin_binding);

        // Get the core config to determine if we should enable the telemetry binding
        let core_config = get_configuration_manager().get_core().load();
        if core_config.telemetry.bearer_token.is_some() {
            bindings.push(get_telemetry_binding());
        }

        Ok(bindings)
    }

    fn load_bindings_from_db(&self, connection: &sqlite::Connection) -> Result<Vec<Binding>, sqlite::Error> {
        let mut statement = connection.prepare("SELECT id, ip, port, is_tls, protocol FROM bindings")?;

        let mut bindings = Vec::new();
        while let sqlite::State::Row = statement.next()? {
            let binding_id: String = statement.read(0)?;
            let ip: String = statement.read(1)?;
            let port: i64 = statement.read(2)?;
            let is_tls: i64 = statement.read(3)?;
            let protocol: String = statement.read(4)?;

            bindings.push(Binding {
                id: binding_id,
                ip,
                port: port as u16,
                is_admin: false,
                is_telemetry: false,
                is_tls: is_tls != 0,
                protocol: match protocol.as_str() {
                    "tcp" => Protocol::Tcp,
                    "udp" => Protocol::Udp,
                    _ => Protocol::Tcp,
                },
            });
        }
        Ok(bindings)
    }
}

impl Default for BindingManager {
    fn default() -> Self {
        Self::new()
    }
}

static BINDING_MANAGER_SINGLETON: OnceLock<Mutex<BindingManager>> = OnceLock::new();

pub fn get_binding_manager() -> &'static Mutex<BindingManager> {
    BINDING_MANAGER_SINGLETON.get_or_init(|| Mutex::new(BindingManager::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn binding_config_update_keeps_runtimes_and_listeners() {
        let mut manager = BindingManager::new();
        let current_timeout = get_configuration_manager().get_core().load().server_settings.max_connection_duration_seconds;
        let old_timeout = Duration::from_secs(current_timeout ^ 1);
        let binding = Binding {
            ip: "127.0.0.1".to_string(),
            port: 0,
            ..Binding::new()
        };
        manager
            .add_binding(
                binding.clone(),
                BindingRuntimeConfiguration {
                    hard_connection_timeout: old_timeout,
                },
            )
            .unwrap();
        let second_binding = Binding {
            ip: "127.0.0.1".to_string(),
            port: 0,
            ..Binding::new()
        };
        manager
            .add_binding(
                second_binding.clone(),
                BindingRuntimeConfiguration {
                    hard_connection_timeout: old_timeout,
                },
            )
            .unwrap();
        let runtime = Arc::clone(&manager.binding_runtimes[0]);
        let listener = Arc::clone(&manager.tcp_listeners[&binding.id]);
        let old_config = runtime.config.load_full();

        manager.update_config_on_bindings();

        assert!(Arc::ptr_eq(&runtime, &manager.binding_runtimes[0]));
        assert!(Arc::ptr_eq(&listener, &manager.tcp_listeners[&binding.id]));
        assert!(!runtime.stop_binding_token.is_cancelled());
        assert_eq!(old_config.hard_connection_timeout, old_timeout);
        assert_eq!(runtime.config.load().hard_connection_timeout, Duration::from_secs(current_timeout));
        assert_eq!(manager.binding_runtimes[1].config.load().hard_connection_timeout, Duration::from_secs(current_timeout));
        manager.remove_binding(&binding.id);
        manager.remove_binding(&second_binding.id);
    }
}
