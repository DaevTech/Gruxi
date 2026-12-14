use crate::runtime::site_manager::{get_site_manager, SiteRuntime};
use crate::file::app_paths::get_app_paths;
use crate::core::database_connection::get_database_connection;
use crate::tls::certificate_cache::{ServingCertificate, cache_path, certified_key, encode_pem, write_atomically};
use crate::tls::shared_acme_manager::{get_acme_certificate, get_acme_resolver_for_host, is_acme_configured, load_acme_certificate};
use crate::{debug, error, warn};
use rustls::crypto::aws_lc_rs;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::io::BufReader;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tls_listener::rustls as tokio_rustls;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::server::ResolvesServerCertUsingSni;
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey as RustlsCertifiedKey;
use tokio_rustls::rustls::{self, ServerConfig as RustlsServerConfig};

use crate::config::binding::{Binding, Protocol};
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
    /// SNI-based resolver for manually configured certificates
    sni_resolver: ResolvesServerCertUsingSni,
    /// Fallback certificate when no SNI match is found
    fallback_cert: Option<std::sync::Arc<RustlsCertifiedKey>>,
    is_public_acme_listener: bool,
    acme_hosts: HashSet<String>,
    cached_acme_certs: HashMap<String, ServingCertificate>,
    retained_site_certs: HashMap<String, Arc<ServingCertificate>>,
}

impl UnifiedCertResolver {
    fn new(binding: &Binding) -> Self {
        Self {
            sni_resolver: ResolvesServerCertUsingSni::new(),
            fallback_cert: None,
            is_public_acme_listener: binding.is_tls && binding.protocol == Protocol::Tcp && binding.port == 443,
            acme_hosts: HashSet::new(),
            cached_acme_certs: HashMap::new(),
            retained_site_certs: HashMap::new(),
        }
    }

    pub fn add_manual_cert(&mut self, hostname: &str, cert: RustlsCertifiedKey) -> Result<(), rustls::Error> {
        self.sni_resolver.add(hostname, cert)
    }

    pub fn set_fallback(&mut self, cert: std::sync::Arc<RustlsCertifiedKey>) {
        self.fallback_cert = Some(cert);
    }

    fn accepts_acme_challenge_for(&self, hostname: &str) -> bool {
        // The public validation listener can answer for managed names on other bindings.
        self.is_public_acme_listener || self.acme_hosts.contains(hostname)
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
                .or_else(|| self.cached_acme_certs.get(domain)?.current_key())
                .or_else(|| self.retained_site_certs.get(domain)?.current_key());
            if cert.is_some() {
                return cert;
            }
        }

        if let Some(cert) = self.sni_resolver.resolve(client_hello) {
            return Some(cert);
        }

        self.fallback_cert.clone()
    }
}

/// Build a unified certificate resolver that handles both ACME and manual certificates.
pub async fn build_unified_cert_resolver(binding: &Binding) -> Result<UnifiedCertResolver, Box<dyn std::error::Error + Send + Sync>> {
    let _build = CERT_BUILD_LOCK.lock().await;
    let sites = get_site_manager().get_sites_for_binding(&binding.id);
    build_unified_cert_resolver_for_sites(binding, &sites, &get_app_paths().certificates_dir).await
}

