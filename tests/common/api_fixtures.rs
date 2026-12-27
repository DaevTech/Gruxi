#![allow(dead_code)]

use super::api_client::{ApiClient, ApiResponse};
use serde_json::Value;
use std::net::SocketAddr;

pub struct CachingSite {
    pub addr: SocketAddr,
    _binding: CreatedResource,
    _site: CreatedResource,
}

impl CachingSite {
    pub async fn new() -> Self {
        let client = ApiClient::login().await;
        let mut payload = site_payload();
        payload["hostnames"] = serde_json::json!(["127.0.0.1"]);
        payload["request_handlers"] = serde_json::json!([{
            "id": uuid::Uuid::new_v4().to_string(),
            "is_enabled": true,
            "name": "Caching test",
            "url_match": ["*"],
            "processor": { "type": "static", "config": {
                "id": uuid::Uuid::new_v4().to_string(),
                "web_root": std::env::current_dir().unwrap().join("www-default").to_str().unwrap().replace('\\', "/"),
                "web_root_index_file_list": ["index.html"]
            }}
        }]);
        let (site, response) = CreatedResource::create(&client, "/api/sites", payload).await;
        assert_eq!(response.status, 201, "{}", response.body);
        let (binding, response) = CreatedResource::create(&client, "/api/bindings", binding_payload()).await;
        assert_eq!(response.status, 201, "{}", response.body);
        let addr = SocketAddr::from(([127, 0, 0, 1], binding.payload["port"].as_u64().unwrap() as u16));
        let response = client.put(&format!("{}/bindings/{}", site.path(), binding.id), None).await;
        assert_eq!(response.status, 200, "{}", response.body);
        Self { addr, _binding: binding, _site: site }
    }
}

/// Find a free local TCP port (high range, so it will not collide with Gruxi's own bindings).
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A resource created through the API that is deleted again on drop, even if the test fails.
///
/// Reuse for new endpoints by constructing it with the resource's collection path
/// (e.g. `/api/sites`) and the id of the created item.
pub struct CreatedResource {
    client: ApiClient,
    path: String,
    pub id: String,
    pub payload: Value,
}

impl CreatedResource {
    /// POST the payload to `collection_path` and return a guard. The payload must contain an `id`.
    pub async fn create(client: &ApiClient, collection_path: &str, payload: Value) -> (Self, ApiResponse) {
        let response = client.post(collection_path, Some(&payload)).await;
        let id = payload["id"].as_str().expect("payload needs an id").to_string();
        let guard = Self {
            client: client.clone(),
            path: format!("{}/{}", collection_path.trim_end_matches('/'), id),
            id,
            payload,
        };
        (guard, response)
    }

    pub fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for CreatedResource {
    fn drop(&mut self) {
        let client = self.client.clone();
        let path = self.path.clone();
        // Drop is sync and may run inside a runtime, so use a separate thread. A 404 is fine.
        let _ = std::thread::spawn(move || {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                rt.block_on(async move {
                    client.delete(&path).await;
                });
            }
        })
        .join();
    }
}

/// A valid, unique binding payload on a free local port.
pub fn binding_payload() -> Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "ip": "127.0.0.1",
        "port": free_port(),
        "is_admin": false,
        "is_telemetry": false,
        "is_tls": false,
        "protocol": "Tcp",
        "max_connections": 4096,
    })
}

pub fn site_payload() -> Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "short_caches_config": {},
        "file_cache_config": {
            "cache_item_size": 1000,
            "cache_max_size_per_file": 1048576,
            "max_item_lifetime": 60
        },
        "http_caching_config": {},
        "hostnames": ["example.com"],
        "is_default": false,
        "is_enabled": true,
        "tls_automatic_enabled": false,
        "tls_cert_path": "",
        "tls_cert_content": "",
        "tls_key_path": "",
        "tls_key_content": "",
        "rewrite_config": null,
        "request_handlers": [],
        "header_config": null,
        "access_log_config": null,
        "rate_limit_config": null,
        "force_tls": false,
        "force_tls_port": 443,
        "canonical_host": ""
    })
}
