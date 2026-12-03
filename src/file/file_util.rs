use std::borrow::Cow;

use crate::{file::normalized_path::NormalizedPath, trace};

/// Check that the path is secure, by these tests:
/// - The path starts with the base path, to prevent directory traversal attacks
/// - The path does not contain any of the blocked file patterns
/// - Returns true if the path is secure, false otherwise
///
/// Used primarily by static file processors, to ensure that files being served are safe
/// Expected that both base_path and test_path are normalized paths without junk!
pub async fn check_path_secure(base_path: &str, test_path: &NormalizedPath, blocked_file_patterns: &[String]) -> bool {
    let full_path = test_path.get_full_path();
    let inside_root = full_path.strip_prefix(base_path).is_some_and(|suffix| base_path.ends_with('/') || suffix.starts_with('/'));
    if !inside_root {
        trace!(
            "Path is blocked in static file processor, as it does not start with the web root: '{}' file: '{}'",
            base_path, full_path
        );
        return false;
    }

    let path = test_path.get_path();
    let ascii = path.is_ascii();
    let path = if ascii { Cow::Borrowed(path) } else { Cow::Owned(path.to_lowercase()) };
    let has_ascii_uppercase = ascii && path.bytes().any(|byte| byte.is_ascii_uppercase());
    for pattern in blocked_file_patterns {
        let pattern = if pattern.is_ascii() && !pattern.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Borrowed(pattern.as_str())
        } else {
            Cow::Owned(pattern.to_lowercase())
        };
        let matches = if has_ascii_uppercase && !pattern.is_empty() {
            path.as_bytes().windows(pattern.len()).any(|part| part.eq_ignore_ascii_case(pattern.as_bytes()))
        } else {
            path.contains(pattern.as_ref())
        };
        if matches {
            trace!("Path is blocked in static file processor due to blocked file pattern: {} file: {}", pattern, test_path.get_full_path());
            return false;
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use crate::runtime::configuration_manager::get_configuration_manager;

use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn test_check_path_secure_blocked_extensions_matching() {
        let core_config = get_configuration_manager().get_core().load();
        let blocked_file_patterns = &core_config.server_settings.blocked_file_patterns;

        assert!(check_path_secure("/var/www", &NormalizedPath::new("/var/www", "index.html", true).unwrap(), blocked_file_patterns).await);
        assert!(check_path_secure("/var/www", &NormalizedPath::new("/var/www", "styles.css", true).unwrap(), blocked_file_patterns).await);
        assert!(check_path_secure("/var/www", &NormalizedPath::new("/var/www/mysubdir", "styles.css", true).unwrap(), blocked_file_patterns).await);

        let mixed_case = NormalizedPath::new("/var/www", "Example.CoNf", true).unwrap();
        assert!(!check_path_secure("/var/www", &mixed_case, &[".CONF".to_string()]).await);

        assert!(!check_path_secure("/var/www", &NormalizedPath::new("/var/www", "index.php", true).unwrap(), blocked_file_patterns).await);
        assert!(!check_path_secure("/var/www", &NormalizedPath::new("/var", "index.html", true).unwrap(), blocked_file_patterns).await);
        assert!(!check_path_secure("/var/www/html", &NormalizedPath::new("/var/www", "index.php", true).unwrap(), blocked_file_patterns).await);
        assert!(!check_path_secure("/var/www/html", &NormalizedPath::new("/", "index.php", true).unwrap(), blocked_file_patterns).await);
        assert!(!check_path_secure("/var/www/html", &NormalizedPath::new("/", "etc/passwd", true).unwrap(), blocked_file_patterns).await);
        assert!(!check_path_secure("/var/www", &NormalizedPath::new("/var/www", "index.key", true).unwrap(), blocked_file_patterns).await);
        assert!(!check_path_secure("/var/www", &NormalizedPath::new("/var/www", "index.pem", true).unwrap(), blocked_file_patterns).await);
        assert!(!check_path_secure("/var/www", &NormalizedPath::new("/var/www-evil", "passwd", true).unwrap(), blocked_file_patterns).await);
    }
}
