use std::borrow::Cow;

use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_normalization::UnicodeNormalization;
use urlencoding::decode;

use crate::{
    error::{gruxi_error::GruxiError, gruxi_error_enums::GruxiErrorKind},
    file::app_paths::get_app_paths,
};

#[derive(Clone, Debug)]
pub struct NormalizedPath {
    full_path: String,
    web_root_len: usize,
    // Safe callers can supply backslashes. Keep them in get_path(), as before.
    safe_path: Option<String>,
    originally_empty: bool,
}

const RESERVED_FILENAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

impl NormalizedPath {
    /// Get a new NormalizedPath instance, based on a trusted web_root and a user-supplied path.
    /// We expect web_root to be already sanitized and validated
    pub fn new(web_root: &str, path: &str, is_path_safe: bool) -> Result<Self, GruxiError> {
        let web_root = web_root.trim();
        let path = path.trim();
        let originally_empty = web_root.is_empty() && path.is_empty();
        let web_root = Self::normalize_web_root(web_root);
        let mut normalized = Self {
            full_path: String::new(),
            web_root_len: 0,
            safe_path: None,
            originally_empty,
        };
        let path_capacity = if is_path_safe { path.len() } else { path.len().min(4096) };
        normalized.full_path.reserve(web_root.len() + path_capacity + usize::from(!path.is_empty() && !path.starts_with('/')));
        normalized.full_path.push_str(&web_root);
        normalized.web_root_len = web_root.len();
        normalized.append_path(path, is_path_safe)?;
        Ok(normalized)
    }

