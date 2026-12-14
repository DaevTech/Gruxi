use crate::config::binding::{Binding, Protocol};
use crate::core::triggers::get_trigger_handler;
use crate::file::app_paths::get_app_paths;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::runtime::{binding_manager::get_binding_manager, site_manager::get_site_manager};
use crate::tls::certificate_cache::{ServingCertificate, cache_path, sync_certificate_directory, write_atomically};
use crate::{debug, error, trace, warn};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls_acme::acme::{Account, ChallengeType, LETS_ENCRYPT_PRODUCTION_DIRECTORY, LETS_ENCRYPT_STAGING_DIRECTORY};
use rustls_acme::caches::DirCache;
use rustls_acme::{AccountCache, AcmeConfig, CertCache, EventError, EventOk, OrderError, ResolvesServerCertAcme};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;

/// Each hostname has its own independent ACME state (own order, own cached certificate).
/// A failing or pending host therefore never affects the certificates served for other hosts.
struct HostEntry {
    cancel_token: CancellationToken,
    resolver: Arc<ResolvesServerCertAcme>,
    errors: StdRwLock<HostErrors>,
}

#[derive(Default)]
struct HostErrors {
    order: Option<String>,
    account: Option<String>,
    certificate: Option<String>,
}

struct ManagerState {
    staging: bool,
    hosts: HashMap<String, Arc<HostEntry>>,
}

static MANAGER_STATE: Mutex<Option<ManagerState>> = Mutex::const_new(None);
static RECONCILE_LOCK: Mutex<()> = Mutex::const_new(());

const INITIAL_RECONCILE_RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONCILE_RETRY_DELAY: Duration = Duration::from_secs(60);
pub(crate) const MISSING_VALIDATION_BINDING: &str = "Automatic TLS requires an active HTTPS (TCP) binding on port 443";

pub(crate) fn is_validation_binding(binding: &Binding) -> bool {
    binding.is_tls && binding.protocol == Protocol::Tcp && binding.port == 443
}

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
    let mut last_error = None;
    loop {
        let retry = match reconcile().await {
            Ok(()) => {
                last_error = None;
                retry_delay = INITIAL_RECONCILE_RETRY_DELAY;
                false
            }
            Err(e) => {
                let message = e.to_string();
                if last_error.as_ref() != Some(&message) {
                    error!("Failed to reconcile ACME certificates: {}", message);
                    last_error = Some(message);
                }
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
/// The challenge resolver follows the currently configured ACME account.
static HOST_RESOLVERS: StdRwLock<Option<HashMap<String, Arc<HostEntry>>>> = StdRwLock::new(None);

// Serving certificates outlive the account and challenge state that obtained them.
static SERVING_CERTIFICATES: StdRwLock<Option<HashMap<String, AcmeCertificate>>> = StdRwLock::new(None);
static CACHE_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static SERVING_CACHE_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const CERT_WRITE_RETRY_DELAYS: [u64; 6] = [1, 2, 4, 8, 16, 30];

#[derive(Debug)]
pub(super) struct AcmeCertificate {
    pub(super) certificate: ServingCertificate,
    pub(super) staging: bool,
    saved: Arc<AtomicBool>,
}

pub(super) fn get_acme_certificate(hostname: &str) -> Option<Arc<rustls::sign::CertifiedKey>> {
    SERVING_CERTIFICATES.read().ok()?.as_ref()?.get(hostname)?.certificate.current_key()
}

pub(super) fn get_acme_certificate_health(hostname: &str) -> Option<(i64, bool, bool)> {
    let certificates = SERVING_CERTIFICATES.read().ok()?;
    let cert = certificates.as_ref()?.get(hostname)?;
    cert.certificate.current_key()?;
    Some((cert.certificate.expires_at(), cert.staging, cert.saved.load(Ordering::Acquire)))
}

pub(crate) fn acme_error(hostname: &str) -> Option<String> {
    let host = HOST_RESOLVERS.read().ok()?.as_ref()?.get(hostname)?.clone();
    let errors = host.errors.read().ok()?;
    let messages: Vec<_> = [&errors.order, &errors.certificate, &errors.account].into_iter().flatten().map(String::as_str).collect();
    (!messages.is_empty()).then(|| messages.join("\n"))
}

fn acme_error_message(error: &EventError<io::Error, io::Error>) -> String {
    let message = match error {
        EventError::Order(OrderError::BadAuth(auth)) => auth.challenges.iter()
            .find(|challenge| challenge.typ == ChallengeType::TlsAlpn01)
            .and_then(|challenge| challenge.error.as_ref()?.detail.as_deref())
            .map_or_else(|| format!("ACME TLS-ALPN-01 validation failed ({:?})", auth.status), |detail| format!("ACME validation failed: {detail}")),
        EventError::Order(OrderError::BadOrder(order)) => order.error.as_ref().and_then(|problem| problem.detail.as_deref())
            .map_or_else(|| format!("ACME order failed ({:?})", order.status), |detail| format!("ACME order failed: {detail}")),
        _ => format!("ACME {error}"),
    };
    message.chars().take(512).collect()
}

fn read_serving_record(cache_dir: &Path, host: &str) -> io::Result<Option<(String, Vec<u8>)>> {
    let path = cache_path(cache_dir, "serving-acme", host);
    let record = match std::fs::read(path) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut parts = record.splitn(2, |&byte| byte == b'\n');
    let directory = parts.next().and_then(|bytes| std::str::from_utf8(bytes).ok());
    match (directory, parts.next()) {
        (Some(directory), Some(pem)) => Ok(Some((directory.to_owned(), pem.to_vec()))),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "Invalid ACME serving record")),
    }
}

fn validated_certificate(host: &str, pem: &[u8]) -> io::Result<ServingCertificate> {
    let certificate = ServingCertificate::from_pem(pem).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    certificate.for_hostname(host).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "ACME certificate does not cover hostname"))?;
    Ok(certificate)
}