async fn build_unified_cert_resolver_for_sites(binding: &Binding, sites: &[Arc<SiteRuntime>], certificates_dir: &Path) -> Result<UnifiedCertResolver, Box<dyn std::error::Error + Send + Sync>> {
    debug!("Building unified cert resolver for {}:{}", binding.ip, binding.port);

    let mut resolver = UnifiedCertResolver::new(binding);
    let mut fallback_certificate: Option<std::sync::Arc<RustlsCertifiedKey>> = None;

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

    // Skip sites that are disabled or have ACME enabled - they'll be handled by the ACME resolver
    for runtime in sites.iter().filter(|runtime| runtime.site.is_enabled && !runtime.site.tls_automatic_enabled) {
        let site = &runtime.site;
        if site.tls_cert_path.is_empty() != site.tls_key_path.is_empty() {
            return Err(format!("Site '{}' requires both TLS certificate and key paths", site.id).into());
        }
        if site.tls_cert_path.is_empty() && (site.tls_cert_content.is_empty() != site.tls_key_content.is_empty()) {
            return Err(format!("Site '{}' requires both TLS certificate and key content", site.id).into());
        }
        // Determine SANs for this site
        let mut sans: Vec<String> = site.hostnames.iter().filter(|&h| !h.trim().is_empty() && h != "*").cloned().collect();
        if sans.is_empty() || site.hostnames.iter().any(|name| name == "*") {
            // For wildcard sites or empty hostnames, generate a cert for common local addresses
            if !sans.iter().any(|name| name == "localhost") {
                sans.push("localhost".to_string());
            }

            // Add machine's hostname if available
            if let Ok(hostname) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME"))
                && !hostname.is_empty() && !sans.contains(&hostname) {
                    sans.push(hostname.to_lowercase());
                }
        }

        // Load or generate certificate, if possible
        let mut certificates = None;

        // Try to load from disk first
        if certificates.is_none() {
            let certificates_from_disk = get_certificates_from_disk(site).await;
            certificates = match certificates_from_disk {
                Some(certificates) => Some(certificates),
                None => {
                    // If paths were specified but loading failed, log as error and ignore site
                    // We dont want to fallback to other methods if user explicitly set paths
                    // And also, we dont want to overwrite it with a self signed cert
                    if !site.tls_cert_path.is_empty() && !site.tls_key_path.is_empty() {
                        return Err(format!("Site '{}' failed to load configured TLS certificate and key", site.id).into());
                    }
                    None
                }
            };
        }

        // Secondary, we try to load content from config
        if certificates.is_none() {
            let certificates_from_config = get_certificates_from_config(site);
            certificates = match certificates_from_config {
                Some(certificates) => Some(certificates),
                None => {
                    // If cert content were specified but loading failed, log as error and ignore site
                    // We dont want to fallback to other methods if user explicitly set content of certificates
                    // And also, we dont want to overwrite it with a self signed cert
                    if !site.tls_cert_content.is_empty() && !site.tls_key_content.is_empty() {
                        return Err(format!("Site '{}' failed to load TLS certificate and key content", site.id).into());
                    }
                    None
                }
            };
        }

        // Final attempt is to reuse or create a self-signed certificate.
        if certificates.is_none() {
            let is_admin = binding.is_admin || binding.is_telemetry;
            certificates = Some(load_or_generate_site_certificate(runtime, is_admin, certificates_dir, &sans).await?);
        }

        // Extract cert chain and private key, if any could be found/created
        let (cert_chain, priv_key) = match certificates {
            Some(certs) => certs,
            None => {
                warn!("No valid TLS certificate could be obtained for site '{}' with hostnames {:?}", site.id, site.hostnames);
                continue;
            }
        };
        verify_certificate_hostnames(&cert_chain, site.hostnames.iter().filter(|name| name.as_str() != "*"))
            .map_err(|e| format!("Site '{}': {}", site.id, e))?;

        // Build certified key
        let certified_arc = Arc::new(certified_key(cert_chain, &priv_key)?);
        if site.hostnames.iter().any(|name| name != "*")
            && ServingCertificate::new(Arc::clone(&certified_arc)).is_ok()
        {
            let path = cache_path(&cache_dir, "serving-site", &site.id);
            let pem = encode_pem(&certified_arc.cert, &priv_key);
            match tokio::task::spawn_blocking(move || write_atomically(&path, pem.as_bytes())).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!("Failed to retain TLS certificate for site '{}': {}", site.id, error),
                Err(error) => warn!("TLS certificate cache task failed for site '{}': {}", site.id, error),
            }
        }

        // Set as fallback if this is the first certificate
        if fallback_certificate.is_none() {
            fallback_certificate = Some(certified_arc.clone());
        }

        // Add certificate for each hostname
        for name in site.hostnames.iter().filter(|name| name.as_str() != "*") {
            if name.parse::<std::net::IpAddr>().is_ok() {
                continue;
            }
            match resolver.add_manual_cert(name, certified_arc.as_ref().clone()) {
                Ok(()) => {
                    debug!("Added manual cert for hostname '{}'", name);
                }
                Err(e) => {
                    return Err(format!("Failed to add SNI name '{}' for site '{}': {}", name, site.id, e).into());
                }
            }
        }

    }

    // If no manual certificates were added, use a persistent fallback.
    if fallback_certificate.is_none() {
        let (certs, key, _, _) = load_or_generate_certificate(certificates_dir, "generated-fallback", vec!["localhost".to_string()]).await?;
        let signing_key = aws_lc_rs::sign::any_supported_type(&key).map_err(|e| format!("Unsupported private key type: {}", e))?;
        let certified = RustlsCertifiedKey::new(certs, signing_key);
        let certified_arc = std::sync::Arc::new(certified);

        if fallback_certificate.is_none() {
            fallback_certificate = Some(certified_arc.clone());
        }

        if let Err(e) = resolver.add_manual_cert("localhost", certified_arc.as_ref().clone()) {
            warn!("Failed to add fallback certificate for localhost: {:?}", e);
        }
    }

    // Set fallback certificate
    if let Some(fallback_cert) = fallback_certificate {
        resolver.set_fallback(fallback_cert);
    }

    Ok(resolver)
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
    if let Some((cert_path, key_path, stored_names)) = existing {
        if stored_names == names_json {
            let (certs, key) = read_certificate_files(&dir.join(cert_path), &dir.join(key_path))?;
            let signing_key = aws_lc_rs::sign::any_supported_type(&key).map_err(|e| format!("Invalid generated TLS private key: {}", e))?;
            RustlsCertifiedKey::new(certs.clone(), signing_key).keys_match().map_err(|e| format!("Generated TLS certificate and private key do not match: {}", e))?;
            verify_certificate_hostnames(&certs, names.iter())?;
            return Ok((certs, key));
        }
    }
    let name = format!("generated-{}-{}", if is_admin { "admin" } else { "site" }, uuid::Uuid::new_v4());
    let (certs, key, cert_path, key_path) = load_or_generate_certificate(dir, &name, names.clone()).await?;
    verify_certificate_hostnames(&certs, names.iter())?;
    let cert_name = cert_path.strip_prefix(dir)?.to_string_lossy();
    let key_name = key_path.strip_prefix(dir)?.to_string_lossy();
    if let Err(error) = get_site_manager().record_generated_tls_paths(runtime, &owner, &cert_name, &key_name, &names_json) {
        for path in [&cert_path, &key_path] {
            if let Err(cleanup) = fs::remove_file(path).await {
                warn!("Failed to remove unused generated TLS file '{}': {}", path.display(), cleanup);
            }
        }
        return Err(format!("Failed to store generated certificate paths: {:?}", error).into());
    }
    Ok((certs, key))
}

