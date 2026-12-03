use crate::runtime::site_manager::{get_site_manager, SiteRuntime};
use crate::file::app_paths::get_app_paths;
use crate::tls::shared_acme_manager::{get_acme_resolver_for_host, is_acme_configured};
use crate::{debug, error, warn};
use rustls::crypto::aws_lc_rs;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::io::BufReader;
use std::collections::HashSet;
use std::path::Path;
use tls_listener::rustls as tokio_rustls;
use tokio::fs;
use tokio::io::AsyncWriteExt;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::server::ResolvesServerCertUsingSni;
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
    RustlsCertifiedKey::new(certs, signing_key).keys_match().map_err(|e| format!("Admin TLS certificate and private key do not match: {}", e))
}

// Persist generated cert/key to disk and update configuration for a specific site
pub async fn persist_generated_tls_for_site(site: &Arc<SiteRuntime>, cert_pem: &str, key_pem: &str, is_admin: bool) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
    // Ensure target directory exists with appropriate permissions
    let app_paths = get_app_paths();
    let dir = app_paths.certificates_dir.display().to_string();
    fs::create_dir_all(&dir).await.map_err(|e| format!("Failed to create certs directory '{}': {}", dir, e))?;

    // Generate a unique ID for this cert
    let unique_id = uuid::Uuid::new_v4();

    let cert_path = format!("{}/{}.crt.pem", dir, unique_id);
    let key_path = format!("{}/{}.key.pem", dir, unique_id);

    // Write files atomically: write to temp then rename
    let cert_tmp = format!("{}.tmp", &cert_path);
    let key_tmp = format!("{}.tmp", &key_path);

    {
        let mut f = fs::File::create(&cert_tmp).await.map_err(|e| format!("Failed to create temp cert file '{}': {}", cert_tmp, e))?;
        f.write_all(cert_pem.as_bytes()).await.map_err(|e| format!("Failed to write cert data to '{}': {}", cert_tmp, e))?;
        f.flush().await.map_err(|e| format!("Failed to flush cert file '{}': {}", cert_tmp, e))?;
    }
    fs::rename(&cert_tmp, &cert_path)
        .await
        .map_err(|e| format!("Failed to rename temp cert file '{}' to '{}': {}", cert_tmp, cert_path, e))?;

    {
        let mut f = fs::File::create(&key_tmp).await.map_err(|e| format!("Failed to create temp key file '{}': {}", key_tmp, e))?;
        f.write_all(key_pem.as_bytes()).await.map_err(|e| format!("Failed to write key data to '{}': {}", key_tmp, e))?;
        f.flush().await.map_err(|e| format!("Failed to flush key file '{}': {}", key_tmp, e))?;
    }
    fs::rename(&key_tmp, &key_path)
        .await
        .map_err(|e| format!("Failed to rename temp key file '{}' to '{}': {}", key_tmp, key_path, e))?;

    get_site_manager().record_generated_tls_paths(site, is_admin, &cert_path, &key_path).map_err(|error| format!("Failed to store generated certificate paths: {:?}", error))?;
    Ok((cert_path, key_path))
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
    acme_hosts: HashSet<String>,
}

impl UnifiedCertResolver {
    pub fn new() -> Self {
        Self {
            sni_resolver: ResolvesServerCertUsingSni::new(),
            fallback_cert: None,
            acme_hosts: HashSet::new(),
        }
    }

    pub fn add_manual_cert(&mut self, hostname: &str, cert: RustlsCertifiedKey) -> Result<(), rustls::Error> {
        self.sni_resolver.add(hostname, cert)
    }

    pub fn set_fallback(&mut self, cert: std::sync::Arc<RustlsCertifiedKey>) {
        self.fallback_cert = Some(cert);
    }
}

