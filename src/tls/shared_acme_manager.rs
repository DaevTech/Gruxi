use crate::core::triggers::get_trigger_handler;
use crate::file::app_paths::get_app_paths;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::runtime::{binding_manager::get_binding_manager, site_manager::get_site_manager};
use crate::{debug, error, trace, warn};
use rustls_acme::caches::DirCache;
use rustls_acme::{AcmeConfig, ResolvesServerCertAcme};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;
use tokio::fs;
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;

/// Each hostname has its own independent ACME state (own order, own cached certificate).
/// A failing or pending host therefore never affects the certificates served for other hosts.
struct HostEntry {
    cancel_token: CancellationToken,
}

struct ManagerState {
    /// Account settings the running states were created with (email, staging). A change restarts all hosts.
    account_key: String,
    hosts: HashMap<String, HostEntry>,
}

static MANAGER_STATE: Mutex<Option<ManagerState>> = Mutex::const_new(None);
static RECONCILE_LOCK: Mutex<()> = Mutex::const_new(());

const INITIAL_RECONCILE_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONCILE_RETRY_DELAY: Duration = Duration::from_secs(60);

pub fn start_acme_reconciliation() {
    let mut changes = get_site_manager().subscribe_changes();
    tokio::spawn(async move {
        let shutdown = get_trigger_handler().get_token("shutdown").await;
        let Some(shutdown) = shutdown else {
            error!("Failed to subscribe to shutdown for ACME reconciliation");
            return;
        };
        run_reconciliation(&mut changes, &shutdown, initialize_shared_acme_manager).await;
        shutdown_shared_acme_manager().await;
    });
}

async fn run_reconciliation<F, Fut>(changes: &mut tokio::sync::watch::Receiver<u64>, shutdown: &CancellationToken, mut reconcile: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>,
{
    let mut retry_delay = INITIAL_RECONCILE_RETRY_DELAY;
    loop {
        let retry = match reconcile().await {
            Ok(()) => {
                retry_delay = INITIAL_RECONCILE_RETRY_DELAY;
                false
            }
            Err(e) => {
                error!("Failed to reconcile ACME certificates: {}", e);
                true
            }
        };
        tokio::select! {
            _ = shutdown.cancelled() => break,
            result = changes.changed() => {
                if result.is_err() {
                    error!("Site change notifications stopped for ACME reconciliation");
                    break;
                }
            }
            _ = tokio::time::sleep(retry_delay), if retry => {}
        }
        if retry {
            retry_delay = retry_delay.saturating_mul(2).min(MAX_RECONCILE_RETRY_DELAY);
        }
    }
}

/// Per-hostname resolvers, readable synchronously from the TLS handshake path.
/// Updated incrementally so existing hosts keep serving their certificate during reloads.
static HOST_RESOLVERS: StdRwLock<Option<HashMap<String, Arc<ResolvesServerCertAcme>>>> = StdRwLock::new(None);

/// Get the ACME resolver for a hostname, if the host is ACME-managed.
pub fn get_acme_resolver_for_host(hostname: &str) -> Option<Arc<ResolvesServerCertAcme>> {
    let guard = HOST_RESOLVERS.read().ok()?;
    guard.as_ref()?.get(&hostname.to_lowercase()).cloned()
}

/// Whether ACME is configured (account email set), so bindings should accept the ACME TLS-ALPN protocol.
pub fn is_acme_configured() -> bool {
    let configuration_manager = get_configuration_manager();
    let core_config = configuration_manager.get_core().load();

    !core_config.tls_settings.account_email.trim().is_empty()
}

/// Shut down all ACME states and drop their resolvers. Called on shutdown.
pub async fn shutdown_shared_acme_manager() {
    let mut state = MANAGER_STATE.lock().await;
    if let Some(existing) = state.take() {
        debug!("Shutting down shared ACME manager");
        for (_, host) in existing.hosts {
            host.cancel_token.cancel();
        }
    }
    if let Ok(mut resolvers) = HOST_RESOLVERS.write() {
        *resolvers = None;
    }
}

/// Initialize or reconcile the ACME hosts with the current configuration.
/// Hosts that are unchanged keep their running state and certificate; only added and removed hosts are touched.
pub async fn initialize_shared_acme_manager() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _reconcile = RECONCILE_LOCK.lock().await;
    let configuration_manager = get_configuration_manager();
    let core_config = configuration_manager.get_core().load();

    let tls_settings = &core_config.tls_settings;

    // ACME requires an account email to create/register the account.
    if tls_settings.account_email.trim().is_empty() {
        debug!("ACME not enabled: no account email configured");
        shutdown_shared_acme_manager().await;
        return Ok(());
    }

    let desired = collect_acme_domains()?;
    if desired.is_empty() {
        debug!("ACME not enabled: no valid domains found with tls_automatic_enabled");
        shutdown_shared_acme_manager().await;
        return Ok(());
    }

    let account_key = format!("{}|{}", tls_settings.account_email.trim().to_lowercase(), tls_settings.use_staging_server);

    let app_paths = get_app_paths();
    let cache_dir = app_paths.certificates_dir.join("cache").display().to_string();
    fs::create_dir_all(&cache_dir)
        .await
        .map_err(|e| format!("Failed to create ACME cache directory '{}': {}", cache_dir, e))?;

    let mut state_guard = MANAGER_STATE.lock().await;

    // Account settings changed: restart everything.
    if state_guard.as_ref().is_some_and(|s| s.account_key != account_key) {
        if let Some(old) = state_guard.take() {
            for (_, host) in old.hosts {
                host.cancel_token.cancel();
            }
        }
        if let Ok(mut resolvers) = HOST_RESOLVERS.write() {
            *resolvers = None;
        }
    }

    let state = state_guard.get_or_insert_with(|| ManagerState {
        account_key: account_key.clone(),
        hosts: HashMap::new(),
    });

    // Remove hosts that are no longer configured.
    let removed: Vec<String> = state.hosts.keys().filter(|h| !desired.contains(*h)).cloned().collect();
    for host in removed {
        if let Some(entry) = state.hosts.remove(&host) {
            entry.cancel_token.cancel();
        }
        if let Ok(mut resolvers) = HOST_RESOLVERS.write() {
            if let Some(map) = resolvers.as_mut() {
                map.remove(&host);
            }
        }
        debug!("ACME host removed: {}", host);
    }

    // Start states for new hosts only.
    let mut started = 0u64;
    for host in desired.iter() {
        if state.hosts.contains_key(host) {
            continue;
        }

        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let acme_config = AcmeConfig::new_with_provider(vec![host.clone()], provider.into())
            .cache_with_boxed_err(DirCache::new(cache_dir.clone()))
            .directory_lets_encrypt(!tls_settings.use_staging_server)
            // rustls-acme requires `mailto:` prefix.
            .contact_push(format!("mailto:{}", tls_settings.account_email.trim()));

        let acme_state = acme_config.state();
        let resolver = acme_state.resolver();

        if let Ok(mut resolvers) = HOST_RESOLVERS.write() {
            resolvers.get_or_insert_with(HashMap::new).insert(host.clone(), resolver);
        }

        let cancel_token = CancellationToken::new();
        // Small stagger avoids concurrent first-time account creation racing in the shared cache.
        let start_delay = Duration::from_millis((started * 500).min(10_000));
        started += 1;
        spawn_acme_polling_task(host.clone(), acme_state, cancel_token.clone(), start_delay);
        state.hosts.insert(host.clone(), HostEntry { cancel_token });

        trace!("ACME host added: {} (staging={}, cache_dir='{}')", host, tls_settings.use_staging_server, cache_dir);
    }

    Ok(())
}