async fn load_or_generate_certificate(
    dir: &Path,
    name: &str,
    sans: Vec<String>,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>, PathBuf, PathBuf), Box<dyn std::error::Error + Send + Sync>> {
    fs::create_dir_all(dir).await.map_err(|e| format!("Failed to create certificate directory '{}': {}", dir.display(), e))?;
    let cert_path = dir.join(format!("{}.crt.pem", name));
    let key_path = dir.join(format!("{}.key.pem", name));
    let cert_exists = fs::try_exists(&cert_path).await.map_err(|e| format!("Failed to check '{}': {}", cert_path.display(), e))?;
    let key_exists = fs::try_exists(&key_path).await.map_err(|e| format!("Failed to check '{}': {}", key_path.display(), e))?;
    if cert_exists != key_exists {
        return Err(format!("Incomplete generated TLS pair: '{}' and '{}' must both exist or both be absent", cert_path.display(), key_path.display()).into());
    }
    if !cert_exists {
        debug!("Generating self-signed certificate for hostnames: {:?}", sans);
        let generated = rcgen::generate_simple_self_signed(sans).map_err(|e| format!("Failed to generate self-signed certificate: {}", e))?;
        let mut key_options = fs::OpenOptions::new();
        key_options.write(true).create_new(true);
        #[cfg(unix)]
        key_options.mode(0o600);
        let mut key_file = key_options.open(&key_path).await.map_err(|e| format!("Failed to create private key '{}': {}", key_path.display(), e))?;
        key_file.write_all(generated.signing_key.serialize_pem().as_bytes()).await.map_err(|e| format!("Failed to write private key '{}': {}", key_path.display(), e))?;
        key_file.flush().await.map_err(|e| format!("Failed to flush private key '{}': {}", key_path.display(), e))?;
        let mut cert_file = fs::OpenOptions::new().write(true).create_new(true).open(&cert_path).await.map_err(|e| format!("Failed to create certificate '{}': {}", cert_path.display(), e))?;
        cert_file.write_all(generated.cert.pem().as_bytes()).await.map_err(|e| format!("Failed to write certificate '{}': {}", cert_path.display(), e))?;
        cert_file.flush().await.map_err(|e| format!("Failed to flush certificate '{}': {}", cert_path.display(), e))?;
    }

    let read_cert_path = cert_path.clone();
    let read_key_path = key_path.clone();
    let (certs, key) = tokio::task::spawn_blocking(move || read_certificate_files(&read_cert_path, &read_key_path))
        .await.map_err(|e| format!("Generated certificate loader failed: {}", e))??;
    let signing_key = aws_lc_rs::sign::any_supported_type(&key).map_err(|e| format!("Invalid generated TLS private key: {}", e))?;
    RustlsCertifiedKey::new(certs.clone(), signing_key).keys_match().map_err(|e| format!("Generated TLS certificate and private key do not match: {}", e))?;
    Ok((certs, key, cert_path, key_path))
}