impl ResolvesServerCert for UnifiedCertResolver {
    fn resolve(&self, client_hello: ClientHello) -> Option<std::sync::Arc<RustlsCertifiedKey>> {
        let is_acme_challenge = rustls_acme::is_tls_alpn_challenge(&client_hello);
        let sni_name = client_hello.server_name().map(|s| s.to_lowercase());

        if let Some(ref domain) = sni_name {
            if self.acme_hosts.contains(domain) && let Some(acme_resolver) = get_acme_resolver_for_host(domain) {
                // Challenges are answered by the host's own resolver; otherwise serve its certificate if it has one.
                if let Some(cert) = acme_resolver.resolve(client_hello) {
                    return Some(cert);
                }
                if is_acme_challenge {
                    return None;
                }
                return self.fallback_cert.clone();
            }
        }

        if is_acme_challenge {
            return None;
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
    build_unified_cert_resolver_for_sites(binding, &sites).await
}

async fn build_unified_cert_resolver_for_sites(binding: &Binding, sites: &[Arc<SiteRuntime>]) -> Result<UnifiedCertResolver, Box<dyn std::error::Error + Send + Sync>> {
    debug!("Building unified cert resolver for {}:{}", binding.ip, binding.port);

    let mut resolver = UnifiedCertResolver::new();
    let mut fallback_certificate: Option<std::sync::Arc<RustlsCertifiedKey>> = None;

    // Get sites for this binding
    for runtime in sites.iter().filter(|runtime| runtime.site.is_enabled && runtime.site.tls_automatic_enabled) {
        resolver.acme_hosts.extend(runtime.site.hostnames.iter().map(|hostname| hostname.trim().to_lowercase()));
    }

    // Skip sites that are disabled or have ACME enabled - they'll be handled by the ACME resolver
    for runtime in sites.iter().filter(|runtime| runtime.site.is_enabled && !runtime.site.tls_automatic_enabled) {
        let site = &runtime.site;
        if (binding.is_admin || binding.is_telemetry) && (site.tls_cert_path.is_empty() != site.tls_key_path.is_empty()) {
            return Err(format!("Both TLS certificate and key paths are required for binding {}", binding.id).into());
        }
        // Determine SANs for this site
        let mut sans: Vec<String> = site.hostnames.iter().filter(|&h| !h.trim().is_empty() && h != "*").cloned().collect();
        let has_wildcard = site.hostnames.contains(&"*".to_string());

        if sans.is_empty() || has_wildcard {
            // For wildcard sites or empty hostnames, generate a cert for common local addresses
            sans.clear();
            sans.push("localhost".to_string());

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
                        if binding.is_admin || binding.is_telemetry {
                            return Err(format!("Failed to load configured TLS certificate for binding {}", binding.id).into());
                        }
                        error!(
                            "Site: '{}' with hostnames '{:?}' Failed to load TLS certificates from disk paths - Administrator is needed to fix this issue",
                            site.id, site.hostnames
                        );
                        continue;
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
                        error!(
                            "Site: '{}' with hostnames '{:?}' Failed to load TLS certificates from content fields - Administrator is needed to fix this issue",
                            site.id, site.hostnames
                        );
                        continue;
                    }
                    None
                }
            };
        }

        // Final attempt is to create self-signed certificates
        if certificates.is_none() {
            let generated_certs = generate_self_signed_certificate_and_persist(runtime, sans.clone(), binding.is_admin || binding.is_telemetry).await;
            if let Some(certs) = generated_certs {
                debug!("Generated self-signed certificate, because of missing certificates, for site '{}' with hostnames: {:?}", site.id, sans);
                certificates = Some(certs);
            }
        }

        // Extract cert chain and private key, if any could be found/created
        let (cert_chain, priv_key) = match certificates {
            Some(certs) => certs,
            None => {
                warn!("No valid TLS certificate could be obtained for site '{}' with hostnames {:?}", site.id, site.hostnames);
                continue;
            }
        };

        // Build certified key
        let signing_key = aws_lc_rs::sign::any_supported_type(&priv_key).map_err(|e| format!("Unsupported private key type: {}", e))?;
        let certified = RustlsCertifiedKey::new(cert_chain, signing_key);
        if binding.is_admin || binding.is_telemetry {
            certified.keys_match().map_err(|e| format!("TLS certificate and key do not match: {}", e))?;
        }
        let certified_arc = std::sync::Arc::new(certified);

        // Set as fallback if this is the first certificate
        if fallback_certificate.is_none() {
            fallback_certificate = Some(certified_arc.clone());
        }

        // Add certificate for each hostname
        for name in &sans {
            match resolver.add_manual_cert(name, certified_arc.as_ref().clone()) {
                Ok(()) => {
                    debug!("Added manual cert for hostname '{}'", name);
                }
                Err(e) => {
                    debug!("Failed to add SNI name '{}': {:?}", name, e);
                }
            }
        }

        // For wildcard sites, add localhost
        if has_wildcard
            && !sans.contains(&"localhost".to_string()) {
                if let Err(e) = resolver.add_manual_cert("localhost", certified_arc.as_ref().clone()) {
                    debug!("Failed to add localhost for wildcard site: {:?}", e);
                } else {
                }
            }
    }

    // If no manual certs were added but we have ACME domains, that's fine
    // If no certs at all, generate a fallback
    if fallback_certificate.is_none() {
        // Generate a fallback self-signed cert
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).map_err(|e| format!("Failed to generate fallback self-signed cert: {}", e))?;
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivateKeyDer::try_from(signing_key.serialize_der()).map_err(|e| format!("Invalid key DER: {}", e))?;
        let signing_key = aws_lc_rs::sign::any_supported_type(&key_der).map_err(|e| format!("Unsupported private key type: {}", e))?;
        let certified = RustlsCertifiedKey::new(vec![cert_der], signing_key);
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

