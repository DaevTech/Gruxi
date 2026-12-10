use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HeaderConfig {
    pub extra_headers: Vec<HeaderKV>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeaderKV {
    pub key: String,
    pub value: String,
}
