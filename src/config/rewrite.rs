use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RewriteConfig {
    pub rewrite_functions: Vec<String>,
}