pub(super) async fn load_acme_certificate(cache_dir: &Path, host: &str) -> Option<AcmeCertificate> {
    let path = cache_dir.to_owned();
    let name = host.to_owned();
    let record = tokio::task::spawn_blocking(move || read_serving_record(&path, &name)).await;
    match record {
        Ok(Ok(Some((directory, pem)))) => {
            if let Ok(certificate) = validated_certificate(host, &pem) {
                return Some(AcmeCertificate { certificate, staging: directory == LETS_ENCRYPT_STAGING_DIRECTORY, saved: Arc::new(AtomicBool::new(true)) });
            }
        }
        Ok(Ok(None)) => {}
        error => warn!("Failed to read the serving ACME certificate for {}: {:?}", host, error),
    }
    // Older versions only stored certificates in the issuer-specific DirCache.
    let cache = DirCache::new(cache_dir);
    let domains = [host.to_owned()];
    for directory in [LETS_ENCRYPT_PRODUCTION_DIRECTORY, LETS_ENCRYPT_STAGING_DIRECTORY] {
        if let Ok(Some(pem)) = cache.load_cert(&domains, directory).await
            && let Ok(certificate) = validated_certificate(host, &pem)
        {
            return Some(AcmeCertificate { certificate, staging: directory == LETS_ENCRYPT_STAGING_DIRECTORY, saved: Arc::new(AtomicBool::new(true)) });
        }
    }
    None
}

struct ServingCertCache {
    dir: PathBuf,
    cancel_token: CancellationToken,
}

