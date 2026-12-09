use crate::api::common::json_error;
use crate::config::site::Site;
use crate::error;
use crate::error::{gruxi_error::GruxiError, gruxi_error_enums::{GruxiErrorKind, SiteError}};
use crate::http::request_response::{gruxi_request::GruxiRequest, gruxi_response::GruxiResponse};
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
    let body = request.get_body_bytes().await;
    let mut site: Site = serde_json::from_slice(&body).map_err(|_| json_error(StatusCode::BAD_REQUEST, "Invalid JSON"))?;
    site.sanitize();
    site.validate().map_err(|errors| json_error(StatusCode::BAD_REQUEST, &errors.join(", ")))?;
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
    async fn site_payload_defaults_and_validates_caching() {
        let site = Site::new();
        let mut value = serde_json::to_value(site).unwrap();
        value.as_object_mut().unwrap().remove("file_cache_config");
        value.as_object_mut().unwrap().remove("http_caching_config");
        value.as_object_mut().unwrap().remove("is_short_lived_caches_allowed");
        let defaulted = read_site(&mut request(&value)).await.ok().unwrap();
        assert!(defaulted.file_cache_config.is_none());
        assert!(defaulted.http_caching_config.is_none());
        assert!(!defaulted.is_short_lived_caches_allowed);
        value["file_cache_config"] = serde_json::to_value(crate::config::file_cache::FileCache::new()).unwrap();
        value["http_caching_config"] = serde_json::json!({});
        let enabled = read_site(&mut request(&value)).await.ok().unwrap();
        assert!(enabled.file_cache_config.is_some());
        assert!(enabled.http_caching_config.is_some());
        assert_eq!(serde_json::to_value(&enabled).unwrap()["http_caching_config"], serde_json::json!({}));
        value["http_caching_config"]["enable_header_etag"] = true.into();
        assert!(read_site(&mut request(&value)).await.is_err());
        value["http_caching_config"] = serde_json::json!({});
        value["file_cache_config"]["cache_item_size"] = 0.into();
        assert!(read_site(&mut request(&value)).await.is_err());
        value["file_cache_config"] = serde_json::Value::Null;
        value["http_caching_config"] = serde_json::Value::Null;
        let disabled = read_site(&mut request(&value)).await.ok().unwrap();
        assert!(disabled.file_cache_config.is_none());
        assert!(disabled.http_caching_config.is_none());
    }
}
