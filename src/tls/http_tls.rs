use crate::runtime::site_manager::{get_site_manager, SiteRuntime};
use crate::file::app_paths::get_app_paths;
use crate::core::database_connection::get_database_connection;
use crate::tls::certificate_cache::{ServingCertificate, cache_path, certified_key, encode_pem, sync_certificate_directory, write_atomically};
use crate::tls::shared_acme_manager::{AcmeCertificate, get_acme_certificate, get_acme_certificate_health, get_acme_resolver_for_host, is_validation_binding, load_acme_certificate};
use crate::{debug, warn};
use rustls::crypto::aws_lc_rs;
use rustls_pki_types::pem::{Error as PemError, PemObject};
use rustls_pki_types::{CertificateDer, DnsName, PrivateKeyDer};
use std::io;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tls_listener::rustls as tokio_rustls;
use tokio::fs;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey as RustlsCertifiedKey;
use tokio_rustls::rustls::{self, ServerConfig as RustlsServerConfig};

use crate::config::binding::Binding;
use crate::config::admin_portal::AdminPortal;
use crate::config::site::Site;
use std::sync::Arc;

static CERT_BUILD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn validate_admin_certificate(admin: &AdminPortal) -> Result<(), String> {
    let cert_path = admin.get_tls_certificate_path();
    let key_path = admin.get_tls_key_path();
    if cert_path.is_empty() && key_path.is_empty() {
        return Ok(());
    }
    if cert_path.is_empty() || key_path.is_empty() {
        return Err("Both admin TLS certificate and key paths must be provided".to_string());
    }
    let mut site = Site::new();
    site.tls_cert_path = cert_path;
    site.tls_key_path = key_path;
    let (certs, key) = read_certificates_from_disk(&site).map_err(|error| format!("Unable to load admin TLS certificate and private key: {}", error))?;
    let signing_key = aws_lc_rs::sign::any_supported_type(&key).map_err(|e| format!("Invalid admin TLS private key: {}", e))?;
    RustlsCertifiedKey::new(certs.clone(), signing_key).keys_match().map_err(|e| format!("Admin TLS certificate and private key do not match: {}", e))?;
    verify_certificate_hostnames(&certs, std::iter::once(&admin.domain_name).filter(|name| !name.is_empty()))
}

pub fn validate_site_certificate(site: &Site) -> Result<(), String> {
    if site.tls_automatic_enabled {
        return Ok(());
    }
    let has_paths = !site.tls_cert_path.is_empty() || !site.tls_key_path.is_empty();
    let has_content = !site.tls_cert_content.is_empty() || !site.tls_key_content.is_empty();
    if !has_paths && !has_content {
        return Ok(());
    }
    let (certs, key) = if has_paths {
        if site.tls_cert_path.is_empty() || site.tls_key_path.is_empty() {
            return Err("Both TLS certificate and key paths are required".into());
        }
        read_certificates_from_disk(site)?
    } else {
        if site.tls_cert_content.is_empty() || site.tls_key_content.is_empty() {
            return Err("Both TLS certificate and key contents are required".into());
        }
        get_certificates_from_config(site).ok_or("Invalid TLS certificate or private key content")?
    };
    let signing_key = aws_lc_rs::sign::any_supported_type(&key).map_err(|e| format!("Invalid TLS private key: {}", e))?;
    RustlsCertifiedKey::new(certs.clone(), signing_key).keys_match().map_err(|e| format!("TLS certificate and key do not match: {}", e))?;
    verify_certificate_hostnames(&certs, site.hostnames.iter().filter(|name| name.as_str() != "*"))
}

fn verify_certificate_hostnames<'a>(certs: &[CertificateDer<'static>], hostnames: impl Iterator<Item = &'a String>) -> Result<(), String> {
    let leaf = certs.first().ok_or("TLS certificate chain is empty")?;
    let parsed = rustls::server::ParsedCertificate::try_from(leaf).map_err(|e| format!("Invalid TLS certificate: {}", e))?;
    for hostname in hostnames {
        let name = rustls_pki_types::ServerName::try_from(hostname.as_str()).map_err(|e| format!("Invalid TLS hostname '{}': {}", hostname, e))?;
        rustls::client::verify_server_name(&parsed, &name).map_err(|e| format!("TLS certificate does not cover hostname '{}': {}", hostname, e))?;
    }
    Ok(())
}

// Unified certificate resolver that combines per-hostname ACME certificates with manual/fallback certificates.
// ACME resolvers are looked up dynamically per SNI hostname, so hosts with a certificate keep being served
// while other hosts are still pending, failing or being added.
#[derive(Debug)]
pub struct UnifiedCertResolver {
    manual_certs: HashMap<String, Arc<ManualCertificate>>,
    failed_manual_hosts: HashSet<String>,
    manual_fallback: Option<Arc<ManualCertificate>>,
    generated_fallback: Option<Arc<ServingCertificate>>,
    fallback_error: Option<String>,
    needs_retry: bool,
    site_errors: HashMap<String, String>,
    is_public_acme_listener: bool,
    acme_hosts: HashSet<String>,
    cached_acme_certs: HashMap<String, AcmeCertificate>,
    retained_site_certs: HashMap<String, Arc<ServingCertificate>>,
}

struct ManualCertificate {
    site: Arc<SiteRuntime>,
    certificate: ServingCertificate,
}

impl std::fmt::Debug for ManualCertificate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ManualCertificate").field("site", &self.site.site.id).finish_non_exhaustive()
    }
}

impl ManualCertificate {
    fn matches_source(&self, site: &Site) -> bool {
        let previous = &self.site.site;
        if previous.id != site.id
            || previous.tls_cert_path != site.tls_cert_path
            || previous.tls_key_path != site.tls_key_path
        {
            return false;
        }
        if !site.tls_cert_path.is_empty() || !site.tls_key_path.is_empty() {
            return true;
        }
        previous.tls_cert_content == site.tls_cert_content
            && previous.tls_key_content == site.tls_key_content
    }
}

impl UnifiedCertResolver {
    fn new(binding: &Binding) -> Self {
        Self {
            manual_certs: HashMap::new(),
            failed_manual_hosts: HashSet::new(),
            manual_fallback: None,
            generated_fallback: None,
            fallback_error: None,
            needs_retry: false,
            site_errors: HashMap::new(),
            is_public_acme_listener: is_validation_binding(binding),
            acme_hosts: HashSet::new(),
            cached_acme_certs: HashMap::new(),
            retained_site_certs: HashMap::new(),
        }
    }

    fn accepts_acme_challenge_for(&self, hostname: &str) -> bool {
        // The public validation listener can answer for managed names on other bindings.
        self.is_public_acme_listener || self.acme_hosts.contains(hostname)
    }

