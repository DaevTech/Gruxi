use crate::admin_portal::http_admin_api::*;
use crate::compression::response_compression::maybe_compress_response;
use crate::core::running_state_manager::get_running_state_manager;
use crate::error::gruxi_error::GruxiError;
use crate::error::gruxi_error_enums::{AdminApiError, GruxiErrorKind, TelemetryApiError};
use crate::http::http_util::*;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::http::request_response::request_validation::validate_request;
use crate::logging::access_log_entry::AccessLogEntry;
use crate::logging::access_logging::get_access_logging;
use crate::runtime::binding_manager::BindingRuntime;
use crate::runtime::configuration_manager::get_configuration_manager;
use crate::runtime::site_manager::get_site_manager;
use crate::telemetry::http_telemetry_api::handle_telemetry_routes;
use crate::{debug, trace};
use hyper::header::HeaderValue;
use std::sync::Arc;

// Entry point to handle request, as we need to do post-processing, like access logging etc
pub async fn handle_request(mut gruxi_request: GruxiRequest, binding_runtime: Arc<BindingRuntime>) -> Result<GruxiResponse, GruxiError> {
    // Log the request details
    debug!(
        "Received request: hostname={}, method={}, path={}, query={}, body_size={}, headers={:?}",
        gruxi_request.get_hostname(),
        gruxi_request.get_http_method(),
        gruxi_request.get_path(),
        gruxi_request.get_query(),
        gruxi_request.get_body_size(),
        gruxi_request.get_headers()
    );

    // Get site manager
    let site_manager = get_site_manager();
    let hostname = gruxi_request.get_hostname();

    let site_runtime = match site_manager.get_site_for_request(&binding_runtime.binding.id, hostname) {
        Ok(site_runtime) => site_runtime,
        Err(_) => {
            if hostname.is_empty() {
                trace!("No hostname provided in request on binding ID: '{}'", &binding_runtime.binding.id);
                return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::BAD_REQUEST.as_u16()));
            } else {
                trace!("No matching site found for hostname: '{}' on binding ID: '{}'", &hostname, &binding_runtime.binding.id);
                return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16()));
            }
        }
    };
    let site = &site_runtime.site;

    trace!("Matched site with request: {:?}", &site);

    // Get the running state
    let running_state = get_running_state_manager().await.get_running_state();

    // Validate the request
    if let Err(gruxi_response) = validate_request(&mut gruxi_request, &binding_runtime.binding, site).await {
        return Ok(gruxi_response);
    }

    // Handle special case for OPTIONS * request, which is stupid but valid
    if gruxi_request.get_http_method() == "OPTIONS" && gruxi_request.get_path() == "*" {
        // Special case for OPTIONS * request
        let mut resp = GruxiResponse::new_empty_with_status(hyper::StatusCode::OK.as_u16());
        resp.headers_mut()
            .insert("Allow", HeaderValue::from_static("GET, HEAD, POST, PUT, DELETE, OPTIONS, TRACE, CONNECT, PATCH"));
        return Ok(resp);
    }

    // Handle EXPECT: 100-continue header
    if let Some(expect_header) = gruxi_request.get_headers().get("expect")
        && expect_header.to_str().unwrap_or("").eq_ignore_ascii_case("100-continue")
    {
        // Send 100 Continue response
        let resp = empty_response_with_status(hyper::StatusCode::CONTINUE);
        return Ok(resp);
    }

    // Check if the request is for the telemetry endpoint - handle these first
    let telemetry_response = if binding_runtime.binding.is_telemetry {
        match handle_telemetry_routes(&mut gruxi_request, site, &binding_runtime).await {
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
        match handle_api_routes(&mut gruxi_request, site, &binding_runtime).await {
            Ok(response) => Some(response),
            Err(e) => {
                // If the error is NoRouteMatched, we continue to normal processing
                match e.kind {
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
        // If no handler wants it, we return 404
        if site.request_handlers.is_empty() {
            return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16()));
        }

        let lowercased_path = gruxi_request.get_path().to_lowercase();
        let mut response_result = None;
        for handler in &site.request_handlers {
            // Check if enabled
            if !handler.is_enabled {
                continue;
            }

            // Check that it matches
            if handler.matches_url(&lowercased_path) {
                // We call the handle request. If we get an error, we continue to the next one
                let handler_response_result = handler.handle_request(&mut gruxi_request, site, &binding_runtime).await;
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
        if response_result.is_none() {
            trace!("No request handler matched for URL path: {}", &gruxi_request.get_path_and_query());
            return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16()));
        }

        let response = response_result.unwrap();
        response

        /*

        // Now we let the request handler manager process the request in the order defined by the site's request_handlers list.
        let processing = running_state.get_site_processing();
        let response_result = processing.request_handlers.handle_request(&mut gruxi_request, site, binding_runtime, &site_runtime.processors).await;
        if response_result.is_err() {
            trace!("No request handler matched for URL path: {}", &gruxi_request.get_path_and_query());
            return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16()));
        }

        match response_result {
            Ok(response) => response,
            Err(_) => {
                trace!("No request handler matched for URL path: {}", &gruxi_request.get_path_and_query());
                return Ok(GruxiResponse::new_empty_with_status(hyper::StatusCode::NOT_FOUND.as_u16()));
            }
        }

         */
    };

    // Consider gzipping content if not already gzipped
    let core_config = get_configuration_manager().get_core().load();
    if core_config.gzip.is_enabled {
        maybe_compress_response(&gruxi_request, &mut response, &running_state, core_config.caching.is_short_lived_caches_allowed).await;
    }

    // Vector for additional headers to set
    let mut additional_headers: Vec<(&str, &str)> = vec![];

    // If method is OPTIONS, we add the Allow header if not already present
    if gruxi_request.get_http_method() == "OPTIONS" && !response.headers().iter().any(|(k, _)| k.as_str().to_lowercase() == "allow") {
        additional_headers.push(("Allow", "GET, HEAD, POST, PUT, DELETE, OPTIONS, TRACE, CONNECT, PATCH"));
    }

    // Set any additional headers
    for (key, value) in additional_headers {
        let header_value_result = HeaderValue::from_str(value);
        match header_value_result {
            Ok(header_value) => {
                response.headers_mut().insert(key, header_value);
            }
            Err(e) => debug!("Failed to create header value for key '{}', value '{}': {}", key, value, e),
        }
    }

    // Apply site-specific extra headers
    for kv in &site.extra_headers {
        if let Ok(key_name) = hyper::http::HeaderName::from_bytes(kv.key.as_bytes())
            && let Ok(val) = HeaderValue::from_str(kv.value.as_str())
        {
            response.headers_mut().insert(key_name, val);
        }
    }

    // Handle access logging
    if site.access_log_enabled {
        let access_log_entry = AccessLogEntry {
            site_id: site.id.clone(),
            log_time: chrono::Utc::now(),
            status_code: response.get_status(),
            response_size: response.get_body_size(),
            remote_ip: gruxi_request.get_remote_ip(),
            http_method: gruxi_request.get_http_method().to_string(),
            path_and_query: gruxi_request.get_path_and_query().to_string(),
            http_version: gruxi_request.get_http_version(),
        };
        get_access_logging().add_log(access_log_entry);
    }

    Ok(response)
}