fn get_certificates_from_config(site: &Site) -> Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    // Check if fields are filled out
    if site.tls_cert_content.is_empty() || site.tls_key_content.is_empty() {
        return None;
    }

    // Parse from content strings
    let mut cert_cursor = std::io::Cursor::new(site.tls_cert_content.as_bytes());
    let mut key_cursor = std::io::Cursor::new(site.tls_key_content.as_bytes());

    let certs_result: Result<Vec<CertificateDer<'static>>, _> = rustls_pemfile::certs(&mut cert_cursor).collect();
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

    let key_result = rustls_pemfile::private_key(&mut key_cursor);
    let priv_key = match key_result {
        Ok(Some(key)) => key,
        Ok(None) => {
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
        error!("TLS certificate loader failed: {}", error);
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
    read_certificate_files(&resolve_path(&site.tls_cert_path), &resolve_path(&site.tls_key_path))
}

fn read_certificate_files(cert_path: &Path, key_path: &Path) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), String> {
    let cert_file = std::fs::File::open(cert_path)
        .map_err(|e| format!("Failed to open certificate '{}': {}", cert_path.display(), e))?;
    let key_file = std::fs::File::open(key_path)
        .map_err(|e| format!("Failed to open private key '{}': {}", key_path.display(), e))?;
    let mut cert_reader = BufReader::new(cert_file);
    let mut key_reader = BufReader::new(key_file);
    let cert_chain: Vec<_> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("Failed to parse certificate '{}': {}", cert_path.display(), e))?;
    if cert_chain.is_empty() {
        return Err(format!("Certificate file '{}' contains no certificates", cert_path.display()));
    }
    let priv_key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| format!("Failed to parse private key '{}': {}", key_path.display(), e))?
        .ok_or_else(|| format!("No private key found in '{}'", key_path.display()))?;
    Ok((cert_chain, priv_key))
}