/// Get ACME-managed hostnames
#[allow(dead_code)]
pub async fn get_shared_acme_domains() -> HashSet<String> {
    let state = MANAGER_STATE.lock().await;
    state.as_ref().map(|s| s.hosts.keys().cloned().collect()).unwrap_or_default()
}

/// Collect all ACME-enabled hostnames across all TLS bindings
fn collect_acme_domains() -> Result<BTreeSet<String>, Box<dyn std::error::Error + Send + Sync>> {
    let mut all_domains: BTreeSet<String> = BTreeSet::new();
    let bindings = get_binding_manager().lock().map_err(|_| "binding manager lock poisoned")?;
    for runtime in bindings.get_binding_runtimes() {
        let binding = &runtime.binding;
        if !binding.is_tls {
            continue;
        }

        let sites = get_site_manager().get_sites_for_binding(&binding.id);

        for site in sites.iter().map(|runtime| &runtime.site).filter(|s| s.is_enabled && s.tls_automatic_enabled) {
            for hostname in &site.hostnames {
                let h = hostname.trim().to_lowercase();
                if let Err(reason) = crate::config::site::Site::verify_hostname(&h) {
                    warn!("Skipping invalid ACME hostname for site '{}': {}", site.id, reason);
                    continue;
                }
                all_domains.insert(h);
            }
        }
    }

    Ok(all_domains)
}

/// Spawn a background task that drives certificate acquisition and renewal for a single host.
/// The task stops when its cancellation token is cancelled or on shutdown.
/// which fires on every config reload; hosts are reconciled incrementally by initialize_shared_acme_manager instead.
fn spawn_acme_polling_task(host: String, mut acme_state: rustls_acme::AcmeState<Box<dyn std::fmt::Debug>, Box<dyn std::fmt::Debug>>, cancel_token: CancellationToken, start_delay: Duration) {
    tokio::spawn(async move {
        trace!("ACME polling task started for {}", host);

        let triggers = get_trigger_handler();
        let shutdown_token = triggers.get_token("shutdown").await.unwrap_or_default();

        if !start_delay.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(start_delay) => {}
                _ = cancel_token.cancelled() => return,
                _ = shutdown_token.cancelled() => return,
            }
        }

        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    debug!("ACME polling task for {} cancelled", host);
                    break;
                }
                _ = shutdown_token.cancelled() => {
                    debug!("ACME polling task for {} stopping due to shutdown signal", host);
                    break;
                }
                event = acme_state.next() => {
                    match event {
                        Some(Ok(ok)) => {
                            trace!("ACME event for {}: {:?}", host, ok);
                        }
                        Some(Err(err)) => {
                            // The previous certificate (if any) stays in the resolver; rustls-acme retries with backoff.
                            warn!("ACME error for {}: {:?}", host, err);
                        }
                        None => {
                            debug!("ACME event stream for {} ended", host);
                            break;
                        }
                    }
                }
            }
        }

        debug!("ACME polling task for {} ended", host);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn reconciliation_retries_and_responds_to_changes_and_shutdown() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let (sender, mut changes) = tokio::sync::watch::channel(0);
        let shutdown = CancellationToken::new();
        let handle = {
            let attempts = Arc::clone(&attempts);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                run_reconciliation(&mut changes, &shutdown, || {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    async move { if attempt < 2 || attempt == 3 { Err("temporary error".into()) } else { Ok(()) } }
                })
                .await;
            })
        };
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        sender.send(1).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        tokio::time::advance(Duration::from_secs(120)).await;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        sender.send(2).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 5);
        shutdown.cancel();
        handle.await.unwrap();
    }
}