    pub(crate) fn site_certificate_health(&self, site: &Site, hostname: &str) -> (Option<i64>, Option<String>) {
        let (expiry, error) = if site.tls_automatic_enabled {
            if !self.acme_hosts.contains(hostname) {
                return (None, Some("HTTPS listener is updating for this hostname".into()));
            }
            let acme = get_acme_certificate_health(hostname).or_else(|| {
                let cert = self.cached_acme_certs.get(hostname)?;
                cert.certificate.current_key()?;
                Some((cert.certificate.expires_at(), cert.staging, true))
            });
            if let Some((expiry, staging, saved)) = acme {
                let warnings = [
                    staging.then_some("Serving a Let's Encrypt staging certificate"),
                    (!saved).then_some("Serving the automatic certificate from memory only"),
                ];
                (Some(expiry), (staging || !saved).then(|| warnings.into_iter().flatten().collect::<Vec<_>>().join("\n")))
            } else if let Some(cert) = self.retained_site_certs.get(hostname).filter(|cert| cert.current_key().is_some()) {
                (Some(cert.expires_at()), Some("Automatic certificate pending. Serving a retained certificate".into()))
            } else {
                let error = self.fallback_error.clone().unwrap_or_else(|| "Waiting for a valid automatic certificate".into());
                (None, Some(error))
            }
        } else {
            let cert = if hostname == "*" || hostname.parse::<std::net::IpAddr>().is_ok() {
                self.manual_fallback.as_ref()
            } else {
                self.manual_certs.get(hostname)
            };
            if let Some(cert) = cert.filter(|cert| cert.matches_source(site)) {
                let error = if cert.certificate.current_key().is_none() {
                    Some("TLS certificate is outside its validity period".into())
                } else if hostname != "*" && cert.certificate.for_hostname(hostname).is_none() {
                    Some("TLS certificate does not cover this hostname".into())
                } else if site.tls_cert_path.is_empty() && site.tls_cert_content.is_empty() {
                    Some("Serving a generated self-signed certificate".into())
                } else {
                    None
                };
                (Some(cert.certificate.expires_at()), error)
            } else {
                (None, Some("No valid certificate installed for this hostname".into()))
            }
        };
        (expiry, self.site_errors.get(&site.id).cloned().or(error))
    }
}

impl ResolvesServerCert for UnifiedCertResolver {
    fn resolve(&self, client_hello: ClientHello) -> Option<std::sync::Arc<RustlsCertifiedKey>> {
        let is_acme_challenge = rustls_acme::is_tls_alpn_challenge(&client_hello);
        let sni_name = client_hello.server_name().map(|s| s.to_lowercase());

        if is_acme_challenge {
            let domain = sni_name.as_deref().filter(|name| self.accepts_acme_challenge_for(name))?;
            return get_acme_resolver_for_host(domain)?.resolve(client_hello);
        }

        if let Some(domain) = sni_name.as_ref().filter(|name| self.acme_hosts.contains(*name)) {
            let cert = get_acme_certificate(domain)
                .or_else(|| self.cached_acme_certs.get(domain)?.certificate.current_key())
                .or_else(|| self.retained_site_certs.get(domain)?.current_key());
            if cert.is_some() {
                return cert;
            }
        }

        if let Some(name) = sni_name.as_deref() {
            if let Some(manual) = self.manual_certs.get(name) {
                return manual.certificate.current_key();
            }
            if self.failed_manual_hosts.contains(name) {
                return None;
            }
        }

        self.manual_fallback.as_ref().and_then(|cert| cert.certificate.current_key())
            .or_else(|| self.generated_fallback.as_ref()?.current_key())
    }
}

/// Build a unified certificate resolver that handles both ACME and manual certificates.
pub async fn build_unified_cert_resolver(binding: &Binding) -> Result<UnifiedCertResolver, Box<dyn std::error::Error + Send + Sync>> {
    Ok(build_cert_resolver(binding, None).await)
}

async fn build_cert_resolver(binding: &Binding, previous: Option<&UnifiedCertResolver>) -> UnifiedCertResolver {
    let _build = CERT_BUILD_LOCK.lock().await;
    let sites = get_site_manager().get_sites_for_binding(&binding.id);
    build_unified_cert_resolver_for_sites(binding, &sites, &get_app_paths().certificates_dir, previous).await
}