    fn normalize_web_root(web_root: &str) -> Cow<'_, str> {
        let root = if Self::is_path_absolute(web_root) {
            Cow::Borrowed(web_root)
        } else {
            let relative = web_root.strip_prefix("./").unwrap_or(web_root);
            Cow::Owned(get_app_paths().working_dir.join(relative).to_string_lossy().into_owned())
        };
        if root.contains('\\') {
            let mut root = root.replace('\\', "/");
            root.truncate(root.trim_end_matches('/').len());
            Cow::Owned(root)
        } else {
            match root {
                Cow::Borrowed(root) => Cow::Borrowed(root.trim_end_matches('/')),
                Cow::Owned(mut root) => {
                    root.truncate(root.trim_end_matches('/').len());
                    Cow::Owned(root)
                }
            }
        }
    }

    fn append_path(&mut self, path: &str, is_path_safe: bool) -> Result<(), GruxiError> {
        if path.is_empty() {
            return Ok(());
        }
        if !is_path_safe {
            return Self::append_clean_url_path(&mut self.full_path, path).map_err(|message| GruxiError::new_with_kind_only(GruxiErrorKind::Internal(message)));
        }
        if !path.starts_with('/') {
            self.full_path.push('/');
        }
        self.full_path.push_str(path);
        if path.contains('\\') {
            let path = &self.full_path[self.web_root_len..];
            self.safe_path = Some(path.to_owned());
            let normalized = path.replace('\\', "/");
            self.full_path.truncate(self.web_root_len);
            self.full_path.push_str(&normalized);
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.originally_empty
    }

    pub fn get_full_path(&self) -> &str {
        &self.full_path
    }

    pub fn get_web_root(&self) -> &str {
        &self.full_path[..self.web_root_len]
    }

    pub fn set_web_root(&mut self, new_web_root: &str) -> Result<(), GruxiError> {
        let root = Self::normalize_web_root(new_web_root.trim());
        self.full_path.replace_range(..self.web_root_len, &root);
        self.web_root_len = root.len();
        Ok(())
    }

    pub fn get_path(&self) -> &str {
        self.safe_path.as_deref().unwrap_or(&self.full_path[self.web_root_len..])
    }

    pub fn set_path(&mut self, new_path: &str, is_path_safe: bool) -> Result<(), GruxiError> {
        let normalized = if is_path_safe {
            None
        } else {
            let mut path = String::new();
            if !new_path.trim().is_empty() {
                Self::append_clean_url_path(&mut path, new_path.trim()).map_err(|message| GruxiError::new_with_kind_only(GruxiErrorKind::Internal(message)))?;
            }
            Some(path)
        };
        self.full_path.truncate(self.web_root_len);
        self.safe_path = None;
        match normalized {
            Some(path) => {
                self.full_path.push_str(&path);
                Ok(())
            }
            None => self.append_path(new_path.trim(), true),
        }
    }

    fn append_clean_url_path(output: &mut String, path: &str) -> Result<(), &'static str> {
        if path.len() + usize::from(!path.starts_with('/')) > 4096 {
            return Err("Path exceeds maximum allowed length");
        }

        let decoded = decode(path).map_err(|_| "Failed to decode percent-encoded characters")?;
        if decoded.contains('%') {
            return Err("Failed to decode percent-encoded characters");
        }
        let is_unicode = !decoded.is_ascii();
        let buf = if is_unicode { Cow::Owned(decoded.nfc().collect()) } else { decoded };

        // Handle unicode normalization
        if is_unicode {
            for ch in buf.chars() {
                // Reject Unicode format characters (Cf)
                let gc = get_general_category(ch);
                if gc == GeneralCategory::Format {
                    return Err("Path contains forbidden Unicode format characters");
                }
                if gc == GeneralCategory::Control {
                    return Err("Path contains forbidden Unicode control characters");
                }

                // Reject confusable slashes or dots
                if matches!(
                    ch,
                    // Slash-like
                    '\u{2215}' | // ∕ division slash
                '\u{2044}' | // ⁄ fraction slash
                '\u{FF0F}' | // ／ fullwidth solidus
                '\u{29F8}' | // ⧸ big solidus
                '\u{FE68}' | // ﹨ small reverse solidus
                '\u{FF3C}' | // ＼ fullwidth reverse solidus

                // Dot-like
                '\u{FF0E}' | // ． fullwidth full stop
                '\u{3002}' | // 。 ideographic full stop
                '\u{2219}' | // ∙ bullet operator
                '\u{22C5}' // ⋅ dot operator
                ) {
                    return Err("Path contains confusable slash or dot characters");
                }
            }
        } else {
            // For ASCII paths, we can just check for control characters directly
            if buf.chars().any(|ch| ch.is_control()) {
                return Err("Path contains ASCII control characters");
            }
        }

        // If we have colon somewhere in the path, we call error
        if buf.contains(':') {
            return Err("Path cannot contain colon characters");
        }

        let start = output.len();
        for part in buf.split(['/', '\\']).filter(|part| !part.is_empty()) {
            if part.starts_with('.') && part != ".well-known" {
                return Err("Path traversal segments are not allowed");
            }

            // Windows also reserves names with an extension, such as CON.txt.
            let stem = part.split_once('.').map_or(part, |(stem, _)| stem);
            let reserved = if stem.is_ascii() {
                RESERVED_FILENAMES.iter().any(|name| stem.eq_ignore_ascii_case(name))
            } else {
                RESERVED_FILENAMES.iter().any(|name| stem.chars().flat_map(char::to_uppercase).eq(name.chars()))
            };
            if reserved {
                return Err("Path contains reserved filename");
            }

            // No tilde at start or end of segment
            if part.starts_with('~') || part.ends_with('~') {
                return Err("Path segments cannot start or end with tilde (~)");
            }

            // Reject trailing dots or spaces per segment (Windows silently strips these)
            if part.ends_with('.') || part.ends_with(' ') {
                return Err("Path segments cannot end with a dot or space");
            }

            output.push('/');
            output.push_str(part);
        }

        if output.len() == start {
            output.push('/');
        }
        Ok(())
    }

    fn is_path_absolute(input_path: &str) -> bool {
        // On Unix, absolute paths start with '/'
        if input_path.starts_with('/') {
            return true;
        }

        // On Windows, absolute paths can start with a drive letter followed by ':\' or ':/'
        if input_path.len() > 2 && input_path.chars().nth(1) == Some(':') && (input_path.chars().nth(2) == Some('\\') || input_path.chars().nth(2) == Some('/')) {
            return true;
        }

        false
    }
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    #[tokio::test]
    async fn test_normalized_path_basics() {
        let normalized = match NormalizedPath::new("/var/www", "/images/css/style.css", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for valid path"),
        };
        assert_eq!(normalized.get_web_root(), "/var/www");
        assert_eq!(normalized.get_path(), "/images/css/style.css");
        assert_eq!(normalized.get_full_path(), "/var/www/images/css/style.css");

        let normalized = match NormalizedPath::new("/var/www", "/", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for root path"),
        };
        assert_eq!(normalized.get_web_root(), "/var/www");
        assert_eq!(normalized.get_path(), "/");
        assert_eq!(normalized.get_full_path(), "/var/www/");

        let normalized = match NormalizedPath::new("/var/www", "/index.php", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for index.php path"),
        };
        assert_eq!(normalized.get_web_root(), "/var/www");
        assert_eq!(normalized.get_path(), "/index.php");
        assert_eq!(normalized.get_full_path(), "/var/www/index.php");
    }

    #[tokio::test]
    async fn test_normalized_path_traversal_attempt_simple() {
        let normalized = NormalizedPath::new("/var/www", "/images/../css/style.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/images/./css/style.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/../../../index.php", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "../../../index.php", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "../../../../", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/a/b/c/../../", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/../../../etc/passwd", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/../../windows/system.ini", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "\\..\\..\\", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/b/..\\..\\a/", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/a/..;/../b", false);
        assert!(normalized.is_err());

        let normalized = match NormalizedPath::new("/var/www", "////", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for multiple slashes path"),
        };
        assert_eq!(normalized.get_web_root(), "/var/www");
        assert_eq!(normalized.get_path(), "/");
        assert_eq!(normalized.get_full_path(), "/var/www/");
    }

    #[tokio::test]
    async fn test_normalized_path_traversal_attempt_encoded() {
        let normalized = NormalizedPath::new("/var/www", "/images/%2e%2e/css/style.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/images/%2e%2e%2fcss/style.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%2e%2e%2e%2f%2e%2e%2findex.php", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "%2e%2e%2e%2f%2e%2e%2findex.php", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%2e%2e/%2e%2e/", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/a/%2e%2e/b", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/a/b/%2e%2e/%2e%2e/", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%2E%2E/", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%2e%2E/", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%252e%252e/", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%252e%252e%252f/b", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%252e%252e/etc/passwd", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/a/%252e%252e/b", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%2e%2e%2fetc%2fpasswd", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/%2e%2e%2fetc%2fpasswd", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_acceptable_dot_paths() {
        let normalized = match NormalizedPath::new("/var/www", "/.well-known/test.txt", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for .well-known path"),
        };
        assert_eq!(normalized.get_web_root(), "/var/www");
        assert_eq!(normalized.get_path(), "/.well-known/test.txt");
        assert_eq!(normalized.get_full_path(), "/var/www/.well-known/test.txt");
    }

    #[tokio::test]
    async fn test_normalized_path_unacceptable_dot_paths() {
        let normalized = NormalizedPath::new("/var/www", "/.git/test.txt", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/.env", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_remove_ascii_control_chars_and_nul() {
        let normalized = NormalizedPath::new("/var/www", "/images/\x00\x1Fstyle.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/images/\x00style.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/images/\x127style.css", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_ending_on_dot() {
        let normalized = NormalizedPath::new("/var/www", "/images/style.", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_with_colon() {
        let normalized = NormalizedPath::new("/var/www", "/images/style.css::$DATA", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_with_reserved_names() {
        let normalized = NormalizedPath::new("/var/www", "/images/CON/style.css", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/images/CON", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/CON", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/images/NUL/style.css", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/images/NUL", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/NUL", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/images/LPT9/style.css", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/images/LPT9", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/LPT9", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_with_unicode_issue() {
        let normalized = match NormalizedPath::new("/var/www", "/images/style\u{0301}.css", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for unicode normalized path"),
        };
        assert_eq!(normalized.get_web_root(), "/var/www");
        assert_eq!(normalized.get_path(), "/images/stylé.css");
        assert_eq!(normalized.get_full_path(), "/var/www/images/stylé.css");

        let normalized = NormalizedPath::new("/var/www", "/images/style\u{200E}.css", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/images/style\u{200B}file.js", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/images/style\u{FF0E}\u{FF0E}/secret", false);
        assert!(normalized.is_err());
        let normalized = NormalizedPath::new("/var/www", "/images/style/%E2%80%AEevil.js", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_relative_paths() {
        let mut current_dir = match env::current_dir() {
            Ok(dir) => dir.to_string_lossy().to_string(),
            Err(_) => panic!("Failed to get current directory"),
        };
        while current_dir.contains("\\") {
            current_dir = current_dir.replace("\\", "/");
        }

        let normalized = match NormalizedPath::new("./www-admin", "", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for ./www-admin path"),
        };
        assert_eq!(normalized.get_full_path(), format!("{}/www-admin", current_dir));

        let normalized = match NormalizedPath::new("www-admin", "", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for www-admin path"),
        };
        assert_eq!(normalized.get_full_path(), format!("{}/www-admin", current_dir));

        let normalized = match NormalizedPath::new("./www-admin", "/index.php", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for ./www-admin/index.php path"),
        };
        assert_eq!(normalized.get_full_path(), format!("{}/www-admin/index.php", current_dir));

        let normalized = match NormalizedPath::new("", "/index.php", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for /index.php path"),
        };
        assert_eq!(normalized.get_full_path(), format!("{}/index.php", current_dir));
    }

    #[tokio::test]
    async fn test_normalized_path_reserved_names_with_extensions() {
        // Windows treats CON.txt, NUL.log, etc. as device names
        let normalized = NormalizedPath::new("/var/www", "/CON.txt", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/NUL.log", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/images/LPT1.pdf", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/AUX.tar.gz", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/PRN.doc", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/COM1.txt", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_backslash_converted_to_slash() {
        // Backslashes should be treated as path separators, not silently removed
        let normalized = match NormalizedPath::new("/var/www", "/a\\b\\c", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for backslash path"),
        };
        assert_eq!(normalized.get_path(), "/a/b/c");
        assert_eq!(normalized.get_full_path(), "/var/www/a/b/c");
    }

    #[tokio::test]
    async fn test_normalized_path_trailing_dot_per_segment() {
        // Trailing dot in a directory segment (Windows strips it silently)
        let normalized = NormalizedPath::new("/var/www", "/images/test./file.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/a./b/c", false);
        assert!(normalized.is_err());

        // Trailing dot on final segment (file)
        let normalized = NormalizedPath::new("/var/www", "/images/style.", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_trailing_space_per_segment() {
        // Trailing space in a directory segment (Windows strips it silently)
        let normalized = NormalizedPath::new("/var/www", "/images/test /file.css", false);
        assert!(normalized.is_err());

        let normalized = NormalizedPath::new("/var/www", "/a /b/c", false);
        assert!(normalized.is_err());

        // Trailing space via percent-encoding (survives trim, decoded to space internally)
        let normalized = NormalizedPath::new("/var/www", "/images/style%20", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_web_root_multiple_trailing_slashes() {
        let normalized = match NormalizedPath::new("/var/www//", "/index.html", false) {
            Ok(n) => n,
            Err(_) => panic!("Expected Ok result for web root with multiple trailing slashes"),
        };
        assert_eq!(normalized.get_web_root(), "/var/www");
        assert_eq!(normalized.get_full_path(), "/var/www/index.html");
    }

    #[tokio::test]
    async fn test_normalized_path_fullwidth_reverse_solidus() {
        // Fullwidth reverse solidus ＼ should be rejected as a confusable
        let normalized = NormalizedPath::new("/var/www", "/a\u{FF3C}b", false);
        assert!(normalized.is_err());
    }

    #[tokio::test]
    async fn test_normalized_path_max_length() {
        // Path exceeding 4096 bytes should be rejected
        let long_path = format!("/{}", "a".repeat(4096));
        let normalized = NormalizedPath::new("/var/www", &long_path, false);
        assert!(normalized.is_err());

        // Path at exactly 4096 bytes should be accepted
        let ok_path = format!("/{}", "a".repeat(4095));
        let normalized = NormalizedPath::new("/var/www", &ok_path, false);
        assert!(normalized.is_ok());
    }
}
