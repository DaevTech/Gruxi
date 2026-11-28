use crate::api::common::{json_error, json_response};
use crate::core::database_connection::get_database_connection;
use crate::error::gruxi_error::GruxiError;
use crate::database::data::site_db::load_sites_from_db;
use crate::http::request_response::{gruxi_request::GruxiRequest, gruxi_response::GruxiResponse};
use crate::warn;
use hyper::StatusCode;

pub async fn handle(request: &mut GruxiRequest) -> Result<GruxiResponse, GruxiError> {
    let path = request.get_path();
    let id = path.strip_prefix("/api/sites/").filter(|id| !id.is_empty() && !id.contains('/'));
    if path != "/api/sites" && id.is_none() {
        return Ok(json_error(StatusCode::NOT_FOUND, "Site not found"));
    }
    let connection = match get_database_connection() {
        Ok(conn) => conn,
        Err(e) =>  {
            warn!("[API-GET-SITES] Failed to get database connection: {}", e);
            return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"));
        }
    };

    let sites = match load_sites_from_db(&connection) {
        Ok(sites) => sites,
        Err(error) => {
            warn!("[API-GET-SITES] Failed to load sites from database: {}", error);
            return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR, "Could not retrieve sites"));
        }
    };

    if let Some(id) = id {
        Ok(match sites.iter().find(|site| site.id == id) {
            Some(site) => json_response(StatusCode::OK, site),
            None => json_error(StatusCode::NOT_FOUND, "Site not found"),
        })
    } else {
        Ok(json_response(StatusCode::OK, &sites))
    }
}
