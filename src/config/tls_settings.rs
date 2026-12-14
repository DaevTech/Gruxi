use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TlsSettings {
    pub use_staging_server: bool,
}

impl Default for TlsSettings {
    fn default() -> Self {
        Self::new()
    }
}

impl TlsSettings {
    pub fn new() -> Self {
        Self {
            use_staging_server: false
        }
    }
}
