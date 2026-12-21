use crate::api::common::{json_error, json_response, parse_body};
use crate::config::core::Core;
use crate::error::gruxi_error::GruxiError;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::runtime::configuration_manager::get_configuration_manager;
use hyper::StatusCode;

pub async fn handle(request: &mut GruxiRequest) -> Result<GruxiResponse, GruxiError> {
    let body = request.get_body_bytes().await?;
    let mut core: Core = match parse_body(&body) {
        Ok(core) => core,
        Err(response) => return Ok(response),
    };
    core.sanitize();
    if let Err(errors) = core.validate() {
        return Ok(json_error(StatusCode::BAD_REQUEST, &errors.join(", ")));
    }
    let manager = get_configuration_manager();
    match manager.save_core(&core) {
        Ok(saved) => Ok(json_response(StatusCode::OK, saved.as_ref())),
        Err(e) => Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR, &format!("Failed to update core settings: {}", e.message))),
    }
}