impl ServingCertCache {
    fn publish_certificate(&self, host: &str, directory_url: &str, certificate: ServingCertificate, saved: bool) -> io::Result<Arc<AtomicBool>> {
        let saved = Arc::new(AtomicBool::new(saved));
        let mut serving = SERVING_CERTIFICATES.write().map_err(|error| io::Error::other(error.to_string()))?;
        if self.cancel_token.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "ACME account stopped"));
        }
        serving.get_or_insert_with(HashMap::new).insert(host.to_owned(), AcmeCertificate {
            certificate,
            staging: directory_url == LETS_ENCRYPT_STAGING_DIRECTORY,
            saved: saved.clone(),
        });
        Ok(saved)
    }

    async fn persist_certificate(&self, host: &str, record: Vec<u8>, saved: Arc<AtomicBool>) -> io::Result<()> {
        let path = cache_path(&self.dir, "serving-acme", host);
        let record = Arc::new(record);
        let host: Arc<str> = host.into();
        let mut delays = CERT_WRITE_RETRY_DELAYS.into_iter();
        loop {
            let (path, dir, record, host, saved, cancel_token) =
                (path.clone(), self.dir.clone(), record.clone(), host.clone(), saved.clone(), self.cancel_token.clone());
            let result = tokio::task::spawn_blocking(move || {
                let _guard = SERVING_CACHE_WRITE_LOCK.lock().map_err(|error| io::Error::other(error.to_string()))?;
                if cancel_token.is_cancelled() {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "ACME account stopped"));
                }
                // A worker for a previous account can still have a blocking write queued.
                let is_current = SERVING_CERTIFICATES.read().map_err(|error| io::Error::other(error.to_string()))?
                    .as_ref().and_then(|certs| certs.get(host.as_ref()))
                    .is_some_and(|cert| Arc::ptr_eq(&cert.saved, &saved));
                if !is_current {
                    return Ok(());
                }
                write_atomically(&path, &record)?;
                sync_certificate_directory(&dir)?;
                saved.store(true, Ordering::Release);
                Ok(())
            }).await?;
            match result {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let Some(delay) = delays.next() else { return Err(error); };
                    tokio::select! {
                        _ = self.cancel_token.cancelled() => return Err(error),
                        _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
                    }
                }
            }
        }
    }
}

struct PrivateAccountCache(PathBuf);

impl PrivateAccountCache {
    fn account_path(&self, contact: &[String], directory_url: &str) -> PathBuf {
        // Keep the legacy filename format for migration. New accounts are keyed by CA directory.
        let mut hash = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
        for address in contact {
            hash.update(address.as_bytes());
            hash.update(&[0]);
        }
        hash.update(directory_url.as_bytes());
        self.0.join(format!("cached_account_{}", URL_SAFE_NO_PAD.encode(hash.finish())))
    }
}

