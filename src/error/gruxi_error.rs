use crate::error::gruxi_error_enums::*;
use http::StatusCode;

#[derive(Debug)]
pub struct GruxiError {
    pub kind: GruxiErrorKind,
    pub message: String,
}

impl GruxiError {
    pub fn new(kind: GruxiErrorKind, message: String) -> Self {
        Self { kind, message }
    }

    pub fn new_with_kind_only(kind: GruxiErrorKind) -> Self {
        Self { kind, message: String::new() }
    }

    pub fn get_http_status_code(&self) -> u16 {
        match &self.kind {
            GruxiErrorKind::HttpRequestValidation(status_code) => return *status_code,
            GruxiErrorKind::AdminApi(AdminApiError::InvalidRequest) => StatusCode::BAD_REQUEST,
            GruxiErrorKind::FastCgi(FastCgiError::RequestBody(error)) => error.status(),
            GruxiErrorKind::FastCgi(FastCgiError::Timeout)
            | GruxiErrorKind::ProxyProcessor(ProxyProcessorError::UpstreamTimeout)
            | GruxiErrorKind::PHPProcessor(PHPProcessorError::Timeout) => StatusCode::GATEWAY_TIMEOUT,
            GruxiErrorKind::FastCgi(
                FastCgiError::Connection(_) | FastCgiError::Communication(_) | FastCgiError::ConnectionPermitAcquisition | FastCgiError::InvalidResponse,
            )
            | GruxiErrorKind::ProxyProcessor(ProxyProcessorError::ConnectionFailed | ProxyProcessorError::UpstreamUnavailable | ProxyProcessorError::InvalidResponse)
            | GruxiErrorKind::PHPProcessor(PHPProcessorError::Connection) => StatusCode::BAD_GATEWAY,
            GruxiErrorKind::StaticFileProcessor(StaticFileProcessorError::FileBlockedDueToSecurity(_)) => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
        .as_u16()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fastcgi_errors_map_to_http_statuses() {
        for (error, status) in [
            (FastCgiError::Timeout, 504),
            (FastCgiError::Connection(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)), 502),
            (FastCgiError::InvalidResponse, 502),
            (FastCgiError::Initialization, 500),
            (FastCgiError::Internal, 500),
        ] {
            assert_eq!(GruxiError::new_with_kind_only(GruxiErrorKind::FastCgi(error)).get_http_status_code(), status);
        }
    }
}
