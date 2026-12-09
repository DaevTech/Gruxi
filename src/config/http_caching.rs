use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HttpCaching {}

impl Default for HttpCaching {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpCaching {
    pub fn new() -> Self {
        Self {}
    }

    pub fn is_etag_enabled(&self) -> bool {
        true
    }

    pub fn is_last_modified_enabled(&self) -> bool {
        true
    }

    pub fn is_expires_enabled(&self) -> bool {
        true
    }

    pub fn is_cache_control_enabled(&self) -> bool {
        true
    }

    pub fn sanitize(&mut self) {}

    pub fn validate(&self) -> Result<(), Vec<String>> {
        let errors = Vec::new();

        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}