async fn build_unified_cert_resolver_for_sites(
    binding: &Binding,
    sites: &[Arc<SiteRuntime>],
    certificates_dir: &Path,
    previous: Option<&UnifiedCertResolver>,
) -> UnifiedCertResolver {
    debug!("Building unified cert resolver for {}:{}", binding.ip, binding.port);

    let mut resolver = UnifiedCertResolver::new(binding);

    let cache_dir = certificates_dir.join("cache");
    for runtime in sites.iter().filter(|runtime| runtime.site.is_enabled && runtime.site.tls_automatic_enabled) {
        let site = &runtime.site;
        let path = cache_path(&cache_dir, "serving-site", &site.id);
        let retained = match fs::read(&path).await {
            Ok(pem) => ServingCertificate::from_pem(&pem).ok().map(Arc::new),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                warn!("Failed to read retained TLS certificate for site '{}': {}", site.id, error);
                None
            }
        };
        // Existing installations can still have a usable certificate in the site configuration.
        let configured = if site.tls_cert_path.is_empty() && site.tls_key_path.is_empty() {
            get_certificates_from_config(site)
        } else {
            get_certificates_from_disk(site).await
        }.and_then(|(certs, key)| certified_key(certs, &key).ok())
            .and_then(|key| ServingCertificate::new(Arc::new(key)).ok()).map(Arc::new);
        for hostname in &site.hostnames {
            let host = hostname.trim().to_lowercase();
            if !resolver.acme_hosts.insert(host.clone()) {
                continue;
            }
            if let Some(certificate) = load_acme_certificate(&cache_dir, &host).await {
                resolver.cached_acme_certs.insert(host.clone(), certificate);
            }
            if let Some(certificate) = retained.iter().chain(&configured).find(|cert| cert.for_hostname(&host).is_some()) {
                resolver.retained_site_certs.insert(host, Arc::clone(certificate));
            }
        }
    }

    for runtime in sites.iter().filter(|runtime| runtime.site.is_enabled && !runtime.site.tls_automatic_enabled) {
        let site = &runtime.site;
        let fresh = load_manual_certificate(runtime, binding, certificates_dir).await.and_then(|(certs, key)| {
            let certificate = ServingCertificate::new(Arc::new(certified_key(certs, &key)?))?;
            Ok((Arc::new(ManualCertificate { site: Arc::clone(runtime), certificate }), key))
        });
        let fresh = match fresh {
            Ok(cert) => Some(cert),
            Err(error) => {
                resolver.needs_retry = true;
                resolver.site_errors.insert(site.id.clone(), error.to_string());
                warn!("TLS certificate for binding '{}', site '{}', hosts {:?}: {}", binding.id, site.id, site.hostnames, error);
                None
            }
        };

        let mut has_fresh_name = false;
        let mut has_retained_name = false;
        for hostname in site.hostnames.iter().filter(|name| name.as_str() != "*") {
            let name = hostname.trim().to_ascii_lowercase();
            let is_ip = name.parse::<std::net::IpAddr>().is_ok();
            if !is_ip && DnsName::try_from(name.as_str()).is_err() {
                resolver.needs_retry = true;
                warn!("Invalid TLS hostname '{}' for binding '{}', site '{}'", hostname, binding.id, site.id);
                resolver.site_errors.entry(site.id.clone()).or_insert_with(|| format!("Invalid TLS hostname '{hostname}'"));
                resolver.failed_manual_hosts.insert(name);
                continue;
            }

            if let Some((manual, _)) = fresh.as_ref().filter(|(manual, _)| manual.certificate.for_hostname(&name).is_some()) {
                has_fresh_name = true;
                if !is_ip {
                    resolver.manual_certs.insert(name, Arc::clone(manual));
                }
                continue;
            }

            if fresh.is_some() {
                resolver.needs_retry = true;
                warn!("TLS certificate does not cover '{}' for binding '{}', site '{}'", hostname, binding.id, site.id);
                resolver.site_errors.entry(site.id.clone()).or_insert_with(|| format!("TLS certificate does not cover '{hostname}'"));
            }
            let retained = previous
                .and_then(|resolver| {
                    if is_ip {
                        resolver.manual_fallback.as_ref()
                    } else {
                        resolver.manual_certs.get(&name)
                    }
                })
                .filter(|manual| manual.matches_source(site) && manual.certificate.for_hostname(&name).is_some());
            if let Some(cert) = retained {
                has_retained_name = true;
                if !is_ip {
                    resolver.manual_certs.entry(name).or_insert_with(|| Arc::clone(cert));
                }
            } else {
                resolver.failed_manual_hosts.insert(name);
            }
        }

        let accepts_other_names = site.hostnames.is_empty() || site.hostnames.iter().any(|name| name == "*");
        if resolver.manual_fallback.is_none() {
            resolver.manual_fallback = if has_fresh_name || accepts_other_names {
                fresh.as_ref().map(|(cert, _)| Arc::clone(cert))
            } else {
                None
            };
            if resolver.manual_fallback.is_none() && (has_retained_name || accepts_other_names) {
                resolver.manual_fallback = previous.and_then(|resolver| resolver.manual_fallback.as_ref())
                    .filter(|cert| cert.matches_source(site) && cert.certificate.current_key().is_some()).cloned();
            }
        }

        if has_fresh_name
            && let Some((manual, key)) = fresh
            && let Some(cert) = manual.certificate.current_key()
        {
            let path = cache_path(&cache_dir, "serving-site", &site.id);
            let pem = encode_pem(&cert.cert, &key);
            let result = tokio::task::spawn_blocking(move || write_atomically(&path, pem.as_bytes())).await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            if let Err(error) = result {
                warn!("Failed to retain TLS certificate for site '{}': {}", site.id, error);
                resolver.site_errors.entry(site.id.clone()).or_insert_with(|| format!("Failed to retain TLS certificate: {error}"));
                resolver.needs_retry = true;
            }
        }
    }

    if resolver.manual_fallback.is_none() {
        let dir = certificates_dir.to_path_buf();
        match tokio::task::spawn_blocking(move || load_generated_fallback(&dir)).await {
            Ok(Ok(cert)) => resolver.generated_fallback = Some(Arc::new(cert)),
            result => {
                warn!("TLS fallback unavailable for binding '{}': {:?}", binding.id, result);
                resolver.fallback_error = Some(format!("Automatic certificate unavailable and TLS fallback failed: {result:?}"));
                resolver.needs_retry = true;
                resolver.generated_fallback = previous.and_then(|resolver| resolver.generated_fallback.clone());
            }
        }
    }

    resolver
}

async fn load_manual_certificate(
    runtime: &Arc<SiteRuntime>,
    binding: &Binding,
    certificates_dir: &Path,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), Box<dyn std::error::Error + Send + Sync>> {
    let site = &runtime.site;
    if !site.tls_cert_path.is_empty() || !site.tls_key_path.is_empty() {
        if site.tls_cert_path.is_empty() || site.tls_key_path.is_empty() {
            return Err("Both TLS certificate and key paths are required".into());
        }
        let runtime = Arc::clone(runtime);
        return Ok(tokio::task::spawn_blocking(move || read_certificates_from_disk(&runtime.site)).await??);
    }
    if !site.tls_cert_content.is_empty() || !site.tls_key_content.is_empty() {
        if site.tls_cert_content.is_empty() || site.tls_key_content.is_empty() {
            return Err("Both TLS certificate and key contents are required".into());
        }
        return get_certificates_from_config(site).ok_or_else(|| "Invalid TLS certificate or private key content".into());
    }

    let mut sans: Vec<_> = site.hostnames.iter()
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| name.parse::<std::net::IpAddr>().is_ok() || DnsName::try_from(name.as_str()).is_ok())
        .collect();
    if sans.is_empty() || site.hostnames.iter().any(|name| name == "*") {
        sans.push("localhost".to_string());
        if let Ok(hostname) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME"))
            && DnsName::try_from(hostname.as_str()).is_ok()
        {
            sans.push(hostname.to_ascii_lowercase());
        }
    }
    load_or_generate_site_certificate(runtime, binding.is_admin || binding.is_telemetry, certificates_dir, &sans).await
}

async fn load_or_generate_site_certificate(
    runtime: &Arc<SiteRuntime>,
    is_admin: bool,
    dir: &Path,
    sans: &[String],
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), Box<dyn std::error::Error + Send + Sync>> {
    let owner = if is_admin { "admin".to_string() } else { format!("site:{}", runtime.site.id) };
    let mut names = sans.to_vec();
    names.sort();
    names.dedup();
    let names_json = serde_json::to_string(&names)?;
    let existing = {
        let connection = get_database_connection()?;
        let mut statement = connection.prepare("SELECT cert_path, key_path, hostnames FROM generated_tls_certificates WHERE owner = ?")?;
        statement.bind((1, owner.as_str()))?;
        if statement.next()? == sqlite::State::Row {
            Some((statement.read::<String, _>(0)?, statement.read::<String, _>(1)?, statement.read::<String, _>(2)?))
        } else {
            None
        }
    };
    let dir = dir.to_path_buf();
    if let Some((cert_path, key_path, stored_names)) = existing && stored_names == names_json {
        let cert_path = dir.join(cert_path);
        let key_path = dir.join(key_path);
        let expected_names = names.clone();
        match tokio::task::spawn_blocking(move || read_generated_pair(&cert_path, &key_path, &expected_names)).await? {
            Ok(pair) => return Ok(pair),
            Err(error) if can_replace_generated(&error) => {
                warn!("Regenerating TLS certificate for '{}': {}", owner, error);
            }
            Err(error) => return Err(error.into()),
        }
    }

    // Only the database row publishes the new generation. An interruption before
    // the upsert leaves unreferenced files, and readers never see a half-written pair.
    let name = format!("generated-{}-{}", if is_admin { "admin" } else { "site" }, uuid::Uuid::new_v4());
    let cert_name = format!("{}.crt.pem", name);
    let key_name = format!("{}.key.pem", name);
    let cert_path = dir.join(&cert_name);
    let key_path = dir.join(&key_name);
    let new_cert = cert_path.clone();
    let new_key = key_path.clone();
    let pair = tokio::task::spawn_blocking(move || -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
        let generated = rcgen::generate_simple_self_signed(names.clone())?;
        let result = (|| {
            write_atomically(&new_key, generated.signing_key.serialize_pem().as_bytes())?;
            write_atomically(&new_cert, generated.cert.pem().as_bytes())?;
            sync_certificate_directory(&dir)?;
            read_generated_pair(&new_cert, &new_key, &names)
        })();
        if result.is_err() {
            remove_unpublished_pair(&new_cert, &new_key);
        }
        Ok(result?)
    }).await??;

    if let Err(error) = get_site_manager().record_generated_tls_paths(runtime, &owner, &cert_name, &key_name, &names_json) {
        remove_unpublished_pair(&cert_path, &key_path);
        return Err(format!("Failed to store generated certificate paths: {:?}", error).into());
    }
    Ok(pair)
}

