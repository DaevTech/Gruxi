use crate::admin_portal::init::ADMIN_PORTAL_SITE_ID;
use crate::config::binding::{DEFAULT_BINDING_MAX_CONNECTIONS, Protocol};
use crate::config::site::Site;
use crate::network::connection_limit::ConnectionUsage;
use crate::runtime::binding_manager::{BindingManager, BindingRuntime, get_binding_manager};
use crate::runtime::site_manager::get_site_manager;
use crate::telemetry::init::TELEMETRY_SITE_ID;
use crate::tls::shared_acme_manager::{MISSING_VALIDATION_BINDING, acme_error, is_validation_binding};
use crate::{debug, error};
use dashmap::DashMap;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime};
use sysinfo::{MemoryRefreshKind, Pid, ProcessesToUpdate, System, get_current_pid};

#[derive(Debug)]
pub struct MonitoringState {
    monitor_tick: AtomicUsize,
    // Global state
    requests_served: AtomicUsize,
    requests_served_last: AtomicUsize,
    requests_served_per_sec: AtomicUsize,
    server_start_time: SystemTime,
    // Binding and sites states
    binding_states: DashMap<String, BindingState>,
    site_states: DashMap<String, SiteState>,
    // System info
    pid: Option<Pid>,
    system_data: Option<Mutex<System>>,
    cpu_usage: AtomicUsize,
    memory_usage: AtomicUsize,
    total_memory: AtomicUsize,
    self_used_memory: AtomicUsize,
}

#[derive(Debug)]
pub struct BindingState {
    ip: String,
    port: u16,
    protocol: &'static str,
    max_connections: u32,
    requests_served: AtomicUsize,
    requests_served_last: AtomicUsize,
    requests_served_per_sec: AtomicUsize,
    start_time: SystemTime,
}

impl Default for BindingState {
    fn default() -> Self {
        BindingState {
            ip: String::new(),
            port: 0,
            protocol: "tcp",
            max_connections: DEFAULT_BINDING_MAX_CONNECTIONS,
            requests_served: AtomicUsize::new(0),
            requests_served_last: AtomicUsize::new(0),
            requests_served_per_sec: AtomicUsize::new(0),
            start_time: SystemTime::now(),
        }
    }
}

#[derive(Debug)]
pub struct SiteState {
    site_id: String,
    site_hostnames: Vec<String>,
    requests_served: AtomicUsize,
    requests_served_last: AtomicUsize,
    requests_served_per_sec: AtomicUsize,
    start_time: SystemTime,
    file_cache_stats: FileCacheStats,
    tls: Option<SiteTlsHealth>,
}

#[derive(Debug, Default, serde::Serialize)]
struct SiteTlsHealth {
    error: Option<String>,
    expires_at: Option<i64>,
}

impl Default for SiteState {
    fn default() -> Self {
        SiteState {
            site_id: String::new(),
            site_hostnames: Vec::new(),
            requests_served: AtomicUsize::new(0),
            requests_served_last: AtomicUsize::new(0),
            requests_served_per_sec: AtomicUsize::new(0),
            start_time: SystemTime::now(),
            tls: None,
            file_cache_stats: FileCacheStats {
                enabled: AtomicBool::new(false),
                current_items: AtomicUsize::new(0),
                max_items: AtomicUsize::new(0),
                not_found_cache_items: AtomicUsize::new(0),
                not_found_cache_max_items: AtomicUsize::new(0),
            },
        }
    }
}

#[derive(Debug)]
pub struct FileCacheStats {
    enabled: AtomicBool,
    current_items: AtomicUsize,
    max_items: AtomicUsize,
    not_found_cache_items: AtomicUsize,
    not_found_cache_max_items: AtomicUsize,
}

