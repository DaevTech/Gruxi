use crate::core::triggers::get_trigger_handler;
use crate::file::app_paths::get_app_paths;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::runtime::{binding_manager::get_binding_manager, site_manager::get_site_manager};
use crate::tls::certificate_cache::{ServingCertificate, cache_path, sync_certificate_directory, write_atomically};
use crate::{debug, error, trace, warn};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls_acme::acme::{LETS_ENCRYPT_PRODUCTION_DIRECTORY, LETS_ENCRYPT_STAGING_DIRECTORY};
use rustls_acme::caches::DirCache;
use rustls_acme::{AccountCache, AcmeConfig, CertCache, ResolvesServerCertAcme};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;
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
/// The challenge resolver follows the currently configured ACME account.
static HOST_RESOLVERS: StdRwLock<Option<HashMap<String, Arc<ResolvesServerCertAcme>>>> = StdRwLock::new(None);

// Serving certificates outlive the account and challenge state that obtained them.
static SERVING_CERTIFICATES: StdRwLock<Option<HashMap<String, ServingCertificate>>> = StdRwLock::new(None);
static CACHE_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn get_acme_certificate(hostname: &str) -> Option<Arc<rustls::sign::CertifiedKey>> {
    SERVING_CERTIFICATES.read().ok()?.as_ref()?.get(hostname)?.current_key()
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

pub(super) async fn load_acme_certificate(cache_dir: &Path, host: &str) -> Option<ServingCertificate> {
    let path = cache_dir.to_owned();
    let name = host.to_owned();
    let record = tokio::task::spawn_blocking(move || read_serving_record(&path, &name)).await;
    match record {
        Ok(Ok(Some((_, pem)))) => {
            if let Ok(certificate) = validated_certificate(host, &pem) {
                return Some(certificate);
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
            return Some(certificate);
        }
    }
    None
}

struct ServingCertCache {
    dir: PathBuf,
    cancel_token: CancellationToken,
}

struct PrivateAccountCache(PathBuf);

impl PrivateAccountCache {
    fn account_path(&self, contact: &[String], directory_url: &str) -> PathBuf {
        // Keep rustls-acme 0.15's filename format so existing account keys are reused.
        let mut hash = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
        for address in contact {
            hash.update(address.as_bytes());
            hash.update(&[0]);
        }
        hash.update(directory_url.as_bytes());
        self.0.join(format!("cached_account_{}", URL_SAFE_NO_PAD.encode(hash.finish())))
    }
}

#[async_trait::async_trait]
impl AccountCache for PrivateAccountCache {
    type EA = io::Error;

    async fn load_account(&self, contact: &[String], directory_url: &str) -> io::Result<Option<Vec<u8>>> {
        match tokio::fs::read(self.account_path(contact, directory_url)).await {
            Ok(key) => Ok(Some(key)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn store_account(&self, contact: &[String], directory_url: &str, account: &[u8]) -> io::Result<()> {
        let path = self.account_path(contact, directory_url);
        let dir = self.0.clone();
        let key = account.to_vec();
        tokio::task::spawn_blocking(move || {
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
        let host = domains[0].clone();
        let dir = self.dir.clone();
        let record = tokio::task::spawn_blocking(move || read_serving_record(&dir, &host)).await?;
        if let Ok(Some((directory, pem))) = record
            && directory == directory_url
            && validated_certificate(&domains[0], &pem).is_ok()
        {
            self.store_cert(domains, directory_url, &pem).await?;
            return Ok(Some(pem));
        }
        if let Some(pem) = DirCache::new(&self.dir).load_cert(domains, directory_url).await?
            && validated_certificate(&domains[0], &pem).is_ok()
        {
            self.store_cert(domains, directory_url, &pem).await?;
            return Ok(Some(pem));
        }
        Ok(None)
    }

    async fn store_cert(&self, domains: &[String], directory_url: &str, pem: &[u8]) -> io::Result<()> {
        let host = domains[0].clone();
        let certificate = validated_certificate(&host, pem)?;
        let path = cache_path(&self.dir, "serving-acme", &host);
        let record = [directory_url.as_bytes(), b"\n", pem].concat();
        let cancel_token = self.cancel_token.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = CACHE_WRITE_LOCK.lock().map_err(|error| io::Error::other(error.to_string()))?;
            if cancel_token.is_cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "ACME account stopped"));
            }
            write_atomically(&path, &record)?;
            SERVING_CERTIFICATES.write().map_err(|error| io::Error::other(error.to_string()))?
                .get_or_insert_with(HashMap::new).insert(host, certificate);
            Ok(())
        }).await?
    }
}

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
    let cache_dir = app_paths.certificates_dir.join("cache");

    let mut state_guard = MANAGER_STATE.lock().await;

    // Restart ordering and validation for the new account. Serving certificates stay available.
    if state_guard.as_ref().is_some_and(|s| s.account_key != account_key) {
        if let Some(old) = state_guard.take() {
            for (_, host) in old.hosts {
                host.cancel_token.cancel();
            }
        }
    }
    if let Ok(mut resolvers) = HOST_RESOLVERS.write()
        && let Some(map) = resolvers.as_mut()
    {
        map.retain(|host, _| desired.contains(host));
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
            .directory_lets_encrypt(!tls_settings.use_staging_server)
            // rustls-acme requires `mailto:` prefix.
            .contact_push(format!("mailto:{}", tls_settings.account_email.trim()));

        let acme_state = acme_config.state();
        let resolver = acme_state.resolver();

        if let Ok(mut resolvers) = HOST_RESOLVERS.write() {
            resolvers.get_or_insert_with(HashMap::new).insert(host.clone(), resolver);
        }

        // Small stagger avoids concurrent first-time account creation racing in the shared cache.
        let start_delay = Duration::from_millis((started * 500).min(10_000));
        started += 1;
        spawn_acme_polling_task(host.clone(), acme_state, cancel_token.clone(), start_delay);
        state.hosts.insert(host.clone(), HostEntry { cancel_token });

        trace!("ACME host added: {} (staging={}, cache_dir='{}')", host, tls_settings.use_staging_server, cache_dir.display());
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
fn spawn_acme_polling_task(host: String, mut acme_state: rustls_acme::AcmeState<io::Error, io::Error>, cancel_token: CancellationToken, start_delay: Duration) {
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
                            // Ordering failures leave the serving certificate available.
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
    use tokio::fs;

    #[tokio::test]
    async fn private_account_cache_preserves_legacy_keys_and_replaces_them() {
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
        assert!(cache.load_account(&contact, issuer).await.unwrap().is_none());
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
        assert_eq!(cache.load_account(&contact, issuer).await.unwrap().unwrap(), b"legacy key");
        assert_eq!(legacy.load_cert(&domains, issuer).await.unwrap().unwrap(), b"legacy certificate bundle");

        cache.store_account(&contact, issuer, b"replacement key").await.unwrap();
        assert_eq!(legacy.load_account(&contact, issuer).await.unwrap().unwrap(), b"replacement key");
        assert!(cache.load_account(&contact, LETS_ENCRYPT_STAGING_DIRECTORY).await.unwrap().is_none());
        #[cfg(unix)]
        assert_eq!(std::fs::metadata(cache.account_path(&contact, issuer)).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn acme_keeps_the_last_certificate_until_a_valid_replacement_is_saved() {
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
        assert_eq!(legacy.current_key().unwrap().cert[0], *first.cert.der());
        old_account.load_cert(&domains, LETS_ENCRYPT_PRODUCTION_DIRECTORY).await.unwrap().unwrap();
        old_account.cancel_token.cancel();

        assert!(new_account.load_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY).await.unwrap().is_none());
        assert!(new_account.store_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY, bundle(&unrelated).as_bytes()).await.is_err());
        assert!(new_account.store_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY, expired_pem.as_bytes()).await.is_err());
        assert_eq!(get_acme_certificate(&host).unwrap().cert[0], *first.cert.der());
        assert_eq!(load_acme_certificate(&dir, &host).await.unwrap().current_key().unwrap().cert[0], *first.cert.der());

        new_account.store_cert(&domains, LETS_ENCRYPT_STAGING_DIRECTORY, second_pem.as_bytes()).await.unwrap();
        assert!(old_account.store_cert(&domains, LETS_ENCRYPT_PRODUCTION_DIRECTORY, first_pem.as_bytes()).await.is_err());
        assert_eq!(get_acme_certificate(&host).unwrap().cert[0], *second.cert.der());
        assert_eq!(load_acme_certificate(&dir, &host).await.unwrap().current_key().unwrap().cert[0], *second.cert.der());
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
