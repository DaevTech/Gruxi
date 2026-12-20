use crate::warn;
use rustls::{
    ClientConfig, RootCertStore,
    crypto::{CryptoProvider, aws_lc_rs},
};

pub fn tls_config() -> ClientConfig {
    let _ = aws_lc_rs::default_provider().install_default();

    let mut roots = RootCertStore::empty();

    let native_certs_result = rustls_native_certs::load_native_certs();
    for err in &native_certs_result.errors {
        warn!("Failed to load native certificate: {}", err);
    }
    for cert in native_certs_result.certs {
        if let Err(e) = roots.add(cert) {
            warn!("Failed to add native cert to root store: {}", e);
        }
    }

    // Extend with webpki-roots
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let provider = CryptoProvider::get_default().expect("TLS crypto provider is installed");
    ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("TLS crypto provider supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}
