use crate::api::common::json_response;
use crate::error::gruxi_error::GruxiError;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::runtime::configuration_manager::get_configuration_manager;
use hyper::StatusCode;

pub async fn handle() -> Result<GruxiResponse, GruxiError> {
    let core = get_configuration_manager().get_core().load_full();
    Ok(json_response(StatusCode::OK, core.as_ref()))
}