/// Build a unified TLS acceptor that handles both ACME and manual certificates.
/// Uses the shared ACME manager if available, ensuring only one ACME client exists globally.
/// Returns the TlsAcceptor only (ACME polling is handled by the shared manager).
pub async fn build_unified_tls_acceptor(binding: &Binding) -> Result<TlsAcceptor, Box<dyn std::error::Error + Send + Sync>> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();

    // Get the shared ACME resolver if available (already initialized during server startup)
    let has_acme = is_acme_configured();

    // Build the unified cert resolver with ACME and manual certs
    let unified_resolver = build_unified_cert_resolver(binding).await?;

    // Build ServerConfig with our unified resolver
    let mut server_config = RustlsServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .map_err(|_| "Protocol versions unavailable")?
        .with_no_client_auth()
        .with_cert_resolver(std::sync::Arc::new(unified_resolver));

    // Enable ALPN for HTTP/2 and HTTP/1.1, and add ACME TLS-ALPN-01 protocol if ACME is enabled
    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    if has_acme {
        // TLS-ALPN-01 protocol identifier for ACME challenges
        server_config.alpn_protocols.push(rustls_acme::acme::ACME_TLS_ALPN_NAME.to_vec());
    }

    let tls_acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));

    Ok(tls_acceptor)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let mut statement = db.prepare("SELECT cert_path FROM generated_tls_certificates WHERE owner LIKE 'site:%'").unwrap();
            assert_eq!(statement.next().unwrap(), sqlite::State::Row);
            let cert_path: String = statement.read(0).unwrap();
            let mut file = BufReader::new(std::fs::File::open(Path::new("certs").join(cert_path)).unwrap());
            let cert = rustls_pemfile::certs(&mut file).next().unwrap().unwrap();
            let mut statement = db.prepare("SELECT id FROM bindings LIMIT 1").unwrap();
            assert_eq!(statement.next().unwrap(), sqlite::State::Row);
            let binding = Binding { id: statement.read(0).unwrap(), is_tls: true, ..Binding::new() };
            let resolver = build_unified_cert_resolver(&binding).await.unwrap();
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
                        let mut file = BufReader::new(std::fs::File::open(Path::new("certs").join(path)).unwrap());
                        let cert = rustls_pemfile::certs(&mut file).next().unwrap().unwrap();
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

        async fn wait_for_manual(cert: CertificateDer<'static>, ports: &[u16]) {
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
                            let stream = connector.connect(rustls_pki_types::ServerName::try_from("b.example").unwrap(), stream).await.ok()?;
                            Some(stream.get_ref().1.peer_certificates()?.first()?.as_ref() == cert.as_ref())
                        }.await.unwrap_or(false);
                        matched &= result;
                    }
                    if matched {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            }).await.expect("Manual certificate was not served on all bindings");
        }

        let manual = rcgen::generate_simple_self_signed(vec!["b.example".into()]).unwrap();
        let cert_path = std::env::current_dir().unwrap().join("certs").join("manual.crt.pem");
        let key_path = std::env::current_dir().unwrap().join("certs").join("manual.key.pem");
        std::fs::write(&cert_path, manual.cert.pem()).unwrap();
        std::fs::write(&key_path, manual.signing_key.serialize_pem()).unwrap();
        site.tls_cert_path = cert_path.to_string_lossy().into_owned();
        site.tls_key_path = key_path.to_string_lossy().into_owned();
        manager.update_site(site.clone()).unwrap();
        wait_for_manual(manual.cert.der().clone(), &ports).await;
        std::fs::write(&key_path, "invalid key").unwrap();
        site.is_default = false;
        manager.update_site(site.clone()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        wait_for_manual(manual.cert.der().clone(), &ports).await;
        let replacement = rcgen::generate_simple_self_signed(vec!["b.example".into()]).unwrap();
        std::fs::write(&cert_path, replacement.cert.pem()).unwrap();
        std::fs::write(&key_path, replacement.signing_key.serialize_pem()).unwrap();
        wait_for_manual(replacement.cert.der().clone(), &ports).await;

        site.tls_cert_path.clear();
        site.tls_key_path.clear();
        manager.update_site(site.clone()).unwrap();
        assert_eq!(third, wait_for_certificate(&site.id, &["b.example"], &ports).await);
        for runtime in listeners {
            runtime.stop_binding_token.cancel();
        }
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
    async fn generated_certificates_are_reused_and_isolated() {
        let dir = std::env::temp_dir().join(format!("gruxi-tls-{}", uuid::Uuid::new_v4()));
        let admin = "generated-admin";
        let site = "generated-site-a";
        let other_site = "generated-site-b";
        let (first, _, cert_path, key_path) = load_or_generate_certificate(&dir, &site, vec!["localhost".into()]).await.unwrap();
        let (reused, _, reused_cert, reused_key) = load_or_generate_certificate(&dir, &site, vec!["localhost".into()]).await.unwrap();
        assert_eq!(first, reused);
        assert_eq!((&cert_path, &key_path), (&reused_cert, &reused_key));
        let (other, _, other_cert, other_key) = load_or_generate_certificate(&dir, &other_site, vec!["localhost".into()]).await.unwrap();
        let (admin_cert, _, admin_path, admin_key) = load_or_generate_certificate(&dir, &admin, vec!["localhost".into()]).await.unwrap();
        let (telemetry_cert, _, _, _) = load_or_generate_certificate(&dir, admin, vec!["localhost".into()]).await.unwrap();
        assert_ne!(first, other);
        assert_ne!(first, admin_cert);
        assert_eq!(admin_cert, telemetry_cert);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o077, 0);
        }
        for path in [cert_path, key_path, other_cert, other_key, admin_path, admin_key] {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn fallback_certificate_survives_process_restart() {
        const CHILD_DIR: &str = "GRUXI_TEST_PERSISTENT_FALLBACK_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = PathBuf::from(dir);
            let binding = Binding { is_tls: true, ..Binding::new() };
            let resolver = build_unified_cert_resolver_for_sites(&binding, &[], &dir).await.unwrap();
            let (trusted, _) = read_certificate_files(&dir.join("generated-fallback.crt.pem"), &dir.join("generated-fallback.key.pem")).unwrap();
            assert_eq!(handshake_certificate(acceptor(resolver), &trusted).await, trusted[0].as_ref());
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
        run_child();
        let cert_path = dir.join("generated-fallback.crt.pem");
        let key_path = dir.join("generated-fallback.key.pem");
        let cert = std::fs::read(&cert_path).unwrap();
        let key = std::fs::read(&key_path).unwrap();
        run_child();
        assert_eq!(cert, std::fs::read(&cert_path).unwrap());
        assert_eq!(key, std::fs::read(&key_path).unwrap());
        std::fs::remove_file(cert_path).unwrap();
        std::fs::remove_file(key_path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn generated_certificate_errors_do_not_replace_existing_files() {
        let dir = std::env::temp_dir().join(format!("gruxi-tls-{}", uuid::Uuid::new_v4()));
        let (_, _, cert_path, key_path) = load_or_generate_certificate(&dir, "generated-test", vec!["localhost".into()]).await.unwrap();
        assert!(load_or_generate_certificate(&cert_path, "generated-test", vec!["localhost".into()]).await.is_err());
        let cert = std::fs::read(&cert_path).unwrap();
        std::fs::remove_file(&key_path).unwrap();
        assert!(load_or_generate_certificate(&dir, "generated-test", vec!["localhost".into()]).await.is_err());
        assert_eq!(std::fs::read(&cert_path).unwrap(), cert);
        let other = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        std::fs::write(&key_path, other.signing_key.serialize_pem()).unwrap();
        assert!(load_or_generate_certificate(&dir, "generated-test", vec!["localhost".into()]).await.is_err());
        assert_eq!(std::fs::read(&cert_path).unwrap(), cert);
        std::fs::write(&key_path, "invalid key").unwrap();
        assert!(load_or_generate_certificate(&dir, "generated-test", vec!["localhost".into()]).await.is_err());
        assert_eq!(std::fs::read(&key_path).unwrap(), b"invalid key");
        std::fs::remove_file(cert_path).unwrap();
        std::fs::remove_file(key_path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn acme_sites_use_persistent_fallback_without_losing_acme_registration() {
        let dir = std::env::temp_dir().join(format!("gruxi-tls-{}", uuid::Uuid::new_v4()));
        let binding = Binding { is_tls: true, ..Binding::new() };
        let mut site = Site::new();
        site.hostnames = vec!["example.com".into()];
        site.tls_automatic_enabled = true;
        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site))], &dir).await.unwrap();
        assert!(resolver.acme_hosts.contains("example.com"));
        let cert_path = dir.join("generated-fallback.crt.pem");
        let key_path = dir.join("generated-fallback.key.pem");
        let (trusted, _) = read_certificate_files(&cert_path, &key_path).unwrap();
        assert_eq!(handshake_certificate(acceptor(resolver), &trusted).await, trusted[0].as_ref());
        std::fs::remove_file(cert_path).unwrap();
        std::fs::remove_file(key_path).unwrap();
        std::fs::remove_dir(dir).unwrap();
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
        let public = build_unified_cert_resolver_for_sites(&public_binding, &[Arc::new(SiteRuntime::new(public_site))], &dir).await.unwrap();
        let admin = build_unified_cert_resolver_for_sites(&admin_binding, &[Arc::new(SiteRuntime::new(admin_site))], &dir).await.unwrap();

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
            let trusted = rustls_pemfile::certs(&mut BufReader::new(std::fs::File::open(dir.join("trusted.pem")).unwrap()))
                .collect::<Result<Vec<_>, _>>().unwrap();
            site.tls_automatic_enabled = true;
            let other_certificate = rcgen::generate_simple_self_signed(vec!["other.example.com".into()]).unwrap();
            let mut other = Site::new();
            other.hostnames = vec!["other.example.com".into()];
            other.tls_cert_content = other_certificate.cert.pem();
            other.tls_key_content = other_certificate.signing_key.serialize_pem();
            let sites = [Arc::new(SiteRuntime::new(other)), Arc::new(SiteRuntime::new(site))];
            let resolver = build_unified_cert_resolver_for_sites(&binding, &sites, &dir).await.unwrap();
            assert_eq!(handshake_certificate_for_host(acceptor(resolver), &trusted, hostname).await, trusted[0].as_ref());
            return;
        }

        let dir = std::env::temp_dir().join(format!("gruxi-auto-tls-{}", uuid::Uuid::new_v4()));
        let certificate = rcgen::generate_simple_self_signed(vec![hostname.into()]).unwrap();
        site.tls_cert_content = certificate.cert.pem();
        site.tls_key_content = certificate.signing_key.serialize_pem();
        let trusted = [certificate.cert.der().clone()];
        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site.clone()))], &dir).await.unwrap();
        assert_eq!(handshake_certificate_for_host(acceptor(resolver), &trusted, hostname).await, trusted[0].as_ref());
        std::fs::write(dir.join("trusted.pem"), &site.tls_cert_content).unwrap();

        site.tls_automatic_enabled = true;
        let resolver = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site))], &dir).await.unwrap();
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
        let old = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site.clone()))], &unused_dir).await.unwrap();
        let old = acceptor(old);
        assert_eq!(handshake_certificate(old.clone(), &certs).await, certs[0].as_ref());
        assert!(!unused_dir.exists());

        std::fs::write(&new_cert_path, second.cert.pem()).unwrap();
        std::fs::write(&new_key_path, second.signing_key.serialize_pem()).unwrap();
        site.tls_cert_path = new_cert_path.to_string_lossy().into_owned();
        site.tls_key_path = new_key_path.to_string_lossy().into_owned();
        let runtime = Arc::new(SiteRuntime::new(site));
        let updated = build_unified_cert_resolver_for_sites(&binding, &[Arc::clone(&runtime)], &std::env::temp_dir()).await.unwrap();
        let updated = acceptor(updated);
        assert_eq!(handshake_certificate(updated.clone(), &certs).await, certs[1].as_ref());

        std::fs::write(&new_key_path, first.signing_key.serialize_pem()).unwrap();
        assert!(build_unified_cert_resolver_for_sites(&binding, &[Arc::clone(&runtime)], &std::env::temp_dir()).await.is_err());
        let non_admin = Binding { is_tls: true, ..Binding::new() };
        assert!(build_unified_cert_resolver_for_sites(&non_admin, &[runtime], &std::env::temp_dir()).await.is_err());
        assert_eq!(handshake_certificate(updated, &certs).await, certs[1].as_ref());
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
        assert!(validate_admin_certificate(&admin).is_err());
        admin.tls_key_path = None;
        assert!(validate_admin_certificate(&admin).is_err());
        admin.tls_certificate_path = None;
        assert!(validate_admin_certificate(&admin).is_ok());
        std::fs::remove_file(cert_path).unwrap();
        std::fs::remove_file(key_path).unwrap();
    }
}
