use crate::admin_portal::http_admin_api::*;
use crate::compression::response_compression::maybe_compress_response;
use crate::core::monitoring::get_monitoring_state;
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::{AdminApiError, GruxiErrorKind, TelemetryApiError};
use crate::http::http_util::normalize_routing_path;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::http::request_response::request_validation::validate_request;
use crate::logging::access_log_entry::AccessLogEntry;
use crate::runtime::binding_manager::BindingRuntime;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::runtime::site_manager::{SiteRuntime, get_site_manager};
use crate::telemetry::http_telemetry_api::handle_telemetry_routes;
use crate::{debug, trace};
use hyper::header::HeaderValue;
use std::sync::Arc;

// Entry point to handle request, as we need to do post-processing, like access logging etc
pub async fn handle_request(mut gruxi_request: GruxiRequest, binding_runtime: Arc<BindingRuntime>) -> Result<GruxiResponse, GruxiError> {
    debug!(
        "Received request: method={}, version={}, path={}, body_size_hint={}",
        gruxi_request.get_http_method(),
        gruxi_request.get_http_version(),
        gruxi_request.get_path(),
        gruxi_request.get_body_size()
    );

    if !gruxi_request.has_valid_authority() {
        debug!("Missing or invalid request authority");
        get_monitoring_state().increment_requests_served(&binding_runtime.binding.id);
        return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::BAD_REQUEST.as_u16()));
    }

    let site_manager = get_site_manager();
    let hostname = gruxi_request.get_hostname();

    let site_runtime = match site_manager.get_site_for_request(&binding_runtime.binding.id, hostname) {
        Ok(site_runtime) => site_runtime,
        Err(_) => {
            get_monitoring_state().increment_requests_served(&binding_runtime.binding.id);

            if hostname.is_empty() {
                trace!("No hostname provided in request on binding ID: '{}'", &binding_runtime.binding.id);
                return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::BAD_REQUEST.as_u16()));
            }
            trace!("No matching site found for hostname: '{}' on binding ID: '{}'", &hostname, &binding_runtime.binding.id);
            return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16()));
        }
    };

     // Count the request in monitoring
    if binding_runtime.should_be_monitored {
        get_monitoring_state().increment_requests_served_with_site(&binding_runtime.binding.id, &site_runtime.site.id);
    }

    let mut response = handle_site_request(&mut gruxi_request, &binding_runtime, &site_runtime).await;
    if matches!(gruxi_request.get_http_version(), "HTTP/1.0" | "HTTP/1.1")
        && (gruxi_request.body_failed() || response.get_status() == 413)
    {
        response.headers_mut().insert(hyper::header::CONNECTION, HeaderValue::from_static("close"));
    }
    if gruxi_request.get_http_method() == "HEAD" {
        response.omit_head_body();
    }
    if site_runtime.site.access_log_config.is_some() {
        let entry = AccessLogEntry {
            site_id: site_runtime.site.id.clone(),
            log_time: jiff::Timestamp::now(),
            status_code: response.get_status(),
            response_size: 0,
            remote_ip: gruxi_request.get_remote_ip(),
            http_method: gruxi_request.get_http_method().to_string(),
            path: gruxi_request.get_path().to_string(),
            http_version: gruxi_request.get_http_version(),
        };
        response.log_access(entry);
    }

    Ok(response)
}

