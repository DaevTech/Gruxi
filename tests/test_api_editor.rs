mod common;

use common::api_client::ApiClient;
use common::api_fixtures::{CreatedResource, binding_payload, site_payload};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn request_site(port: u16, hostname: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(format!("GET /live.txt HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", hostname).as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    String::from_utf8(response).unwrap()
}

#[tokio::test]
async fn editor_save_preserves_api_resources_and_applies_new_site_processor() {
    struct WebRoot(std::path::PathBuf);
    impl Drop for WebRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("live.txt"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    let client = ApiClient::login().await;
    let response = client.get("/api/core").await;
    assert_eq!(response.status, 200, "{}", response.body);
    let config = response.json;
    for (method, path) in [("GET", "/config"), ("POST", "/config"), ("POST", "/config/editor")] {
        let response = client.request(method, path, Some(&config)).await;
        assert_eq!(response.status, 404, "{method} {path}: {}", response.body);
    }
    let root = WebRoot(std::env::temp_dir().join(format!("gruxi-editor-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir(&root.0).unwrap();
    std::fs::write(root.0.join("live.txt"), "live-editor-test").unwrap();
    let handler_id = uuid::Uuid::new_v4().to_string();
    let processor_id = uuid::Uuid::new_v4().to_string();
    let mut site_data = site_payload();
    let handler = json!({
        "id": handler_id, "is_enabled": true, "name": "Editor test", "url_match": ["*"],
        "processor": { "type": "static", "config": {
            "id": processor_id, "web_root": root.0.to_str().unwrap().replace('\\', "/"), "web_root_index_file_list": ["index.html"]
        }}
    });
    site_data["request_handlers"] = json!([handler]);
    let (site, response) = CreatedResource::create(&client, "/api/sites", site_data).await;
    assert_eq!(response.status, 201, "{}", response.body);
    let (binding, response) = CreatedResource::create(&client, "/api/bindings", binding_payload()).await;
    assert_eq!(response.status, 201, "{}", response.body);
    let relationship = format!("{}/bindings/{}", site.path(), binding.id);
    assert_eq!(client.put(&relationship, None).await.status, 200);
    let port = binding.payload["port"].as_u64().unwrap() as u16;

    let original_gzip = config["gzip"]["is_enabled"].as_bool().unwrap();
    assert_eq!(client.request_raw("PUT", "/api/core", "{ not json").await.status, 400);
    let mut invalid = config.clone();
    invalid["file_cache"]["cache_item_size"] = json!(0);
    assert_eq!(client.put("/api/core", Some(&invalid)).await.status, 400);
    invalid = config.clone();
    invalid["gzip"]["compressible_content_types"] = json!(["text/html,application/json"]);
    assert_eq!(client.put("/api/core", Some(&invalid)).await.status, 400);
    invalid = config.clone();
    invalid["server_settings"]["blocked_file_patterns"] = json!([".php,.secret"]);
    assert_eq!(client.put("/api/core", Some(&invalid)).await.status, 400);
    invalid = config.clone();
    invalid["admin_portal"]["is_enabled"] = json!(!config["admin_portal"]["is_enabled"].as_bool().unwrap());
    assert_eq!(client.put("/api/core", Some(&invalid)).await.status, 400);
    assert_eq!(client.get("/api/core").await.json, config);
    assert_eq!(client.without_csrf().put("/api/core", Some(&config)).await.status, 403);
    for gzip_enabled in [!original_gzip, original_gzip] {
        let mut updated = config.clone();
        updated["gzip"]["is_enabled"] = json!(gzip_enabled);
        let response = client.put("/api/core", Some(&updated)).await;
        assert_eq!(response.status, 200, "{}", response.body);
        assert_eq!(response.json["gzip"]["is_enabled"], json!(gzip_enabled));
        assert_eq!(client.get("/api/core").await.json["gzip"]["is_enabled"], json!(gzip_enabled));
        assert_eq!(client.get(site.path()).await.json, site.payload);
        assert_eq!(client.get(binding.path()).await.json, binding.payload);
        assert_eq!(client.get(&format!("{}/bindings", site.path())).await.json, json!([binding.id]));
    }

    assert_eq!(client.get(&format!("{}/bindings", site.path())).await.json, json!([binding.id]));
    let response = request_site(port, "example.com").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{}", response);
    assert!(response.contains("live-editor-test"), "{}", response);

    let mut updated = site.payload.clone();
    updated["request_handlers"] = json!([]);
    assert_eq!(client.put("/api/sites", Some(&updated)).await.status, 200);
    assert!(request_site(port, "example.com").await.starts_with("HTTP/1.1 404"));
    updated["request_handlers"] = json!([handler]);
    assert_eq!(client.put("/api/sites", Some(&updated)).await.status, 200);
    assert!(request_site(port, "example.com").await.starts_with("HTTP/1.1 200"));

    assert_eq!(client.delete(&relationship).await.status, 200);
    assert_eq!(client.delete(binding.path()).await.status, 200);
    assert_eq!(client.delete(site.path()).await.status, 200);
}