fn generate_self_signed_certificate(sans: Vec<String>) -> Option<(Vec<CertificateDer<'static>>, String, PrivateKeyDer<'static>, String)> {
    // Generate self-signed certificate
    debug!("Generating self-signed certificate for site with hostnames: {:?}", sans);
    let gen_key_result = rcgen::generate_simple_self_signed(sans);
    let gen_key = match gen_key_result {
        Ok(k) => k,
        Err(e) => {
            warn!("Failed to generate self-signed cert: {}", e);
            return None;
        }
    };
    let cert = gen_key.cert;
    let signing_key = gen_key.signing_key;

    let cert_pem = cert.pem();
    let key_pem = signing_key.serialize_pem();

    let mut cert_cursor = std::io::Cursor::new(cert_pem.as_bytes());
    let mut key_cursor = std::io::Cursor::new(key_pem.as_bytes());

    let certs_result: Result<Vec<CertificateDer<'static>>, _> = rustls_pemfile::certs(&mut cert_cursor).collect();
    let cert_chain = match certs_result {
        Ok(certs) => certs,
        Err(e) => {
            warn!("Failed to parse generated TLS cert PEM content: {}", e);
            return None;
        }
    };

    let key_result = rustls_pemfile::private_key(&mut key_cursor);
    let priv_key = match key_result {
        Ok(Some(key)) => key,
        Ok(None) => {
            warn!("No private key found in generated PEM content");
            return None;
        }
        Err(e) => {
            warn!("Failed to parse generated TLS key PEM content: {}", e);
            return None;
        }
    };

    Some((cert_chain, cert_pem, priv_key, key_pem))
}

async fn generate_self_signed_certificate_and_persist(site: &Arc<SiteRuntime>, sans: Vec<String>, is_admin: bool) -> Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let (cert_chain, cert_pem, priv_key, key_pem) = match generate_self_signed_certificate(sans) {
        Some(certs) => certs,
        None => {
            return None;
        }
    };

    // Persist generated cert/key to disk
    match persist_generated_tls_for_site(site, &cert_pem, &key_pem, is_admin).await {
        Ok(cert_paths) => {
            debug!("Successfully persisted generated certificate to: {:?}", cert_paths);
        }
        Err(e) => {
            warn!("Failed to persist generated certificate (will continue with in-memory cert): {}", e);
        }
    }

    Some((cert_chain, priv_key))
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
    let cert_file = std::fs::File::open(resolve_path(&site.tls_cert_path))
        .map_err(|e| format!("Failed to open certificate '{}': {}", site.tls_cert_path, e))?;
    let key_file = std::fs::File::open(resolve_path(&site.tls_key_path))
        .map_err(|e| format!("Failed to open private key '{}': {}", site.tls_key_path, e))?;
    let mut cert_reader = BufReader::new(cert_file);
    let mut key_reader = BufReader::new(key_file);
    let cert_chain: Vec<_> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("Failed to parse certificate '{}': {}", site.tls_cert_path, e))?;
    if cert_chain.is_empty() {
        return Err(format!("Certificate file '{}' contains no certificates", site.tls_cert_path));
    }
    let priv_key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| format!("Failed to parse private key '{}': {}", site.tls_key_path, e))?
        .ok_or_else(|| format!("No private key found in '{}'", site.tls_key_path))?;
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
        server_config.alpn_protocols.push(b"acme-tls/1".to_vec());
    }

    let tls_acceptor = TlsAcceptor::from(std::sync::Arc::new(server_config));

    Ok(tls_acceptor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acceptor(resolver: UnifiedCertResolver) -> TlsAcceptor {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let server_config = RustlsServerConfig::builder_with_provider(provider.clone().into())
            .with_safe_default_protocol_versions().unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver));
        TlsAcceptor::from(Arc::new(server_config))
    }

    async fn handshake_certificate(acceptor: TlsAcceptor, trusted: &[CertificateDer<'static>]) -> Vec<u8> {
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
            .connect(rustls_pki_types::ServerName::try_from("localhost").unwrap(), client).await.unwrap();
        let served = client.get_ref().1.peer_certificates().unwrap()[0].as_ref().to_vec();
        server.await.unwrap();
        served
    }

    #[tokio::test]
    async fn admin_certificate_refresh_serves_new_certificate_and_rejects_bad_files() {
        let name = uuid::Uuid::new_v4();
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
        let old = build_unified_cert_resolver_for_sites(&binding, &[Arc::new(SiteRuntime::new(site.clone()))]).await.unwrap();
        let old = acceptor(old);
        assert_eq!(handshake_certificate(old.clone(), &certs).await, certs[0].as_ref());

        std::fs::write(&new_cert_path, second.cert.pem()).unwrap();
        std::fs::write(&new_key_path, second.signing_key.serialize_pem()).unwrap();
        site.tls_cert_path = new_cert_path.to_string_lossy().into_owned();
        site.tls_key_path = new_key_path.to_string_lossy().into_owned();
        let runtime = Arc::new(SiteRuntime::new(site));
        let updated = build_unified_cert_resolver_for_sites(&binding, &[Arc::clone(&runtime)]).await.unwrap();
        let updated = acceptor(updated);
        assert_eq!(handshake_certificate(updated.clone(), &certs).await, certs[1].as_ref());

        std::fs::write(&new_key_path, first.signing_key.serialize_pem()).unwrap();
        assert!(build_unified_cert_resolver_for_sites(&binding, &[runtime]).await.is_err());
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