impl MonitoringState {
    pub fn new() -> Self {
        let system_result = System::new_all();
        let mut system_option = None;
        let mut total_memory = 0;

        match system_result {
            Ok(system) => {
                total_memory = system.total_memory() as usize;
                system_option = Some(Mutex::new(system));
            }
            Err(e) => {
                error!("Failed to initialize system data: {:?}", e);
            }
        }

        let pid_option = get_current_pid().ok();

        MonitoringState {
            monitor_tick: AtomicUsize::new(0),
            requests_served: AtomicUsize::new(0),         // Updated from http server
            requests_served_last: AtomicUsize::new(0),    // Updated from monitoring thread
            requests_served_per_sec: AtomicUsize::new(0), // Calculated in monitoring thread
            server_start_time: SystemTime::now(),         // Server start time is set when the monitoring state is initialized
            binding_states: DashMap::new(),
            site_states: DashMap::new(),
            system_data: system_option,
            cpu_usage: AtomicUsize::new(0),
            memory_usage: AtomicUsize::new(0),
            total_memory: AtomicUsize::new(total_memory),
            self_used_memory: AtomicUsize::new(0),
            pid: pid_option,
        }
    }

    // Background monitoring task.
    pub fn initialize_monitoring(&self) {
        debug!("Monitoring initialized");
        tokio::spawn(Self::monitoring_task());
    }

    fn sync_bindings(&self) {
        let binding_manager = match get_binding_manager().lock() {
            Ok(bm) => bm,
            Err(e) => {
                error!("Failed to lock binding manager in monitoring task: {:?}", e);
                return;
            }
        };
        let bindings_result = binding_manager.get_configuration_bindings();
        let mut bindings = match bindings_result {
            Ok(b) => b,
            Err(e) => {
                error!("Failed to get configuration bindings in monitoring task: {:?}", e);
                return;
            }
        };
        // Sync the bindings, adding each one in clean state and remove if they no longer exist in the configuration, sorted by port
        bindings.sort_by_key(|b| b.port);
        for binding in &bindings {
            if binding.is_admin || binding.is_telemetry {
                continue;
            }

            // Add it in clean state, only if it doesn't already exist
            self.binding_states.entry(binding.id.clone()).or_default();

            if let Some(mut binding_state) = self.binding_states.get_mut(&binding.id) {
                binding_state.ip = binding.ip.clone();
                binding_state.port = binding.port;
                binding_state.max_connections = binding.max_connections;
                binding_state.protocol = if binding.protocol == Protocol::Tcp { "tcp" } else { "udp" };
            }
        }
        // Remove bindings that no longer exist in the configuration
        self.binding_states.retain(|id, _| bindings.iter().any(|b| &b.id == id));
    }

    fn sync_sites(&self) {
        let site_manager = get_site_manager();
        let Ok(binding_manager) = get_binding_manager().lock() else {
            error!("Failed to lock the binding manager to check site TLS health");
            return;
        };
        let active = binding_manager.get_binding_runtimes().clone();
        let configured = binding_manager.get_configuration_bindings().unwrap_or_else(|error| {
            error!("Failed to load configured bindings to check site TLS health: {:?}", error);
            active.iter().map(|runtime| runtime.binding.clone()).collect()
        });
        drop(binding_manager);
        let has_validation_binding = active.iter().any(|runtime| is_validation_binding(&runtime.binding));
        let mut tls_bindings = HashMap::<_, Vec<_>>::new();
        for binding in configured.into_iter().filter(|binding| binding.is_tls) {
            let runtime = active.iter().find(|runtime| runtime.binding.id == binding.id && runtime.binding.is_tls);
            for site in site_manager.get_sites_for_binding(&binding.id) {
                tls_bindings.entry(site.site.id.clone()).or_default().push((binding.port, runtime));
            }
        }

        let mut sites_existing_ids = HashMap::new();
        for site_runtime in site_manager.get_sites() {
            if site_runtime.site.id == TELEMETRY_SITE_ID || (site_runtime.site.id == ADMIN_PORTAL_SITE_ID && !site_runtime.site.tls_automatic_enabled) {
                continue;
            }

            self.site_states.entry(site_runtime.site.id.clone()).or_default();
            sites_existing_ids.insert(site_runtime.site.id.clone(), true);

            if let Some(mut site_state) = self.site_states.get_mut(&site_runtime.site.id) {
                site_state.site_id.clone_from(&site_runtime.site.id);
                site_state.site_hostnames = site_runtime.site.hostnames.clone();
                site_state.tls = site_tls_health(&site_runtime.site, tls_bindings.get(&site_runtime.site.id).map_or(&[], Vec::as_slice), has_validation_binding);
                site_state.file_cache_stats.enabled.store(site_runtime.site.file_cache_config.is_some(), Ordering::Relaxed);

                if site_runtime.site.file_cache_config.is_some() {
                    site_state.file_cache_stats.max_items.store(site_runtime.site.file_cache.get_cache_max_capacity() as usize, Ordering::Relaxed);
                    site_state
                        .file_cache_stats
                        .not_found_cache_max_items
                        .store(site_runtime.site.file_cache.get_404_cache_max_capacity() as usize, Ordering::Relaxed);
                } else {
                    site_state.file_cache_stats.max_items.store(0, Ordering::Relaxed);
                    site_state.file_cache_stats.not_found_cache_max_items.store(0, Ordering::Relaxed);
                }
            }
        }
        // Remove sites that no longer exist in the configuration
        self.site_states.retain(|id, _| sites_existing_ids.contains_key(id));
    }