fn remove_unpublished_pair(cert_path: &Path, key_path: &Path) {
    for path in [cert_path, key_path] {
        if let Err(error) = std::fs::remove_file(path) && error.kind() != io::ErrorKind::NotFound {
            warn!("Failed to remove unused generated TLS file '{}': {}", path.display(), error);
        }
    }
}

fn read_generated_pair(
    cert_path: &Path,
    key_path: &Path,
    names: &[String],
) -> io::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let (certs, key) = read_certificate_files(cert_path, key_path)?;
    verify_certificate_hostnames(&certs, names.iter()).map_err(invalid_pem)?;
    let certified = certified_key(certs, &key).map_err(invalid_pem)?;
    ServingCertificate::new(Arc::new(certified.clone())).map_err(invalid_pem)?;
    Ok((certified.cert, key))
}

fn can_replace_generated(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData)
}

fn invalid_pem(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn load_generated_fallback(dir: &Path) -> Result<ServingCertificate, Box<dyn std::error::Error + Send + Sync>> {
    // A listener can stop while this blocking task is still running.
    static FALLBACK_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = FALLBACK_WRITE_LOCK.lock().map_err(|_| "TLS fallback lock poisoned")?;
    let cache_dir = dir.join("cache");
    let bundle = cache_dir.join("generated-fallback.pem");
    let names = ["localhost".to_string()];
    let read_bundle = |pem: &[u8]| {
        let certificate = ServingCertificate::from_pem(pem).map_err(invalid_pem)?;
        certificate.for_hostname(&names[0]).ok_or_else(|| invalid_pem("Invalid fallback certificate hostname"))?;
        Ok::<_, io::Error>(certificate)
    };
    match std::fs::read(&bundle).and_then(|pem| read_bundle(&pem)) {
        Ok(certificate) => return Ok(certificate),
        Err(error) if can_replace_generated(&error) => {
            if error.kind() != io::ErrorKind::NotFound {
                warn!("Recovering generated TLS fallback '{}': {}", bundle.display(), error);
            }
        }
        Err(error) => return Err(error.into()),
    }

    // Keep an existing valid legacy pair so upgrades preserve its identity.
    let legacy_cert = dir.join("generated-fallback.crt.pem");
    let legacy_key = dir.join("generated-fallback.key.pem");
    match read_generated_pair(&legacy_cert, &legacy_key, &names) {
        Ok((certs, key)) => return Ok(ServingCertificate::new(Arc::new(certified_key(certs, &key)?))?),
        Err(error) if can_replace_generated(&error) => {}
        Err(error) => return Err(error.into()),
    }

    let generated = rcgen::generate_simple_self_signed(names.to_vec())?;
    let pem = format!("{}{}", generated.signing_key.serialize_pem(), generated.cert.pem());
    let certificate = read_bundle(pem.as_bytes())?;
    write_atomically(&bundle, pem.as_bytes())?;
    sync_certificate_directory(&cache_dir)?;
    sync_certificate_directory(dir)?;
    Ok(certificate)
}

fn get_certificates_from_config(site: &Site) -> Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    // Check if fields are filled out
    if site.tls_cert_content.is_empty() || site.tls_key_content.is_empty() {
        return None;
    }

    // Parse from content strings
    let certs_result: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(site.tls_cert_content.as_bytes()).collect();
    let cert_chain = match certs_result {
        Ok(certs) if certs.is_empty() => {
            warn!("Site: '{}' Certificate content contains no valid certificates", site.id);
            return None;
        }
        Ok(certs) => certs,
        Err(e) => {
            warn!("Site: '{}' Failed to parse TLS cert PEM content: {}", site.id, e);
            return None;
        }
    };

    let key_result = PrivateKeyDer::from_pem_slice(site.tls_key_content.as_bytes());
    let priv_key = match key_result {
        Ok(key) => key,
        Err(PemError::NoItemsFound) => {
            warn!("Site: '{}' No private key found in PEM content", site.id);
            return None;
        }
        Err(e) => {
            warn!("Site: '{}' Failed to parse TLS key PEM content: {}", site.id, e);
            return None;
        }
    };

    Some((cert_chain, priv_key))
}

async fn get_certificates_from_disk(site: &Site) -> Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    if site.tls_cert_path.is_empty() || site.tls_key_path.is_empty() {
        return None;
    }
    let site = site.clone();
    tokio::task::spawn_blocking(move || match read_certificates_from_disk(&site) {
        Ok(certificates) => Some(certificates),
        Err(error) => {
            warn!("Site: '{}' Failed to load TLS certificates: {}", site.id, error);
            None
        }
    })
    .await
    .unwrap_or_else(|error| {
        warn!("TLS certificate loader failed: {}", error);
        None
    })
}

fn read_certificates_from_disk(site: &Site) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
    let resolve_path = |path: &str| {
        if Path::new(path).is_absolute() {
            Path::new(path).to_path_buf()
        } else {
            get_app_paths().certificates_dir.join(path)
        }
    };
    read_certificate_files(&resolve_path(&site.tls_cert_path), &resolve_path(&site.tls_key_path)).map_err(|error| error.to_string())
}

fn read_certificate_files(cert_path: &Path, key_path: &Path) -> io::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let parse_error = |error: PemError, file_type: &str, path: &Path| {
        let kind = match &error {
            PemError::Io(error) => error.kind(),
            _ => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, format!("Failed to parse {file_type} '{}': {error}", path.display()))
    };
    let cert_file = std::fs::File::open(cert_path)
        .map_err(|e| io::Error::new(e.kind(), format!("Failed to open certificate '{}': {}", cert_path.display(), e)))?;
    let key_file = std::fs::File::open(key_path)
        .map_err(|e| io::Error::new(e.kind(), format!("Failed to open private key '{}': {}", key_path.display(), e)))?;
    let cert_chain: Vec<_> = CertificateDer::pem_reader_iter(cert_file)
        .collect::<Result<_, _>>()
        .map_err(|error| parse_error(error, "certificate", cert_path))?;
    if cert_chain.is_empty() {
        return Err(invalid_pem(format!("Certificate file '{}' contains no certificates", cert_path.display())));
    }
    let priv_key = PrivateKeyDer::from_pem_reader(key_file).map_err(|error| match error {
        PemError::NoItemsFound => invalid_pem(format!("No private key found in '{}'", key_path.display())),
        error => parse_error(error, "private key", key_path),
    })?;
    Ok((cert_chain, priv_key))
}

