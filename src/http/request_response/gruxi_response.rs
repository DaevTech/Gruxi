use crate::error;
use crate::http::request_response::body_error::{BodyError, box_err};
use crate::http::request_response::gruxi_body::GruxiBody;
use crate::logging::{access_log_entry::AccessLogEntry, access_logging::get_access_logging};
use http::response::Parts;
use http_body_util::BodyExt;
use http_body_util::Full;
use http_body_util::combinators::BoxBody;
use hyper::Response;
use hyper::body::{Body, Bytes};
use std::mem;

// Wrapper around hyper responses
#[derive(Debug)]
pub struct GruxiResponse {
    // Parts of the original request
    parts: Parts,
    body: GruxiBody,
    // Additional data about the response
    data: GruxiResponseData,
}

#[derive(Debug)]
struct GruxiResponseData {
    resource_id: Option<Box<str>>,
}

impl GruxiResponse {
    // Created new empty response with given status code
    pub fn new_empty_with_status(status_code: u16) -> Self {
        let response_result = Response::builder().status(status_code).body(Bytes::new());
        let response = match response_result {
            Ok(r) => r,
            Err(_) => {
                error!("Failed to create empty response with status code: {}", status_code);
                let mut response = Response::new(Bytes::new());
                *response.status_mut() = http::StatusCode::INTERNAL_SERVER_ERROR;
                response
            }
        };

        // Convert to Response<Incoming> compatible format
        let (parts, _body) = response.into_parts();
        let body = GruxiBody::Buffered(Bytes::new());

        let data = GruxiResponseData { resource_id: None };

        Self { parts, body, data }
    }

    pub fn new_with_bytes<T: Into<Bytes>>(status_code: u16, body_bytes: T) -> Self {
        let mut response = GruxiResponse::new_empty_with_status(status_code);

        let body = body_bytes.into();

        response.body = GruxiBody::Buffered(body);
        response
    }

    pub fn new_with_body(status_code: u16, body: BoxBody<hyper::body::Bytes, BodyError>) -> Self {
        let mut response = GruxiResponse::new_empty_with_status(status_code);
        response.body = GruxiBody::StreamingBoxed(body);
        response
    }

    // Created new streaming response from hyper Response<Incoming>
    pub fn from_hyper(hyper_response: Response<hyper::body::Incoming>) -> Self {
        let (parts, body) = hyper_response.into_parts();
        let body = GruxiBody::Streaming(body);

        // Request data
        let data = GruxiResponseData { resource_id: None };

        Self { parts, body, data }
    }

    pub(crate) fn from_streaming(response: Response<BoxBody<Bytes, BodyError>>) -> Self {
        let (parts, body) = response.into_parts();
        Self { parts, body: GruxiBody::StreamingBoxed(body), data: GruxiResponseData { resource_id: None } }
    }

    // Created new streaming response from hyper Response<Incoming>
    pub async fn from_hyper_bytes(hyper_response: Response<BoxBody<hyper::body::Bytes, hyper::Error>>) -> Self {
        let (parts, body) = hyper_response.into_parts();

        let collected_result = body.collect().await;
        let bytes = match collected_result {
            Ok(c) => c.to_bytes(),
            Err(_) => Bytes::new(),
        };
        let body = GruxiBody::Buffered(bytes);

        // Request data
        let data = GruxiResponseData { resource_id: None };

        Self { parts, body, data }
    }

    pub fn headers_mut(&mut self) -> &mut http::HeaderMap {
        &mut self.parts.headers
    }

    pub fn headers(&self) -> &http::HeaderMap {
        &self.parts.headers
    }

    pub fn get_header(&self, header_name: &str) -> Option<&http::header::HeaderValue> {
        self.parts.headers.get(header_name)
    }

    pub fn get_body_size(&self) -> u64 {
        match &self.body {
            GruxiBody::Buffered(bytes) => bytes.len() as u64,
            GruxiBody::Streaming(incoming) => incoming.size_hint().lower(),
            GruxiBody::StreamingBoxed(boxed) => boxed.size_hint().lower(),
        }
    }

    pub fn omit_head_body(&mut self) {
        use http::header::CONTENT_LENGTH;

        if !matches!(self.get_status(), 100..=199 | 204 | 205 | 304) && !self.headers().contains_key(CONTENT_LENGTH) {
            let length = match &self.body {
                GruxiBody::Buffered(bytes) => Some(bytes.len() as u64),
                GruxiBody::Streaming(incoming) => incoming.size_hint().exact(),
                GruxiBody::StreamingBoxed(boxed) => boxed.size_hint().exact(),
            };
            if let Some(length) = length.filter(|&length| length != 0) {
                self.headers_mut().insert(CONTENT_LENGTH, length.into());
            }
        }
        self.body = GruxiBody::Buffered(Bytes::new());
    }

    pub fn log_access(&mut self, mut entry: AccessLogEntry) {
        if entry.http_method == "HEAD" || matches!(self.get_status(), 100..=199 | 204 | 205 | 304) {
            get_access_logging().add_log(entry);
            return;
        }

        let body = mem::replace(&mut self.body, GruxiBody::Buffered(Bytes::new()));
        let body = match body {
            GruxiBody::Buffered(bytes) => {
                entry.response_size = bytes.len() as u64;
                get_access_logging().add_log(entry);
                self.body = GruxiBody::Buffered(bytes);
                return;
            }
            GruxiBody::Streaming(incoming) => incoming.map_err(box_err).boxed(),
            GruxiBody::StreamingBoxed(boxed) => boxed,
        };
        self.body = GruxiBody::StreamingBoxed(get_access_logging().track_body(body, entry));
    }

    pub fn get_buffered_body(&self) -> Option<Bytes> {
        match &self.body {
            GruxiBody::Buffered(bytes) => Some(bytes.clone()),
            GruxiBody::Streaming(_) | GruxiBody::StreamingBoxed(_) => None,
        }
    }

    pub fn get_status(&self) -> u16 {
        self.parts.status.as_u16()
    }

    pub fn get_resource_id(&self) -> String {
        self.data.resource_id.as_deref().unwrap_or_default().to_owned()
    }

    pub fn set_resource_id(&mut self, resource_id: String) {
        self.data.resource_id = Some(resource_id.into_boxed_str());
    }

    // Returns the full body bytes. Beware this consumes the internal body bytes
    pub async fn get_body_bytes(&mut self) -> Bytes {
        match &mut self.body {
            GruxiBody::Buffered(bytes) => bytes.clone(),
            GruxiBody::Streaming(incoming_body) => {
                let body = incoming_body.collect().await;
                match body {
                    Ok(bytes) => bytes.to_bytes(),
                    Err(_) => Bytes::new(),
                }
            }
            GruxiBody::StreamingBoxed(boxed_body) => {
                let body = boxed_body.collect().await;
                match body {
                    Ok(bytes) => bytes.to_bytes(),
                    Err(_) => Bytes::new(),
                }
            }
        }
    }

    // Convert GruxiResponse back into a hyper Response
    pub fn into_hyper(self) -> Response<BoxBody<Bytes, BodyError>> {
        let body: BoxBody<Bytes, BodyError> = match self.body {
            GruxiBody::Buffered(bytes) => BoxBody::new(Full::new(bytes).map_err(|never| -> BodyError { match never {} })),
            GruxiBody::Streaming(incoming) => BoxBody::new(incoming.map_err(box_err)),
            GruxiBody::StreamingBoxed(boxed_body) => boxed_body,
        };

        Response::from_parts(self.parts, body)
    }

    pub fn set_body(&mut self, body: GruxiBody) {
        self.body = body;
    }
}
