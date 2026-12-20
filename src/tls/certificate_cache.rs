use jiff::Timestamp;
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::{Error as PemError, PemObject};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug)]
pub(super) struct ServingCertificate {
    key: Arc<CertifiedKey>,
    not_before: i64,
    not_after: i64,
}

impl ServingCertificate {
    pub(super) fn new(key: Arc<CertifiedKey>) -> Result<Self, String> {
        let mut not_before = i64::MIN;
        let mut not_after = i64::MAX;
        for der in &key.cert {
            let (_, cert) = x509_parser::parse_x509_certificate(der).map_err(|error| error.to_string())?;
            not_before = not_before.max(cert.validity().not_before.timestamp());
            not_after = not_after.min(cert.validity().not_after.timestamp());
        }
        let certificate = Self { key, not_before, not_after };
        certificate.current_key().ok_or("Certificate is outside its validity period")?;
        Ok(certificate)
    }

    pub(super) fn from_pem(pem: &[u8]) -> Result<Self, String> {
        let certs = CertificateDer::pem_slice_iter(pem).collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
        let key = PrivateKeyDer::from_pem_slice(pem).map_err(|error| match error {
            PemError::NoItemsFound => "Missing private key".to_string(),
            error => error.to_string(),
        })?;
        Self::new(Arc::new(certified_key(certs, &key)?))
    }

    pub(super) fn for_hostname(&self, hostname: &str) -> Option<Arc<CertifiedKey>> {
        let key = self.current_key()?;
        let certificate = rustls::server::ParsedCertificate::try_from(key.cert.first()?).ok()?;
        let name = rustls_pki_types::ServerName::try_from(hostname).ok()?;
        rustls::client::verify_server_name(&certificate, &name).ok()?;
        Some(key)
    }

    pub(super) fn current_key(&self) -> Option<Arc<CertifiedKey>> {
        let now = Timestamp::now().as_second();
        (self.not_before <= now && now <= self.not_after).then(|| Arc::clone(&self.key))
    }

    pub(super) fn expires_at(&self) -> i64 {
        self.not_after
    }
}

pub(super) fn certified_key(certs: Vec<CertificateDer<'static>>, key: &PrivateKeyDer<'_>) -> Result<CertifiedKey, String> {
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(key).map_err(|error| format!("Unsupported private key type: {}", error))?;
    let certified = CertifiedKey::new(certs, signing_key);
    certified.keys_match().map_err(|error| format!("TLS certificate and key do not match: {}", error))?;
    Ok(certified)
}

pub(super) fn encode_pem(certs: &[CertificateDer<'static>], key: &PrivateKeyDer<'_>) -> String {
    let key_tag = match key {
        PrivateKeyDer::Pkcs1(_) => "RSA PRIVATE KEY",
        PrivateKeyDer::Sec1(_) => "EC PRIVATE KEY",
        PrivateKeyDer::Pkcs8(_) => "PRIVATE KEY",
        _ => unreachable!("Unsupported private key encoding"),
    };
    let mut bundle = pem::encode(&pem::Pem::new(key_tag, key.secret_der()));
    for cert in certs {
        bundle.push_str(&pem::encode(&pem::Pem::new("CERTIFICATE", cert.as_ref())));
    }
    bundle
}

pub(super) fn cache_path(dir: &Path, prefix: &str, id: &str) -> PathBuf {
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, id.as_bytes());
    let hash: String = hash.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    dir.join(format!("{prefix}-{hash}.pem"))
}

pub(crate) fn prepare_cache_directory(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let parent = dir.parent().expect("certificate cache directory has a parent");
        std::fs::create_dir_all(parent)?;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(dir) {
            Ok(()) => sync_certificate_directory(parent)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = std::fs::symlink_metadata(dir)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("TLS cache path must be a directory"));
        }
        if metadata.permissions().mode() & 0o7777 != 0o700 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }

        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "generated-fallback.pem"
                || ["cached_account_", "cached_cert_", "serving-acme-", "serving-site-", "pending-"].into_iter().any(|prefix| name.starts_with(prefix))
            {
                let path = entry.path();
                let metadata = std::fs::symlink_metadata(&path)?;
                if !metadata.is_file() {
                    return Err(io::Error::other(format!("TLS cache entry '{}' must be a regular file", path.display())));
                }
                if metadata.permissions().mode() & 0o7777 != 0o600 {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                }
            }
        }
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)?;

    Ok(())
}

pub(super) fn sync_certificate_directory(_dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(_dir)?.sync_all()?;
    Ok(())
}

pub(super) fn write_atomically(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().expect("certificate cache path has a parent");
    if std::fs::read(path).is_ok_and(|existing| existing == data) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let temporary = dir.join(format!("pending-{}.pem", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = file.write_all(data).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}