async fn handle_site_request(gruxi_request: &mut GruxiRequest, binding_runtime: &Arc<BindingRuntime>, site_runtime: &SiteRuntime) -> GruxiResponse {
    let site = &site_runtime.site;

    trace!("Matched site for binding {}: {:?}", binding_runtime.binding.id, site);

    // Validate the request
    if let Err(gruxi_response) = validate_request(gruxi_request, &binding_runtime.binding, site).await {
        return gruxi_response;
    }

    // Handle special case for OPTIONS * request, which is stupid but valid
    if gruxi_request.get_http_method() == "OPTIONS" && gruxi_request.get_path() == "*" {
        // Special case for OPTIONS * request
        let mut resp = GruxiResponse::new_empty_with_status(hyper::StatusCode::OK.as_u16());
        resp.headers_mut()
            .insert("Allow", HeaderValue::from_static("GET, HEAD, POST, PUT, DELETE, OPTIONS, TRACE, CONNECT, PATCH"));
        return resp;
    }

    // Check if the request is for the telemetry endpoint - handle these first
    let telemetry_response = if binding_runtime.binding.is_telemetry {
        match handle_telemetry_routes(gruxi_request, site, binding_runtime).await {
            Ok(response) => Some(response),
            Err(e) => {
                if let GruxiErrorKind::TelemetryApi(TelemetryApiError::NoRouteMatched) = e.kind {
                    trace!("No matching telemetry API route found, continuing to normal request handling");
                }
                None
            }
        }
    } else {
        None
    };

    // Check if the request is for the admin portal - handle these first
    let admin_response = if binding_runtime.binding.is_admin {
        match handle_api_routes(gruxi_request, site, binding_runtime).await {
            Ok(response) => Some(response),
            Err(e) => {
                // If the error is NoRouteMatched, we continue to normal processing
                match e.kind {
                    GruxiErrorKind::HttpRequestValidation(status) => return GruxiResponse::new_empty_with_status(status),
                    GruxiErrorKind::AdminApi(AdminApiError::NoRouteMatched) => {
                        trace!("No matching admin API route found, continuing to normal request handling");
                    }
                    _ => {
                        // Current no other admin API errors are defined, but in case we add some later, we handle them here
                    }
                }
                None
            }
        }
    } else {
        None
    };

    let mut response = if let Some(telemetry_response) = telemetry_response {
        telemetry_response
    } else if let Some(admin_response) = admin_response {
        admin_response
    } else {
        let uri = gruxi_request.get_uri_struct().clone();
        let routing_path = normalize_routing_path(uri.path());
        let mut response_result = None;
        for handler in &site.request_handlers {
            // Check if enabled
            if !handler.is_enabled {
                continue;
            }

            // Check that it matches
            if handler.matches_url(&routing_path) {
                // We call the handle request. If we get an error, we continue to the next one
                let handler_response_result = handler.handle_request(gruxi_request, site, binding_runtime, &site_runtime.processors).await;
                match handler_response_result {
                    Ok(response) => {
                        response_result = Some(response);
                        break;
                    }
                    Err(_) => {
                        // Some of the errors are not critical, so we just log and continue
                        continue;
                    }
                }
            }
        }
        let Some(response) = response_result else {
            trace!("No request handler matched for URL path: {}", gruxi_request.get_path());
            return GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16());
        };
        response
    };

    // Consider gzipping content if not already gzipped
    let core_config = get_configuration_manager().get_core().load();
    if core_config.gzip.is_enabled {
        maybe_compress_response(gruxi_request, &mut response, site.short_caches_config.is_some(), &site.file_cache).await;
    }

    if gruxi_request.get_http_method() == "OPTIONS" && !response.headers().contains_key(hyper::header::ALLOW) {
        response
            .headers_mut()
            .insert(hyper::header::ALLOW, HeaderValue::from_static("GET, HEAD, POST, PUT, DELETE, OPTIONS, TRACE, CONNECT, PATCH"));
    }

    for (name, value) in &site_runtime.extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::binding::Binding;
    use hyper::body::Bytes;
    use hyper::{Request, Version};

    #[tokio::test]
    async fn http2_authority_disagreement_is_rejected_before_routing() {
        let binding = Arc::new(BindingRuntime::new(Binding::new()));
        for host in ["other.test", "routed.test:8443"] {
            let request = Request::builder().version(Version::HTTP_2).uri("https://routed.test/").header("Host", host).body(Bytes::new()).unwrap();
            let response = handle_request(GruxiRequest::new(request), binding.clone()).await.unwrap();
            assert_eq!(response.get_status(), 400);
        }

        let request = Request::builder()
            .version(Version::HTTP_2)
            .uri("https://routed.test/")
            .header("Host", "ROUTED.test:443")
            .body(Bytes::new())
            .unwrap();
        let request = GruxiRequest::new(request);
        assert!(request.has_valid_authority());
        assert_eq!(request.get_hostname(), "routed.test");
        assert_eq!(request.get_original_host(), "routed.test");
    }

    #[test]
    fn validates_host_fields_before_using_an_http11_request_target() {
        let build = || Request::builder().version(Version::HTTP_11).uri("http://routed.test/");
        let missing = build().body(Bytes::new()).unwrap();
        let duplicate = build().header("Host", "routed.test").header("Host", "routed.test").body(Bytes::new()).unwrap();
        let invalid = build().header("Host", "[::1]suffix:80").body(Bytes::new()).unwrap();
        for request in [missing, duplicate, invalid] {
            assert!(!GruxiRequest::new(request).has_valid_authority());
        }

        let hostless = Request::builder().version(Version::HTTP_10).uri("/").body(Bytes::new()).unwrap();
        assert!(GruxiRequest::new(hostless).has_valid_authority());
    }
}