    fn update_cache_for_sites(&self) {
        let site_manager = get_site_manager();
        for site_runtime in site_manager.get_sites() {
            if let Some(site_state) = self.site_states.get_mut(&site_runtime.site.id) {
                if site_runtime.site.file_cache_config.is_none() {
                    continue;
                }
                // runtime updated
                site_state.file_cache_stats.current_items.store(site_runtime.site.file_cache.get_current_item_count() as usize, Ordering::Relaxed);
                site_state
                    .file_cache_stats
                    .not_found_cache_items
                    .store(site_runtime.site.file_cache.get_404_cache_item_count() as usize, Ordering::Relaxed);
            }
        }
    }

    async fn monitoring_task() {
        // Initial wait a bit before starting to gather metrics, to allow the server to start up and serve some requests
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        let monitoring_state = get_monitoring_state();

        // Initial synchronization of bindings and sites
        monitoring_state.sync_bindings();
        monitoring_state.sync_sites();

        // Setup
        let update_interval_seconds = 1;
        let update_interval = tokio::time::Duration::from_secs(update_interval_seconds as u64);

        let mut last_update_instant = Instant::now();

        let monitoring_state = get_monitoring_state();

        loop {
            // Increment the monitor tick counter
            monitoring_state.monitor_tick.fetch_add(1, Ordering::Relaxed);

            // For each 60 ticks we trigger the binding sync, as they do not update very often
            if monitoring_state.monitor_tick.load(Ordering::Relaxed).is_multiple_of(60) {
                monitoring_state.sync_bindings();
            }
            // For each 10 ticks we trigger the site sync, as they do not update very often
            if monitoring_state.monitor_tick.load(Ordering::Relaxed).is_multiple_of(10) {
                monitoring_state.sync_sites();
            }

            // Update system info
            if let Some(system_mutex) = &monitoring_state.system_data
                && let Ok(mut system) = system_mutex.try_lock()
            {
                system.refresh_cpu_usage();
                system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
                if let Some(pid) = monitoring_state.pid {
                    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);

                    if let Some(process) = system.process(pid) {
                        monitoring_state.self_used_memory.store(process.memory() as usize, Ordering::Relaxed);
                    }
                }

                monitoring_state.cpu_usage.store(system.global_cpu_usage() as usize, Ordering::Relaxed);
                monitoring_state.memory_usage.store(system.used_memory() as usize, Ordering::Relaxed);
            }

            let elapsed_secs = last_update_instant.elapsed().as_secs_f64();
            last_update_instant = Instant::now();

            // Calculate requests per second
            let current_requests = monitoring_state.get_requests_served();
            let last_requests = monitoring_state.requests_served_last.load(Ordering::Relaxed);
            let requests_per_sec = Self::calculate_requests_per_sec(current_requests, last_requests, elapsed_secs);
            monitoring_state.requests_served_per_sec.store(requests_per_sec, Ordering::Relaxed);
            monitoring_state.requests_served_last.store(current_requests, Ordering::Relaxed);

            // Update binding specific requests per second
            for binding_state in monitoring_state.binding_states.iter() {
                let current_requests = binding_state.requests_served.load(Ordering::Relaxed);
                let last_requests = binding_state.requests_served_last.load(Ordering::Relaxed);
                let requests_per_sec = Self::calculate_requests_per_sec(current_requests, last_requests, elapsed_secs);
                binding_state.requests_served_per_sec.store(requests_per_sec, Ordering::Relaxed);
                binding_state.requests_served_last.store(current_requests, Ordering::Relaxed);
            }

            // Update site specific requests per second
            for site_state in monitoring_state.site_states.iter() {
                let current_requests = site_state.requests_served.load(Ordering::Relaxed);
                let last_requests = site_state.requests_served_last.load(Ordering::Relaxed);
                let requests_per_sec = Self::calculate_requests_per_sec(current_requests, last_requests, elapsed_secs);
                site_state.requests_served_per_sec.store(requests_per_sec, Ordering::Relaxed);
                site_state.requests_served_last.store(current_requests, Ordering::Relaxed);
            }

            // Update file cache statistics
            monitoring_state.update_cache_for_sites();

            tokio::time::sleep(update_interval).await;
        }
    }

    fn calculate_requests_per_sec(current_requests: usize, last_requests: usize, elapsed_secs: f64) -> usize {
        let requests_diff = current_requests.saturating_sub(last_requests);
        (requests_diff as f64 / elapsed_secs.max(0.001)).round() as usize
    }

    pub fn increment_requests_served_with_site(&self, binding_id: &str, site_id: &str) {
        // Increment global and binding-specific counters
        self.increment_requests_served(binding_id);
        // Site-specific
        if let Some(site_state) = self.site_states.get(site_id) {
            site_state.requests_served.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn increment_requests_served(&self, binding_id: &str) {
        // Global
        self.requests_served.fetch_add(1, Ordering::Relaxed);
        // Binding-specific
        if let Some(binding_state) = self.binding_states.get(binding_id) {
            binding_state.requests_served.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn get_requests_served(&self) -> usize {
        self.requests_served.load(Ordering::Relaxed)
    }

    pub fn get_active_connections(&self) -> usize {
        get_binding_manager().lock().unwrap_or_else(|error| error.into_inner()).global_connection_usage().active as usize
    }

    pub fn get_requests_per_sec(&self) -> usize {
        self.requests_served_per_sec.load(Ordering::Relaxed)
    }

    pub fn get_uptime_seconds(&self) -> u64 {
        self.server_start_time.elapsed().unwrap_or_default().as_secs()
    }

    pub async fn get_json(&self) -> serde_json::Value {
        self.json_with_connection_usage(connection_snapshot())
    }

    fn json_with_connection_usage(&self, connections: ConnectionSnapshot) -> serde_json::Value {
        let site_states: serde_json::Map<String, serde_json::Value> = self
            .site_states
            .iter()
            .map(|entry| {
                let state = entry.value();

                (
                    entry.key().clone(),
                    serde_json::json!({
                        "site_id": state.site_id,
                        "hostnames": state.site_hostnames,
                        "requests_served": state.requests_served.load(Ordering::Relaxed),
                        "requests_per_sec": state.requests_served_per_sec.load(Ordering::Relaxed),
                        "uptime_seconds": state.start_time.elapsed().unwrap_or_default().as_secs(),
                        "tls": state.tls,
                        "file_cache": {
                            "enabled": state.file_cache_stats.enabled.load(Ordering::Relaxed),
                            "current_items": state.file_cache_stats.current_items.load(Ordering::Relaxed),
                            "max_items": state.file_cache_stats.max_items.load(Ordering::Relaxed),
                            "not_found_cache_items": state.file_cache_stats.not_found_cache_items.load(Ordering::Relaxed),
                            "not_found_cache_max_items": state.file_cache_stats.not_found_cache_max_items.load(Ordering::Relaxed),
                        }
                    }),
                )
            })
            .collect();

        let binding_states: serde_json::Map<String, serde_json::Value> = self
            .binding_states
            .iter()
            .map(|entry| {
                let state = entry.value();
                let usage = connections.bindings.get(entry.key()).copied().unwrap_or(ConnectionUsage { active: 0, limit: state.max_connections });
                (
                    entry.key().clone(),
                    serde_json::json!({
                        "ip": state.ip,
                        "port": state.port,
                        "protocol": state.protocol,
                        "active_connections": usage.active,
                        "max_connections": usage.limit,
                        "requests_served": state.requests_served.load(Ordering::Relaxed),
                        "requests_per_sec": state.requests_served_per_sec.load(Ordering::Relaxed),
                        "uptime_seconds": state.start_time.elapsed().unwrap_or_default().as_secs(),
                    }),
                )
            })
            .collect();

        serde_json::json!({
            "requests_served": self.get_requests_served(),
            "requests_per_sec": self.requests_served_per_sec.load(Ordering::Relaxed),
            "active_connections": connections.global.active,
            "max_connections": connections.global.limit,
            "uptime_seconds": self.server_start_time.elapsed().unwrap_or_default().as_secs(),
            "site_states": site_states,
            "binding_states": binding_states,
            "memory_usage": self.memory_usage.load(Ordering::Relaxed),
            "total_memory": self.total_memory,
            "cpu_usage": self.cpu_usage.load(Ordering::Relaxed),
            "self_used_memory": self.self_used_memory.load(Ordering::Relaxed),
        })
    }
}

pub(crate) struct ConnectionSnapshot {
    pub global: ConnectionUsage,
    pub bindings: HashMap<String, ConnectionUsage>,
}

impl ConnectionSnapshot {
    fn from_binding_manager(manager: &BindingManager) -> Self {
        Self {
            global: manager.global_connection_usage(),
            bindings: manager
                .get_binding_runtimes()
                .iter()
                .filter(|runtime| runtime.should_be_monitored)
                .map(|runtime| (runtime.binding.id.clone(), runtime.connection_usage()))
                .collect(),
        }
    }
}

pub(crate) fn connection_snapshot() -> ConnectionSnapshot {
    let manager = get_binding_manager().lock().unwrap_or_else(|error| error.into_inner());
    ConnectionSnapshot::from_binding_manager(&manager)
}

fn site_tls_health(site: &Site, bindings: &[(u16, Option<&Arc<BindingRuntime>>)], has_validation_binding: bool) -> Option<SiteTlsHealth> {
    if !site.is_enabled || (bindings.is_empty() && !site.tls_automatic_enabled && !site.force_tls) {
        return None;
    }

    let mut health = SiteTlsHealth::default();
    let mut errors = BTreeSet::new();
    if bindings.is_empty() {
        errors.insert("Site has no HTTPS binding".into());
    }
    if site.tls_automatic_enabled && !has_validation_binding {
        errors.insert(MISSING_VALIDATION_BINDING.into());
    }

    let mut hostnames = site.hostnames.iter().map(|host| host.trim().to_ascii_lowercase()).collect::<Vec<_>>();
    if hostnames.is_empty() {
        hostnames.push("*".into());
    }
    if site.tls_automatic_enabled {
        for host in &hostnames {
            if let Err(reason) = Site::verify_hostname(host) {
                errors.insert(reason);
            } else if let Some(error) = acme_error(host) {
                errors.insert(format!("{host}: {error}"));
            }
        }
    }

    for (port, runtime) in bindings {
        let Some(runtime) = runtime else {
            errors.insert(format!("HTTPS binding on port {port} is inactive"));
            continue;
        };
        let resolver = runtime.tls_resolver.read().ok();
        match resolver.as_deref().and_then(Option::as_ref) {
            Some(Ok(resolver)) => {
                for host in &hostnames {
                    let (expiry, error) = resolver.site_certificate_health(site, host);
                    if let Some(expiry) = expiry {
                        health.expires_at = Some(health.expires_at.map_or(expiry, |current| current.min(expiry)));
                    }
                    if let Some(error) = error {
                        errors.insert(format!("{host}: {error}"));
                    }
                }
            }
            Some(Err(error)) => {
                errors.insert(format!("HTTPS on port {port}: {error}"));
            }
            None => {
                errors.insert(format!("HTTPS on port {port} is starting"));
            }
        }
    }
    if !errors.is_empty() {
        health.error = Some(errors.into_iter().collect::<Vec<_>>().join("\n"));
    }
    Some(health)
}

impl Default for MonitoringState {
    fn default() -> Self {
        Self::new()
    }
}

static CURRENT_STATE_SINGLETON: OnceLock<MonitoringState> = OnceLock::new();

pub fn get_monitoring_state() -> &'static MonitoringState {
    CURRENT_STATE_SINGLETON.get_or_init(MonitoringState::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::binding::Binding;

    #[tokio::test]
    async fn monitoring_reports_live_connection_usage_and_limits() {
        let mut manager = BindingManager::new();
        manager.set_global_connection_limit(4);
        let mut binding = Binding { ip: "127.0.0.1".into(), port: 0, max_connections: 3, ..Binding::new() };
        let admin = Binding { ip: "127.0.0.1".into(), port: 0, is_admin: true, ..Binding::new() };
        manager.add_binding(binding.clone()).unwrap();
        manager.add_binding(admin.clone()).unwrap();

        let state = MonitoringState::new();
        // Metadata may still have the previous limit after a live update.
        state.binding_states.insert(binding.id.clone(), BindingState { max_connections: 3, ..BindingState::default() });
        state.binding_states.insert("offline".into(), BindingState { max_connections: 6, ..BindingState::default() });
        let public_runtime = manager.get_binding_runtimes()[0].clone();
        let first = public_runtime.try_admit_connection().unwrap();
        let second = public_runtime.try_admit_connection().unwrap();
        let admin_connection = manager.get_binding_runtimes()[1].try_admit_connection().unwrap();
        binding.max_connections = 1;
        manager.add_binding(binding.clone()).unwrap();
        manager.set_global_connection_limit(2);

        let json = state.json_with_connection_usage(ConnectionSnapshot::from_binding_manager(&manager));
        assert_eq!(json["active_connections"], 3);
        assert_eq!(json["max_connections"], 2);
        let bindings = &json["binding_states"];
        assert_eq!(bindings[&binding.id]["active_connections"], 2);
        assert_eq!(bindings[&binding.id]["max_connections"], 1);
        assert_eq!(bindings["offline"]["active_connections"], 0);
        assert_eq!(bindings["offline"]["max_connections"], 6);
        assert!(bindings.get(&admin.id).is_none());

        drop((first, second, admin_connection));
        let json = state.json_with_connection_usage(ConnectionSnapshot::from_binding_manager(&manager));
        assert_eq!(json["active_connections"], 0);
        assert_eq!(json["binding_states"][&binding.id]["active_connections"], 0);
        manager.remove_binding(&binding.id);
        manager.remove_binding(&admin.id);
    }

    #[test]
    fn tls_health_reports_missing_bindings_and_listener_errors() {
        let mut site = Site::new();
        site.hostnames = vec!["www.example.com".into()];
        assert!(site_tls_health(&site, &[], false).is_none());

        site.tls_automatic_enabled = true;
        let health = site_tls_health(&site, &[], false).unwrap();
        let error = health.error.unwrap();
        assert!(error.contains("Site has no HTTPS binding"));
        assert!(error.contains(MISSING_VALIDATION_BINDING));

        let listener = Arc::new(BindingRuntime::new(Binding { is_tls: true, port: 8443, ..Binding::new() }));
        listener.set_tls_resolver(Err("TLS setup failed".into()));
        let health = site_tls_health(&site, &[(8443, Some(&listener))], true).unwrap();
        assert_eq!(health.error.as_deref(), Some("HTTPS on port 8443: TLS setup failed"));
    }
}