/// Build a TLS acceptor for new connections using the shared ACME manager.
pub async fn build_unified_tls_acceptor(binding: &Binding) -> Result<TlsAcceptor, Box<dyn std::error::Error + Send + Sync>> {
    Ok(build_tls_acceptor_update(binding, None).await?.acceptor)
}

pub(crate) struct TlsAcceptorUpdate {
    pub(crate) acceptor: TlsAcceptor,
    pub(crate) resolver: Arc<UnifiedCertResolver>,
}

impl TlsAcceptorUpdate {
    pub(crate) fn needs_retry(&self) -> bool {
        self.resolver.needs_retry
    }
}

pub(crate) async fn build_tls_acceptor_update(
    binding: &Binding,
    previous: Option<&UnifiedCertResolver>,
) -> Result<TlsAcceptorUpdate, Box<dyn std::error::Error + Send + Sync>> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();

    // Build the unified cert resolver with ACME and manual certs
    let resolver = Arc::new(build_cert_resolver(binding, previous).await);

    // Build ServerConfig with our unified resolver
    let mut server_config = RustlsServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .map_err(|_| "Protocol versions unavailable")?
        .with_no_client_auth()
        .with_cert_resolver(resolver.clone());

    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    if resolver.is_public_acme_listener || !resolver.acme_hosts.is_empty() {
        server_config.alpn_protocols.push(rustls_acme::acme::ACME_TLS_ALPN_NAME.to_vec());
    }

    let tls_acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));

    Ok(TlsAcceptorUpdate { acceptor: tls_acceptor, resolver })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls_acme::{CertCache, acme::LETS_ENCRYPT_PRODUCTION_DIRECTORY, caches::DirCache};
    use std::path::PathBuf;

    #[test]
    fn configured_certificates_must_cover_all_explicit_names() {
        let generated = rcgen::generate_simple_self_signed(vec!["*.example.com".into(), "127.0.0.1".into()]).unwrap();
        let mut site = Site::new();
        site.hostnames = vec!["www.example.com".into(), "127.0.0.1".into(), "*".into()];
        site.tls_cert_content = generated.cert.pem();
        site.tls_key_content = generated.signing_key.serialize_pem();
        assert!(validate_site_certificate(&site).is_ok());
        site.hostnames.push("other.example.org".into());
        assert!(validate_site_certificate(&site).unwrap_err().contains("other.example.org"));
        site.hostnames = vec!["deep.www.example.com".into()];
        assert!(validate_site_certificate(&site).is_err());
        site.tls_automatic_enabled = true;
        assert!(validate_site_certificate(&site).is_ok());
    }

    #[tokio::test]
    async fn generated_certificate_live_updates() {
        const CHILD: &str = "GRUXI_TEST_GENERATED_TLS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let dir = std::env::temp_dir().join(format!("gruxi-live-tls-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            let run = |stage| std::process::Command::new(std::env::current_exe().unwrap())
                .arg("tls::http_tls::tests::generated_certificate_live_updates")
                .env(CHILD, stage)
                .current_dir(&dir)
                .output().unwrap();
            let output = run("initial");
            let restart = if output.status.success() { Some(run("restart")) } else { None };
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(output.status.success(), "child test failed: {}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            let restart = restart.unwrap();
            assert!(restart.status.success(), "restart test failed: {}\n{}", String::from_utf8_lossy(&restart.stdout), String::from_utf8_lossy(&restart.stderr));
            return;
        }

        if std::env::var(CHILD).unwrap() == "restart" {
            crate::database::database_schema::initialize_database().unwrap();
            let db = get_database_connection().unwrap();
            let binding = {
                let mut statement = db.prepare("SELECT id FROM bindings LIMIT 1").unwrap();
                assert_eq!(statement.next().unwrap(), sqlite::State::Row);
                Binding { id: statement.read(0).unwrap(), is_tls: true, ..Binding::new() }
            };
            let resolver = build_unified_cert_resolver(&binding).await.unwrap();
            let mut statement = db.prepare("SELECT cert_path FROM generated_tls_certificates WHERE owner LIKE 'site:%'").unwrap();
            assert_eq!(statement.next().unwrap(), sqlite::State::Row);
            let cert_path: String = statement.read(0).unwrap();
            let cert = CertificateDer::from_pem_file(Path::new("certs").join(cert_path)).unwrap();
            assert_ne!(cert.as_ref(), std::fs::read("previous.der").unwrap());
            assert_eq!(handshake_certificate_for_host(acceptor(resolver), &[cert.clone()], "b.example").await, cert.as_ref());
            return;
        }

        for dir in ["db", "certs", "logs"] {
            std::fs::create_dir(dir).unwrap();
        }
        crate::database::database_schema::initialize_database().unwrap();
        crate::config::core::Core::new().save().unwrap();
        let manager = get_site_manager();
        let mut site = Site::new();
        site.hostnames = vec!["a.example".into()];
        manager.create_site(site.clone()).unwrap();
        let mut broken = Site::new();
        broken.hostnames = vec!["broken.example".into()];
        broken.tls_cert_path = "missing.crt.pem".into();
        broken.tls_key_path = "missing.key.pem".into();
        manager.create_site(broken.clone()).unwrap();

        let acme_host = "managed.example.com";
        let acme_cert = rcgen::generate_simple_self_signed(vec![acme_host.into()]).unwrap();
        let acme_pem = format!("{}{}", acme_cert.signing_key.serialize_pem(), acme_cert.cert.pem());
        DirCache::new("certs/cache")
            .store_cert(&[acme_host.to_string()], LETS_ENCRYPT_PRODUCTION_DIRECTORY, acme_pem.as_bytes())
            .await
            .unwrap();
        let mut automatic = Site::new();
        automatic.hostnames = vec![acme_host.into()];
        automatic.tls_automatic_enabled = true;
        manager.create_site(automatic.clone()).unwrap();

        let mut listeners = Vec::new();
        for _ in 0..2 {
            let listener = Arc::new(tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap());
            let binding = Binding {
                ip: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
                is_tls: true,
                ..Binding::new()
            };
            binding.save().unwrap();
            manager.change_relationship(&site.id, &binding.id, true).unwrap();
            manager.change_relationship(&broken.id, &binding.id, true).unwrap();
            manager.change_relationship(&automatic.id, &binding.id, true).unwrap();
            let runtime = Arc::new(crate::runtime::binding_manager::BindingRuntime::new(binding));
            tokio::spawn(crate::http::tcp_listener::tcp_connection_handler(Arc::clone(&runtime), listener));
            listeners.push(runtime);
        }

        async fn wait_for_certificate(site_id: &str, hostnames: &[&str], ports: &[u16]) -> Vec<u8> {
            let mut names: Vec<String> = hostnames.iter().map(|name| name.to_string()).collect();
            names.sort();
            let expected = serde_json::to_string(&names).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let path = {
                        let db = get_database_connection().unwrap();
                        let mut statement = db.prepare("SELECT cert_path, hostnames FROM generated_tls_certificates WHERE owner = ?").unwrap();
                        let owner = format!("site:{}", site_id);
                        statement.bind((1, owner.as_str())).unwrap();
                        if statement.next().unwrap() == sqlite::State::Row && statement.read::<String, _>(1).unwrap() == expected {
                            Some(statement.read::<String, _>(0).unwrap())
                        } else {
                            None
                        }
                    };
                    if let Some(path) = path {
                        let cert = CertificateDer::from_pem_file(Path::new("certs").join(path)).unwrap();
                        let mut roots = rustls::RootCertStore::empty();
                        roots.add(cert.clone()).unwrap();
                        let config = rustls::ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
                            .with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth();
                        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
                        let mut all_match = true;
                        for port in ports {
                            for hostname in hostnames {
                                let result = async {
                                    let stream = tokio::net::TcpStream::connect(("127.0.0.1", *port)).await.ok()?;
                                    let name = rustls_pki_types::ServerName::try_from(hostname.to_string()).ok()?;
                                    let stream = connector.connect(name, stream).await.ok()?;
                                    Some(stream.get_ref().1.peer_certificates()?.first()?.as_ref() == cert.as_ref())
                                }.await.unwrap_or(false);
                                all_match &= result;
                            }
                        }
                        if all_match {
                            return cert.as_ref().to_vec();
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }).await.expect("TLS certificates did not refresh")
        }

        let ports: Vec<u16> = listeners.iter().map(|runtime| runtime.binding.port).collect();
        let first = wait_for_certificate(&site.id, &["a.example"], &ports).await;
        site.hostnames.push("b.example".into());
        manager.update_site(site.clone()).unwrap();
        let second = wait_for_certificate(&site.id, &["a.example", "b.example"], &ports).await;
        assert_ne!(first, second);

        site.is_default = true;
        manager.update_site(site.clone()).unwrap();
        assert_eq!(second, wait_for_certificate(&site.id, &["a.example", "b.example"], &ports).await);
        site.hostnames.remove(0);
        manager.update_site(site.clone()).unwrap();
        let third = wait_for_certificate(&site.id, &["b.example"], &ports).await;
        assert_ne!(second, third);
        assert!(manager.get_site_by_id(&site.id).unwrap().site.tls_cert_path.is_empty());

        async fn wait_for_served(cert: CertificateDer<'static>, hostname: &str, ports: &[u16]) {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(cert.clone()).unwrap();
            let config = rustls::ClientConfig::builder_with_provider(aws_lc_rs::default_provider().into())
                .with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth();
            let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
            tokio::time::timeout(std::time::Duration::from_secs(15), async {
                loop {
                    let mut matched = true;
                    for port in ports {
                        let result = async {
                            let stream = tokio::net::TcpStream::connect(("127.0.0.1", *port)).await.ok()?;
                            let name = rustls_pki_types::ServerName::try_from(hostname.to_string()).unwrap();
                            let stream = connector.connect(name, stream).await.ok()?;
                            Some(stream.get_ref().1.peer_certificates()?.first()?.as_ref() == cert.as_ref())
                        }.await.unwrap_or(false);
                        matched &= result;
                    }
                    if matched {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }).await.expect("Certificate was not served on all bindings");
        }

        wait_for_served(acme_cert.cert.der().clone(), acme_host, &ports).await;

        let manual = rcgen::generate_simple_self_signed(vec!["b.example".into()]).unwrap();
        let cert_path = std::env::current_dir().unwrap().join("certs").join("manual.crt.pem");
        let key_path = std::env::current_dir().unwrap().join("certs").join("manual.key.pem");
        std::fs::write(&cert_path, manual.cert.pem()).unwrap();
        std::fs::write(&key_path, manual.signing_key.serialize_pem()).unwrap();
        site.tls_cert_path = cert_path.to_string_lossy().into_owned();
        site.tls_key_path = key_path.to_string_lossy().into_owned();
        manager.update_site(site.clone()).unwrap();
        wait_for_served(manual.cert.der().clone(), "b.example", &ports).await;
        std::fs::write(&key_path, "invalid key").unwrap();
        site.is_default = false;
        manager.update_site(site.clone()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        wait_for_served(manual.cert.der().clone(), "b.example", &ports).await;
        let replacement = rcgen::generate_simple_self_signed(vec!["b.example".into()]).unwrap();
        std::fs::write(&cert_path, replacement.cert.pem()).unwrap();
        std::fs::write(&key_path, replacement.signing_key.serialize_pem()).unwrap();
        wait_for_served(replacement.cert.der().clone(), "b.example", &ports).await;
        wait_for_served(acme_cert.cert.der().clone(), acme_host, &ports).await;

        site.tls_cert_path.clear();
        site.tls_key_path.clear();
        manager.update_site(site.clone()).unwrap();
        assert_eq!(third, wait_for_certificate(&site.id, &["b.example"], &ports).await);
        for runtime in listeners {
            runtime.stop_binding_token.cancel();
        }
        let db = get_database_connection().unwrap();
        let mut statement = db.prepare("SELECT key_path FROM generated_tls_certificates WHERE owner LIKE 'site:%'").unwrap();
        assert_eq!(statement.next().unwrap(), sqlite::State::Row);
        std::fs::remove_file(Path::new("certs").join(statement.read::<String, _>(0).unwrap())).unwrap();
        std::fs::write("previous.der", third).unwrap();
    }

    fn acceptor(resolver: UnifiedCertResolver) -> TlsAcceptor {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let server_config = RustlsServerConfig::builder_with_provider(provider.clone().into())
            .with_safe_default_protocol_versions().unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
        TlsAcceptor::from(Arc::new(server_config))
    }

    async fn handshake_certificate(acceptor: TlsAcceptor, trusted: &[CertificateDer<'static>]) -> Vec<u8> {
        handshake_certificate_for_host(acceptor, trusted, "localhost").await
    }

    async fn handshake_certificate_for_host(acceptor: TlsAcceptor, trusted: &[CertificateDer<'static>], hostname: &str) -> Vec<u8> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let mut roots = rustls::RootCertStore::empty();
        for cert in trusted {
            roots.add(cert.clone()).unwrap();
        }
        let client_config = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions().unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let (client, server) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move { acceptor.accept(server).await.unwrap() });
        let client = tokio_rustls::TlsConnector::from(Arc::new(client_config))
            .connect(rustls_pki_types::ServerName::try_from(hostname.to_string()).unwrap(), client).await.unwrap();
        let served = client.get_ref().1.peer_certificates().unwrap()[0].as_ref().to_vec();
        server.await.unwrap();
        served
    }

    #[tokio::test]
    async fn fallback_certificate_survives_process_restart() {
        const CHILD_DIR: &str = "GRUXI_TEST_PERSISTENT_FALLBACK_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = PathBuf::from(dir);
            let binding = Binding { is_tls: true, ..Binding::new() };
            let resolver = build_unified_cert_resolver_for_sites(&binding, &[], &dir, None).await;
            let pem = std::fs::read(dir.join("cache").join("generated-fallback.pem")).unwrap();
            let trusted = ServingCertificate::from_pem(&pem).unwrap().current_key().unwrap();
            assert_eq!(handshake_certificate(acceptor(resolver), &trusted.cert).await, trusted.cert[0].as_ref());
            return;
        }

        let dir = std::env::temp_dir().join(format!("gruxi-tls-{}", uuid::Uuid::new_v4()));
        let run_child = || {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("tls::http_tls::tests::fallback_certificate_survives_process_restart")
                .env(CHILD_DIR, &dir)
                .output()
                .unwrap();
            assert!(output.status.success(), "child test failed ({}): {}\n{}", output.status, String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        };
        std::fs::create_dir(&dir).unwrap();
        let legacy = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key_path = dir.join("generated-fallback.key.pem");
        // Simulate an interrupted write in the old two-file format.
        std::fs::write(&key_path, legacy.signing_key.serialize_pem()).unwrap();
        run_child();
        let bundle_path = dir.join("cache").join("generated-fallback.pem");
        let initial = std::fs::read(&bundle_path).unwrap();
        run_child();
        assert_eq!(initial, std::fs::read(&bundle_path).unwrap());
        std::fs::write(&bundle_path, "invalid bundle").unwrap();
        run_child();
        assert_ne!(initial, std::fs::read(&bundle_path).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&bundle_path).unwrap().permissions().mode() & 0o077, 0);
        }
        // A complete legacy pair keeps its original identity.
        std::fs::remove_file(bundle_path).unwrap();
        std::fs::write(dir.join("generated-fallback.crt.pem"), legacy.cert.pem()).unwrap();
        let fallback = load_generated_fallback(&dir).unwrap().current_key().unwrap();
        assert_eq!(fallback.cert[0], *legacy.cert.der());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn acme_sites_use_persistent_fallback_without_losing_acme_registration() {
        let dir = std::env::temp_dir().join(format!("gruxi-tls-{}", uuid::Uuid::new_v4()));
        let binding = Binding { is_tls: true, ..Binding::new() };
        let mut site = Site::new();
        site.hostnames = vec!["example.com".into()];
        site.tls_automatic_enabled = true;
        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site))], &dir, None).await;
        assert!(resolver.acme_hosts.contains("example.com"));
        let pem = std::fs::read(dir.join("cache").join("generated-fallback.pem")).unwrap();
        let trusted = ServingCertificate::from_pem(&pem).unwrap().current_key().unwrap();
        assert_eq!(handshake_certificate(acceptor(resolver), &trusted.cert).await, trusted.cert[0].as_ref());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn manual_hostname_coverage_is_checked_independently() {
        let dir = std::env::temp_dir().join(format!("gruxi-tls-sans-{}", uuid::Uuid::new_v4()));
        let binding = Binding { is_tls: true, ..Binding::new() };
        let cert = rcgen::generate_simple_self_signed(vec!["covered.example".into()]).unwrap();
        let mut site = Site::new();
        site.hostnames = vec!["covered.example".into(), "uncovered.example".into()];
        site.tls_cert_content = cert.cert.pem();
        site.tls_key_content = cert.signing_key.serialize_pem();

        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site))], &dir, None).await;
        assert!(resolver.needs_retry);
        assert!(resolver.failed_manual_hosts.contains("uncovered.example"));
        let trusted = [cert.cert.der().clone()];
        assert_eq!(handshake_certificate_for_host(acceptor(resolver), &trusted, "covered.example").await, trusted[0].as_ref());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn acme_certificate_is_served_when_fallback_storage_is_unavailable() {
        let dir = std::env::temp_dir().join(format!("gruxi-tls-blocked-{}", uuid::Uuid::new_v4()));
        std::fs::write(&dir, "").unwrap();
        let binding = Binding { is_tls: true, port: 443, ..Binding::new() };
        let hostname = "managed-no-fallback.example.com";
        let cert = rcgen::generate_simple_self_signed(vec![hostname.into()]).unwrap();
        let mut site = Site::new();
        site.hostnames = vec![hostname.into()];
        site.tls_automatic_enabled = true;
        site.tls_cert_content = cert.cert.pem();
        site.tls_key_content = cert.signing_key.serialize_pem();

        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site))], &dir, None).await;
        assert!(resolver.needs_retry);
        assert!(resolver.generated_fallback.is_none());
        let trusted = [cert.cert.der().clone()];
        assert_eq!(handshake_certificate_for_host(acceptor(resolver), &trusted, hostname).await, trusted[0].as_ref());
        std::fs::remove_file(dir).unwrap();
    }

    #[tokio::test]
    async fn public_listener_can_validate_admin_name_while_serving_its_own_certificate() {
        let dir = std::env::temp_dir().join(format!("gruxi-acme-routing-{}", uuid::Uuid::new_v4()));
        let admin_hostname = "admin.example.com";
        let public_hostname = "www.example.com";
        let admin_cert = rcgen::generate_simple_self_signed(vec![admin_hostname.into()]).unwrap();
        let public_cert = rcgen::generate_simple_self_signed(vec![public_hostname.into(), admin_hostname.into()]).unwrap();

        let mut admin_site = Site::new();
        admin_site.hostnames = vec![admin_hostname.into()];
        admin_site.tls_automatic_enabled = true;
        admin_site.tls_cert_content = admin_cert.cert.pem();
        admin_site.tls_key_content = admin_cert.signing_key.serialize_pem();
        let mut public_site = Site::new();
        public_site.hostnames = vec![public_hostname.into()];
        public_site.tls_cert_content = public_cert.cert.pem();
        public_site.tls_key_content = public_cert.signing_key.serialize_pem();

        let public_binding = Binding { port: 443, is_tls: true, ..Binding::new() };
        let admin_binding = crate::admin_portal::init::get_admin_portal_binding();
        let public = build_unified_cert_resolver_for_sites(&public_binding, &[Arc::new(SiteRuntime::new(public_site))], &dir, None).await;
        let admin = build_unified_cert_resolver_for_sites(&admin_binding, &[Arc::new(SiteRuntime::new(admin_site))], &dir, None).await;

        assert!(public.accepts_acme_challenge_for(admin_hostname));
        assert!(!public.acme_hosts.contains(admin_hostname));
        assert!(admin.accepts_acme_challenge_for(admin_hostname));
        assert!(!admin.accepts_acme_challenge_for(public_hostname));

        let trusted = [public_cert.cert.der().clone(), admin_cert.cert.der().clone()];
        assert_eq!(handshake_certificate_for_host(acceptor(public), &trusted, admin_hostname).await, trusted[0].as_ref());
        assert_eq!(handshake_certificate_for_host(acceptor(admin), &trusted, admin_hostname).await, trusted[1].as_ref());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn automatic_tls_keeps_the_sites_certificate_after_activation_and_restart() {
        const CHILD_DIR: &str = "GRUXI_TEST_AUTOMATIC_TLS_DIR";
        let binding = Binding { is_tls: true, ..Binding::new() };
        let hostname = "retained.example.com";
        let mut site = Site::new();
        site.id = "retained-site".into();
        site.hostnames = vec![hostname.into()];
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = PathBuf::from(dir);
            let trusted = CertificateDer::pem_file_iter(dir.join("trusted.pem")).unwrap()
                .collect::<Result<Vec<_>, _>>().unwrap();
            site.tls_automatic_enabled = true;
            let other_certificate = rcgen::generate_simple_self_signed(vec!["other.example.com".into()]).unwrap();
            let mut other = Site::new();
            other.hostnames = vec!["other.example.com".into()];
            other.tls_cert_content = other_certificate.cert.pem();
            other.tls_key_content = other_certificate.signing_key.serialize_pem();
            let sites = [Arc::new(SiteRuntime::new(other)), Arc::new(SiteRuntime::new(site))];
            let resolver = build_unified_cert_resolver_for_sites(&binding, &sites, &dir, None).await;
            assert_eq!(handshake_certificate_for_host(acceptor(resolver), &trusted, hostname).await, trusted[0].as_ref());
            return;
        }

        let dir = std::env::temp_dir().join(format!("gruxi-auto-tls-{}", uuid::Uuid::new_v4()));
        let certificate = rcgen::generate_simple_self_signed(vec![hostname.into()]).unwrap();
        site.tls_cert_content = certificate.cert.pem();
        site.tls_key_content = certificate.signing_key.serialize_pem();
        let trusted = [certificate.cert.der().clone()];
        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site.clone()))], &dir, None).await;
        assert_eq!(handshake_certificate_for_host(acceptor(resolver), &trusted, hostname).await, trusted[0].as_ref());
        std::fs::write(dir.join("trusted.pem"), &site.tls_cert_content).unwrap();

        site.tls_automatic_enabled = true;
        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site))], &dir, None).await;
        assert_eq!(handshake_certificate_for_host(acceptor(resolver), &trusted, hostname).await, trusted[0].as_ref());

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("tls::http_tls::tests::automatic_tls_keeps_the_sites_certificate_after_activation_and_restart")
            .env(CHILD_DIR, &dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "child test failed ({}): {}\n{}", output.status, String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn admin_certificate_refresh_serves_new_certificate_and_rejects_bad_files() {
        let name = uuid::Uuid::new_v4();
        let unused_dir = std::env::temp_dir().join(format!("gruxi-unused-tls-{}", name));
        let cert_path = std::env::temp_dir().join(format!("gruxi-{}-first-cert.pem", name));
        let key_path = std::env::temp_dir().join(format!("gruxi-{}-first-key.pem", name));
        let new_cert_path = std::env::temp_dir().join(format!("gruxi-{}-second-cert.pem", name));
        let new_key_path = std::env::temp_dir().join(format!("gruxi-{}-second-key.pem", name));
        let first = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let second = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let certs = vec![first.cert.der().clone(), second.cert.der().clone()];
        let binding = Binding { is_admin: true, is_tls: true, ..Binding::new() };
        let mut site = Site::new();
        site.tls_cert_path = cert_path.to_string_lossy().into_owned();
        site.tls_key_path = key_path.to_string_lossy().into_owned();

        std::fs::write(&cert_path, first.cert.pem()).unwrap();
        std::fs::write(&key_path, first.signing_key.serialize_pem()).unwrap();
        let old = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site.clone()))], &unused_dir, None).await;
        let old = acceptor(old);
        assert_eq!(handshake_certificate(old.clone(), &certs).await, certs[0].as_ref());
        assert!(!unused_dir.exists());

        std::fs::write(&new_cert_path, second.cert.pem()).unwrap();
        std::fs::write(&new_key_path, second.signing_key.serialize_pem()).unwrap();
        site.tls_cert_path = new_cert_path.to_string_lossy().into_owned();
        site.tls_key_path = new_key_path.to_string_lossy().into_owned();
        let runtime = Arc::new(SiteRuntime::new(site));
        let updated = build_unified_cert_resolver_for_sites(&binding, &[Arc::clone(&runtime)], &std::env::temp_dir(), None).await;
        std::fs::write(&new_key_path, first.signing_key.serialize_pem()).unwrap();
        let degraded = build_unified_cert_resolver_for_sites(&binding, &[runtime], &unused_dir, Some(&updated)).await;
        assert!(degraded.needs_retry);
        assert_eq!(handshake_certificate(acceptor(degraded), &certs).await, certs[1].as_ref());
        std::fs::remove_file(cert_path).unwrap();
        std::fs::remove_file(key_path).unwrap();
        std::fs::remove_file(new_cert_path).unwrap();
        std::fs::remove_file(new_key_path).unwrap();
    }

    #[tokio::test]
    async fn admin_certificate_validation_rejects_missing_invalid_and_mismatched_keys() {
        let name = uuid::Uuid::new_v4();
        let cert_path = std::env::temp_dir().join(format!("gruxi-{}-cert.pem", name));
        let key_path = std::env::temp_dir().join(format!("gruxi-{}-key.pem", name));
        let first = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let second = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        std::fs::write(&cert_path, first.cert.pem()).unwrap();
        std::fs::write(&key_path, first.signing_key.serialize_pem()).unwrap();
        let mut admin = AdminPortal {
            is_enabled: true,
            domain_name: String::new(),
            tls_automatic_enabled: false,
            tls_certificate_path: Some(cert_path.to_string_lossy().into_owned()),
            tls_key_path: Some(key_path.to_string_lossy().into_owned()),
            allow_unauthenticated_access: false,
        };
        assert!(validate_admin_certificate(&admin).is_ok());
        std::fs::write(&key_path, second.signing_key.serialize_pem()).unwrap();
        assert!(validate_admin_certificate(&admin).is_err());
        std::fs::write(&key_path, "invalid key").unwrap();
        let missing_key = read_certificate_files(&cert_path, &key_path).unwrap_err();
        assert_eq!(missing_key.kind(), io::ErrorKind::InvalidData);
        assert!(missing_key.to_string().contains("No private key found"));
        std::fs::write(&key_path, "-----BEGIN PRIVATE KEY-----\n!\n-----END PRIVATE KEY-----\n").unwrap();
        let malformed_key = read_certificate_files(&cert_path, &key_path).unwrap_err();
        assert_eq!(malformed_key.kind(), io::ErrorKind::InvalidData);
        assert!(malformed_key.to_string().contains("Failed to parse private key"));
        admin.tls_key_path = None;
        assert!(validate_admin_certificate(&admin).is_err());
        admin.tls_certificate_path = None;
        assert!(validate_admin_certificate(&admin).is_ok());
        std::fs::remove_file(cert_path).unwrap();
        std::fs::remove_file(key_path).unwrap();
    }
}