pub(crate) fn migrate_account_keys(dir: &Path, email: &str) -> io::Result<()> {
    let cache = PrivateAccountCache(dir.to_owned());
    let contact = [format!("mailto:{email}")];
    for directory in [LETS_ENCRYPT_PRODUCTION_DIRECTORY, LETS_ENCRYPT_STAGING_DIRECTORY] {
        let destination = cache.account_path(&[], directory);
        if destination.try_exists()? {
            continue;
        }
        match std::fs::read(cache.account_path(&contact, directory)) {
            Ok(key) => {
                write_atomically(&destination, &key)?;
                sync_certificate_directory(dir)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl AccountCache for PrivateAccountCache {
    type EA = io::Error;

    async fn load_account(&self, _contact: &[String], directory_url: &str) -> io::Result<Option<Vec<u8>>> {
        let path = self.account_path(&[], directory_url);
        let dir = self.0.clone();
        tokio::task::spawn_blocking(move || {
            // Share a single key even when several hosts start together for the first time.
            let _guard = CACHE_WRITE_LOCK.lock().map_err(|error| io::Error::other(error.to_string()))?;
            match std::fs::read(&path) {
                Ok(key) => Ok(Some(key)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let key = Account::generate_key_pair();
                    write_atomically(&path, &key)?;
                    sync_certificate_directory(&dir)?;
                    Ok(Some(key))
                }
                Err(error) => Err(error),
            }
        }).await?
    }

    async fn store_account(&self, _contact: &[String], directory_url: &str, account: &[u8]) -> io::Result<()> {
        let path = self.account_path(&[], directory_url);
        let dir = self.0.clone();
        let key = account.to_vec();
        tokio::task::spawn_blocking(move || {
            let _guard = CACHE_WRITE_LOCK.lock().map_err(|error| io::Error::other(error.to_string()))?;
            match std::fs::read(&path) {
                Ok(existing) if existing == key => return Ok(()),
                Ok(_) => return Err(io::Error::other("A different ACME account key is already cached")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            write_atomically(&path, &key)?;
            sync_certificate_directory(&dir)
        })
        .await?
    }
}

#[async_trait::async_trait]
impl CertCache for ServingCertCache {
    type EC = io::Error;

    async fn load_cert(&self, domains: &[String], directory_url: &str) -> io::Result<Option<Vec<u8>>> {
        let host = &domains[0];
        let name = host.clone();
        let dir = self.dir.clone();
        let record = tokio::task::spawn_blocking(move || read_serving_record(&dir, &name)).await?;
        if let Ok(Some((directory, pem))) = record
            && directory == directory_url
            && let Ok(certificate) = validated_certificate(host, &pem)
        {
            self.publish_certificate(host, directory_url, certificate, true)?;
            return Ok(Some(pem));
        }
        if let Some(pem) = DirCache::new(&self.dir).load_cert(domains, directory_url).await?
            && validated_certificate(&domains[0], &pem).is_ok()
        {
            if let Err(error) = self.store_cert(domains, directory_url, &pem).await {
                warn!("Failed to migrate the serving ACME certificate for {}: {}", host, error);
            }
            return Ok(Some(pem));
        }
        Ok(None)
    }

    async fn store_cert(&self, domains: &[String], directory_url: &str, pem: &[u8]) -> io::Result<()> {
        let host = domains[0].clone();
        let certificate = validated_certificate(&host, pem)?;
        // The per-host ACME task retries persistence while handshakes use the published certificate.
        let saved = self.publish_certificate(&host, directory_url, certificate, false)?;
        let record = [directory_url.as_bytes(), b"\n", pem].concat();
        self.persist_certificate(&host, record, saved).await
    }
}

/// Get the ACME resolver for a hostname, if the host is ACME-managed.
pub fn get_acme_resolver_for_host(hostname: &str) -> Option<Arc<ResolvesServerCertAcme>> {
    let guard = HOST_RESOLVERS.read().ok()?;
    Some(guard.as_ref()?.get(&hostname.to_lowercase())?.resolver.clone())
}

/// Stop certificate ordering and drop the challenge resolvers.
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

    let staging = core_config.tls_settings.use_staging_server;
    let (has_validation_binding, desired) = tokio::task::spawn_blocking(collect_acme_domains).await??;
    if !has_validation_binding {
        shutdown_shared_acme_manager().await;
        return Err(MISSING_VALIDATION_BINDING.into());
    }

    if desired.is_empty() {
        debug!("ACME not enabled: no valid domains found with tls_automatic_enabled");
        shutdown_shared_acme_manager().await;
        return Ok(());
    }

    let app_paths = get_app_paths();
    let cache_dir = app_paths.certificates_dir.join("cache");

    let mut state_guard = MANAGER_STATE.lock().await;

    // Restart ordering and validation for the new account. Serving certificates stay available.
    if state_guard.as_ref().is_some_and(|s| s.staging != staging) {
        if let Some(old) = state_guard.take() {
            for (_, host) in old.hosts {
                host.cancel_token.cancel();
            }
        }
        if let Ok(mut resolvers) = HOST_RESOLVERS.write() {
            *resolvers = None;
        }
    }
    if let Ok(mut resolvers) = HOST_RESOLVERS.write()
        && let Some(map) = resolvers.as_mut()
    {
        map.retain(|host, _| desired.contains(host));
    }

    let state = state_guard.get_or_insert_with(|| ManagerState {
        staging,
        hosts: HashMap::new(),
    });

    // Remove hosts that are no longer configured.
    let removed: Vec<String> = state.hosts.keys().filter(|h| !desired.contains(*h)).cloned().collect();
    for host in removed {
        if let Some(entry) = state.hosts.remove(&host) {
            entry.cancel_token.cancel();
        }
        debug!("ACME host removed: {}", host);
    }

    // Start states for new hosts only.
    let mut started = 0u64;
    for host in desired.iter() {
        if state.hosts.contains_key(host) {
            continue;
        }

        let cancel_token = CancellationToken::new();
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let acme_config = AcmeConfig::new_with_provider(vec![host.clone()], provider.into())
            .cache_compose(ServingCertCache { dir: cache_dir.clone(), cancel_token: cancel_token.clone() }, PrivateAccountCache(cache_dir.clone()))
            .directory_lets_encrypt(!staging);

        let acme_state = acme_config.state();
        let entry = Arc::new(HostEntry { cancel_token, resolver: acme_state.resolver(), errors: StdRwLock::new(HostErrors::default()) });

        if let Ok(mut resolvers) = HOST_RESOLVERS.write() {
            resolvers.get_or_insert_with(HashMap::new).insert(host.clone(), entry.clone());
        }

        // Stagger initial orders when many hostnames are added at once.
        let start_delay = Duration::from_millis((started * 500).min(10_000));
        started += 1;
        spawn_acme_polling_task(host.clone(), acme_state, entry.clone(), start_delay);
        state.hosts.insert(host.clone(), entry);

        trace!("ACME host added: {} (staging={}, cache_dir='{}')", host, staging, cache_dir.display());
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
fn collect_acme_domains() -> Result<(bool, BTreeSet<String>), Box<dyn std::error::Error + Send + Sync>> {
    let mut all_domains: BTreeSet<String> = BTreeSet::new();
    let mut bindings = get_binding_manager().lock().map_err(|_| "binding manager lock poisoned")?;
    if !bindings.get_binding_runtimes().iter().any(|runtime| is_validation_binding(&runtime.binding)) {
        let configured = bindings.get_configuration_bindings().map_err(|error| format!("{MISSING_VALIDATION_BINDING}. Could not load bindings: {error:?}"))?;
        for binding in configured.into_iter().filter(is_validation_binding) {
            let _ = bindings.add_binding(binding);
        }
    }
    let runtimes = bindings.get_binding_runtimes();
    let has_validation_binding = runtimes.iter().any(|runtime| is_validation_binding(&runtime.binding));
    if !has_validation_binding {
        return Ok((false, all_domains));
    }
    for runtime in runtimes {
        let binding = &runtime.binding;
        if !binding.is_tls || binding.protocol != Protocol::Tcp {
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

    Ok((has_validation_binding, all_domains))
}

/// Spawn a background task that drives certificate acquisition and renewal for a single host.
/// The task stops when its cancellation token is cancelled or on shutdown.
fn spawn_acme_polling_task(host: String, mut acme_state: rustls_acme::AcmeState<io::Error, io::Error>, entry: Arc<HostEntry>, start_delay: Duration) {
    tokio::spawn(async move {
        trace!("ACME polling task started for {}", host);

        let triggers = get_trigger_handler();
        let shutdown_token = triggers.get_token("shutdown").await.unwrap_or_default();

        if !start_delay.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(start_delay) => {}
                _ = entry.cancel_token.cancelled() => return,
                _ = shutdown_token.cancelled() => return,
            }
        }

        loop {
            tokio::select! {
                _ = entry.cancel_token.cancelled() => {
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
                            if let Ok(mut errors) = entry.errors.write() {
                                match ok {
                                    EventOk::DeployedNewCert => errors.order = None,
                                    EventOk::DeployedCachedCert | EventOk::CertCacheStore => errors.certificate = None,
                                    EventOk::AccountCacheStore => errors.account = None,
                                }
                            }
                        }
                        Some(Err(err)) => {
                            // Ordering failures leave the serving certificate available.
                            warn!("ACME error for {}: {:?}", host, err);
                            if let Ok(mut errors) = entry.errors.write() {
                                let message = Some(acme_error_message(&err));
                                match err {
                                    EventError::Order(_) => errors.order = message,
                                    EventError::AccountCacheLoad(_) | EventError::AccountCacheStore(_) => errors.account = message,
                                    _ => errors.certificate = message,
                                }
                            }
                        }
                        None => {
                            error!("ACME event stream for {} ended", host);
                            if let Ok(mut errors) = entry.errors.write() {
                                errors.order = Some("ACME worker stopped".into());
                            }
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
    use tokio::fs;

    #[tokio::test]
    async fn private_account_cache_migrates_legacy_keys_and_reuses_them() {
        use crate::tls::certificate_cache::prepare_cache_directory;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("gruxi-acme-cache-{}", uuid::Uuid::new_v4()));
        let contact = ["mailto:admin@example.com".to_owned()];
        let domains = ["example.com".to_owned()];
        let issuer = LETS_ENCRYPT_PRODUCTION_DIRECTORY;
        let legacy = DirCache::new(&dir);
        let cache = PrivateAccountCache(dir.clone());

        prepare_cache_directory(&dir).unwrap();
        #[cfg(unix)]
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        legacy.store_account(&contact, issuer, b"legacy key").await.unwrap();
        legacy.store_cert(&domains, issuer, b"legacy certificate bundle").await.unwrap();

        #[cfg(unix)]
        {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            for entry in std::fs::read_dir(&dir).unwrap() {
                std::fs::set_permissions(entry.unwrap().path(), std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        prepare_cache_directory(&dir).unwrap();
        #[cfg(unix)]
        {
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
            for entry in std::fs::read_dir(&dir).unwrap() {
                assert_eq!(entry.unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        migrate_account_keys(&dir, "admin@example.com").unwrap();
        assert_eq!(cache.load_account(&[], issuer).await.unwrap().unwrap(), b"legacy key");
        assert_eq!(legacy.load_cert(&domains, issuer).await.unwrap().unwrap(), b"legacy certificate bundle");

        legacy.store_account(&contact, issuer, b"replacement key").await.unwrap();
        migrate_account_keys(&dir, "admin@example.com").unwrap();
        assert_eq!(cache.load_account(&[], issuer).await.unwrap().unwrap(), b"legacy key");
        let (first, second) = tokio::join!(
            cache.load_account(&[], LETS_ENCRYPT_STAGING_DIRECTORY),
            cache.load_account(&[], LETS_ENCRYPT_STAGING_DIRECTORY),
        );
        assert_eq!(first.unwrap().unwrap(), second.unwrap().unwrap());
        #[cfg(unix)]
        assert_eq!(std::fs::metadata(cache.account_path(&[], issuer)).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn acme_keeps_the_last_certificate_until_a_valid_replacement_is_available() {
        let dir = std::env::temp_dir().join(format!("gruxi-acme-cache-{}", uuid::Uuid::new_v4()));
        let host = format!("{}.example.com", uuid::Uuid::new_v4());
        let domains = [host.clone()];
        let first = rcgen::generate_simple_self_signed(domains.to_vec()).unwrap();
        let second = rcgen::generate_simple_self_signed(domains.to_vec()).unwrap();
        let unrelated = rcgen::generate_simple_self_signed(vec!["unrelated.example.com".into()]).unwrap();
        let mut expired_params = rcgen::CertificateParams::new(domains.to_vec()).unwrap();
        expired_params.not_after = rcgen::date_time_ymd(2000, 1, 1);
        let expired_key = rcgen::KeyPair::generate().unwrap();
        let expired = expired_params.self_signed(&expired_key).unwrap();
        let expired_pem = format!("{}{}", expired_key.serialize_pem(), expired.pem());
        let bundle = |cert: &rcgen::CertifiedKey<rcgen::KeyPair>| format!("{}{}", cert.signing_key.serialize_pem(), cert.cert.pem());
        let first_pem = bundle(&first);
        let second_pem = bundle(&second);
        let old_account = ServingCertCache { dir: dir.clone(), cancel_token: CancellationToken::new() };
        let new_account = ServingCertCache { dir: dir.clone(), cancel_token: CancellationToken::new() };

        DirCache::new(&dir).store_cert(&domains, LETS_ENCRYPT_PRODUCTION_DIRECTORY, first_pem.as_bytes()).await.unwrap();
        let legacy = load_acme_certificate(&dir, &host).await.unwrap();
        assert_eq!(legacy.certificate.current_key().unwrap().cert[0], *first.cert.der());
        old_account.load_cert(&domains, LETS_ENCRYPT_PRODUCTION_DIRECTORY).await.unwrap().unwrap();
        old_account.cancel_token.cancel();

        assert!(new_account.load_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY).await.unwrap().is_none());
        assert!(new_account.store_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY, bundle(&unrelated).as_bytes()).await.is_err());
        assert!(new_account.store_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY, expired_pem.as_bytes()).await.is_err());
        assert_eq!(get_acme_certificate(&host).unwrap().cert[0], *first.cert.der());
        assert_eq!(load_acme_certificate(&dir, &host).await.unwrap().certificate.current_key().unwrap().cert[0], *first.cert.der());

        new_account.store_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY, second_pem.as_bytes()).await.unwrap();
        assert!(old_account.store_cert(&domains, LETS_ENCRYPT_PRODUCTION_DIRECTORY, first_pem.as_bytes()).await.is_err());
        assert_eq!(get_acme_certificate(&host).unwrap().cert[0], *second.cert.der());
        let certificate = load_acme_certificate(&dir, &host).await.unwrap();
        assert!(certificate.staging);
        assert_eq!(certificate.certificate.current_key().unwrap().cert[0], *second.cert.der());
        fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn acme_serves_a_renewal_while_retrying_a_cache_write() {
        let dir = std::env::temp_dir().join(format!("gruxi-acme-retry-{}", uuid::Uuid::new_v4()));
        let host = format!("{}.example.com", uuid::Uuid::new_v4());
        let domains = [host.clone()];
        let issuer = LETS_ENCRYPT_PRODUCTION_DIRECTORY;
        let cache = ServingCertCache { dir: dir.clone(), cancel_token: CancellationToken::new() };
        let bundle = |cert: &rcgen::CertifiedKey<rcgen::KeyPair>| format!("{}{}", cert.signing_key.serialize_pem(), cert.cert.pem());
        let old = rcgen::generate_simple_self_signed(domains.to_vec()).unwrap();
        let renewal = rcgen::generate_simple_self_signed(domains.to_vec()).unwrap();
        cache.store_cert(&domains, issuer, bundle(&old).as_bytes()).await.unwrap();

        let path = cache_path(&dir, "serving-acme", &host);
        let old_path = dir.join("old.pem");
        fs::rename(&path, &old_path).await.unwrap();
        // An existing directory blocks replacing this path on both Unix and Windows.
        fs::create_dir(&path).await.unwrap();
        let pem = bundle(&renewal);
        let installation = cache.store_cert(&domains, issuer, pem.as_bytes());
        tokio::pin!(installation);
        assert!(tokio::time::timeout(Duration::from_millis(250), installation.as_mut()).await.is_err());
        assert_eq!(get_acme_certificate(&host).unwrap().cert[0], *renewal.cert.der());
        assert!(!get_acme_certificate_health(&host).unwrap().2);

        fs::remove_dir(&path).await.unwrap();
        fs::rename(old_path, &path).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), installation).await.unwrap().unwrap();
        assert!(get_acme_certificate_health(&host).unwrap().2);

        SERVING_CERTIFICATES.write().unwrap().as_mut().unwrap().remove(&host);
        let reloaded = load_acme_certificate(&dir, &host).await.unwrap();
        assert_eq!(reloaded.certificate.current_key().unwrap().cert[0], *renewal.cert.der());
        fs::remove_dir_all(dir).await.unwrap();
    }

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
