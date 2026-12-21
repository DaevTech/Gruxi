use std::{borrow::Cow, sync::Arc};

use http::{HeaderMap, HeaderName, HeaderValue};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Bytes;
use unicode_normalization::UnicodeNormalization;

use crate::{file::file_entry::FileEntry, http::request_response::gruxi_response::GruxiResponse, trace};

pub fn normalize_routing_path(path: &str) -> Cow<'_, str> {
    if path.is_ascii() && !path.contains(['%', '\\']) && !path.contains("//") {
        return if path.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(path.to_ascii_lowercase())
        } else {
            Cow::Borrowed(path)
        };
    }

    let decoded = urlencoding::decode(path).unwrap_or(Cow::Borrowed(path));
    let mut normalized = String::with_capacity(decoded.len());
    for ch in decoded.nfc() {
        let ch = if ch == '\\' { '/' } else { ch };
        if ch != '/' || !normalized.ends_with('/') {
            normalized.push(ch);
        }
    }
    Cow::Owned(normalized.to_lowercase())
}

pub fn full<T: Into<Bytes>>(chunk: T) -> BoxBody<Bytes, hyper::Error> {
    Full::new(chunk.into()).map_err(|never| match never {}).boxed()
}

pub fn empty_response_with_status(status: hyper::StatusCode) -> GruxiResponse {
    let mut resp = GruxiResponse::new_empty_with_status(status.as_u16());
    add_standard_headers_to_response(&mut resp);
    resp
}

const VARY_ACCEPT_ENCODING_VALUE: HeaderValue = HeaderValue::from_static("Accept-Encoding");
const SERVER_HEADER_VALUE: HeaderValue = HeaderValue::from_static("Gruxi");
const CONTENT_TYPE_OCTET_STREAM: HeaderValue = HeaderValue::from_static("application/octet-stream");
const CONTENT_TYPE_TEXT_HTML: HeaderValue = HeaderValue::from_static("text/html");

pub fn add_standard_headers_to_response(resp: &mut GruxiResponse) {
    // Default Vary header to Accept-Encoding
    if !resp.headers().contains_key("Vary") {
        resp.headers_mut().insert("Vary", VARY_ACCEPT_ENCODING_VALUE.clone());
    }

    // Always set server header
    resp.headers_mut().insert("Server", SERVER_HEADER_VALUE.clone());

    // Make sure we always a content type header, also when empty, then set octet-stream
    let is_content_type_empty_option = resp.headers().get("Content-Type");
    let is_content_type_empty = match is_content_type_empty_option {
        Some(v) => {
            let to_str_result = v.to_str();
            match to_str_result {
                Ok(s) => s.is_empty(),
                Err(_) => true,
            }
        }
        None => true,
    };

    if !resp.headers().contains_key("Content-Type") || is_content_type_empty {
        if resp.get_status() == hyper::StatusCode::OK {
            resp.headers_mut().insert("Content-Type", CONTENT_TYPE_OCTET_STREAM.clone());
        } else {
            resp.headers_mut().insert("Content-Type", CONTENT_TYPE_TEXT_HTML.clone());
        }
    }
}

pub fn remove_hop_by_hop_headers(headers: &mut HeaderMap, allow_upgrade: bool, preserve_content_length: bool) -> Vec<HeaderName> {
    use http::header::{CONNECTION, CONTENT_LENGTH, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE, TRAILER, TRANSFER_ENCODING, UPGRADE};

    const HOP_BY_HOP: [HeaderName; 9] = [
        CONNECTION,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
        PROXY_AUTHENTICATE,
        PROXY_AUTHORIZATION,
        TE,
        TRAILER,
        TRANSFER_ENCODING,
        UPGRADE,
    ];

    let connection_fields: Vec<_> = headers
        .get_all(CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|token| HeaderName::from_bytes(token.trim_ascii()).ok())
        .collect();
    let upgrade: Vec<_> = if allow_upgrade && connection_fields.contains(&UPGRADE) {
        headers
            .get_all(UPGRADE)
            .iter()
            .filter(|value| {
                value.as_bytes().split(|byte| *byte == b',').all(|protocol| {
                    let mut parts = protocol.trim_ascii().splitn(2, |byte| *byte == b'/');
                    parts.all(|part| HeaderName::from_bytes(part).is_ok())
                })
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    for name in &connection_fields {
        headers.remove(name);
    }

    for name in &HOP_BY_HOP {
        headers.remove(name);
    }
    if !preserve_content_length {
        headers.remove(CONTENT_LENGTH);
    }
    if !upgrade.is_empty() {
        headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        for value in upgrade {
            headers.append(UPGRADE, value);
        }
    }
    connection_fields
}

// If it exists, we check for that trailing slash logic where if the path ends with a slash, it should be a directory, and if it does not end with a slash, it should not be a directory.
// If it matches a file with slash, we do 404. If we have a directory without slash, we do 301 redirect to the same path with slash.
#[allow(clippy::result_large_err)]
pub fn trailing_slash_check(file_data: Arc<FileEntry>, path: &str) -> Result<(), GruxiResponse> {
    if file_data.meta.exists {
        if path.ends_with("/") && !file_data.meta.is_directory {
            trace!("Request path ends with slash but is not a directory: {}, so we return 404", path);
            return Err(GruxiResponse::new_empty_with_status(404));
        } else if !path.ends_with("/") && file_data.meta.is_directory {
            trace!("Request path does not end with slash but is a directory: {}, so we return 301 redirect to path with slash", path);
            let mut response = GruxiResponse::new_empty_with_status(301);
            // Browsers also treat leading backslashes as URL separators.
            let path = path.trim_start_matches(['/', '\\']);
            let location = if path.is_empty() { "/".to_string() } else { format!("/{path}/") };
            if let Ok(header_value) = HeaderValue::from_str(&location) {
                response.headers_mut().insert(hyper::header::LOCATION, header_value);
            }
            return Err(response);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::SystemTime};

    use hyper::{StatusCode, header::LOCATION};

    use crate::file::file_entry::{ContentCache, FileEntry, FileMeta};

    use super::trailing_slash_check;

    #[test]
    fn directory_redirect_uses_one_leading_slash() {
        let directory = Arc::new(FileEntry {
            meta: FileMeta {
                file_path: "images".to_string(),
                is_directory: true,
                exists: true,
                length: 0,
                mime_type: http::HeaderValue::from_static(""),
                last_modified: SystemTime::UNIX_EPOCH,
                etag_header: None,
                last_modified_header: None,
                expires_header: None,
                cache_control_header: None,
            },
            content: ContentCache { raw: None, gzip: None },
        });

        for (path, expected_location) in [("/images", "/images/"), ("//images", "/images/"), ("///images//icons", "/images//icons/"), (r"/\images", "/images/"), ("", "/")] {
            let response = trailing_slash_check(directory.clone(), path).expect_err("directory should redirect");
            assert_eq!(response.get_status(), StatusCode::MOVED_PERMANENTLY);
            assert_eq!(response.headers().get(LOCATION).unwrap(), expected_location);
        }
    }
}
