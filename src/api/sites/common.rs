use crate::api::common::json_error;
use crate::config::site::Site;
use crate::error;
use crate::error::{gruxi_error::GruxiError, gruxi_error_enums::{GruxiErrorKind, SiteError}};
use crate::http::request_response::{gruxi_request::GruxiRequest, gruxi_response::GruxiResponse};
use crate::tls::http_tls::validate_site_certificate;
use hyper::StatusCode;

pub(super) fn change_error(error: GruxiError) -> GruxiResponse {
    match error.kind {
        GruxiErrorKind::Site(SiteError::NotFound) => json_error(StatusCode::NOT_FOUND, "Site not found"),
        GruxiErrorKind::Site(SiteError::BindingNotFound) => json_error(StatusCode::NOT_FOUND, "Binding not found"),
        GruxiErrorKind::Site(SiteError::Conflict) => json_error(StatusCode::CONFLICT, "Site with same id already exists"),
        GruxiErrorKind::Site(SiteError::Referenced) => json_error(StatusCode::CONFLICT, "Site is referenced by a binding"),
        _ => {
            error!("Site API failed: {:?}", error);
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Site operation failed")
        }
    }
}

pub(super) async fn read_site(request: &mut GruxiRequest) -> Result<Site, GruxiResponse> {
    if request.get_path() != "/api/sites" {
        return Err(json_error(StatusCode::NOT_FOUND, "Site not found"));
    }
    let body = request.get_body_bytes().await.map_err(|error| error.response())?;
    let mut site: Site = serde_json::from_slice(&body).map_err(|_| json_error(StatusCode::BAD_REQUEST, "Invalid JSON"))?;
    site.sanitize();
    site.validate().map_err(|errors| json_error(StatusCode::BAD_REQUEST, &errors.join(", ")))?;
    validate_site_certificate(&site).map_err(|error| json_error(StatusCode::BAD_REQUEST, &error))?;
    for handler in &mut site.request_handlers {
        handler.processor.initialize();
    }
    Ok(site)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::body::Bytes;

    fn request(value: &serde_json::Value) -> GruxiRequest {
        GruxiRequest::new(hyper::Request::builder()
            .uri("/api/sites")
            .body(Bytes::from(value.to_string()))
            .unwrap())
    }

    #[tokio::test]
    async fn site_payload_rejects_certificate_without_hostname_coverage() {
        let cert = rcgen::generate_simple_self_signed(vec!["one.example".into()]).unwrap();
        let mut site = Site::new();
        site.hostnames = vec!["one.example".into()];
        site.tls_cert_content = cert.cert.pem();
        site.tls_key_content = cert.signing_key.serialize_pem();
        let mut value = serde_json::to_value(site).unwrap();
        assert!(read_site(&mut request(&value)).await.is_ok());
        value["hostnames"] = serde_json::json!(["one.example", "two.example"]);
        assert!(read_site(&mut request(&value)).await.is_err());
    }

    #[tokio::test]
    async fn site_payload_defaults_and_validates_caching() {
        let site = Site::new();
        let mut value = serde_json::to_value(site).unwrap();
        value.as_object_mut().unwrap().remove("file_cache_config");
        value.as_object_mut().unwrap().remove("http_caching_config");
        value.as_object_mut().unwrap().remove("short_caches_config");
        value.as_object_mut().unwrap().remove("access_log_config");
        let defaulted = read_site(&mut request(&value)).await.ok().unwrap();
        assert!(defaulted.file_cache_config.is_none());
        assert!(defaulted.http_caching_config.is_none());
        assert!(defaulted.short_caches_config.is_none());
        assert!(defaulted.access_log_config.is_none());
        value["file_cache_config"] = serde_json::to_value(crate::config::file_cache::FileCache::new()).unwrap();
        value["http_caching_config"] = serde_json::json!({});
        value["short_caches_config"] = serde_json::json!({});
        value["access_log_config"] = serde_json::json!({"file_path": "  site.log  "});
        let enabled = read_site(&mut request(&value)).await.ok().unwrap();
        assert!(enabled.file_cache_config.is_some());
        assert!(enabled.http_caching_config.is_some());
        assert!(enabled.short_caches_config.is_some());
        assert_eq!(enabled.access_log_config.as_ref().unwrap().file_path, "site.log");
        assert_eq!(serde_json::to_value(&enabled).unwrap()["http_caching_config"], serde_json::json!({}));
        assert_eq!(serde_json::to_value(&enabled).unwrap()["short_caches_config"], serde_json::json!({}));
        assert_eq!(serde_json::to_value(&enabled).unwrap()["access_log_config"], serde_json::json!({"file_path": "site.log"}));
        value["access_log_config"] = serde_json::json!({"file_path": ""});
        assert!(read_site(&mut request(&value)).await.is_err());
        value["access_log_config"] = serde_json::json!({"file_path": "site.log"});
        value["short_caches_config"]["unknown"] = true.into();
        assert!(read_site(&mut request(&value)).await.is_err());
        value["short_caches_config"] = serde_json::json!({});
        value["http_caching_config"]["enable_header_etag"] = true.into();
        assert!(read_site(&mut request(&value)).await.is_err());
        value["http_caching_config"] = serde_json::json!({});
        value["file_cache_config"]["cache_item_size"] = 0.into();
        assert!(read_site(&mut request(&value)).await.is_err());
        value["file_cache_config"] = serde_json::Value::Null;
        value["http_caching_config"] = serde_json::Value::Null;
        value["short_caches_config"] = serde_json::Value::Null;
        value["access_log_config"] = serde_json::Value::Null;
        let disabled = read_site(&mut request(&value)).await.ok().unwrap();
        assert!(disabled.file_cache_config.is_none());
        assert!(disabled.http_caching_config.is_none());
        assert!(disabled.short_caches_config.is_none());
        assert!(disabled.access_log_config.is_none());
    }

    #[tokio::test]
    async fn site_payload_handles_rewrite_and_header_features() {
        let mut value = serde_json::to_value(Site::new()).unwrap();
        value.as_object_mut().unwrap().remove("rewrite_config");
        value.as_object_mut().unwrap().remove("header_config");
        let site = read_site(&mut request(&value)).await.ok().unwrap();
        assert!(site.rewrite_config.is_none());
        assert!(site.header_config.is_none());

        value["rewrite_config"] = serde_json::json!({"rewrite_functions": [" OnlyWebRootIndexForSubdirs "]});
        value["header_config"] = serde_json::json!({"extra_headers": [{"key": " X-Test ", "value": " value "}]});
        let site = read_site(&mut request(&value)).await.ok().unwrap();
        let saved = serde_json::to_value(&site).unwrap();
        assert_eq!(saved["rewrite_config"], serde_json::json!({"rewrite_functions": ["OnlyWebRootIndexForSubdirs"]}));
        assert_eq!(saved["header_config"], serde_json::json!({"extra_headers": [{"key": "X-Test", "value": "value"}]}));
        value["rewrite_config"]["rewrite_functions"] = serde_json::json!(["unknown"]);
        assert!(read_site(&mut request(&value)).await.is_err());
    }
}
