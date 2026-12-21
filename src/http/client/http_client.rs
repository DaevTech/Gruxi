use std::sync::{Arc, OnceLock};

use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;

use http_body_util::combinators::BoxBody;
use hyper::body::Bytes;

use crate::http::request_handlers::processors::proxy_helpers::no_verifier::NoVerifier;
use crate::http::request_response::body_error::BodyError;
use crate::tls::tls_config::tls_config;

pub struct HttpClient {
    client_with_tls_verify: UpstreamClient,
    client_without_tls_verify: UpstreamClient,
    http1_client_with_tls_verify: UpstreamClient,
    http1_client_without_tls_verify: UpstreamClient,
}

// Request body type used by Gruxi's outbound HTTP client.
// Note: responses are still Response<hyper::body::Incoming>.
type GruxiRequestBody = BoxBody<Bytes, BodyError>;
type UpstreamClient = Client<HttpsConnector<HttpConnector>, GruxiRequestBody>;

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient {
    pub fn new() -> Self {
        let tls_config_with_verify = tls_config();
        let mut tls_config_with_no_verify = tls_config();
        tls_config_with_no_verify.dangerous().set_certificate_verifier(Arc::new(NoVerifier));

        Self {
            client_with_tls_verify: Self::build_client(tls_config_with_verify.clone(), true),
            client_without_tls_verify: Self::build_client(tls_config_with_no_verify.clone(), true),
            http1_client_with_tls_verify: Self::build_client(tls_config_with_verify, false),
            http1_client_without_tls_verify: Self::build_client(tls_config_with_no_verify, false),
        }
    }

    fn build_client(tls: rustls::ClientConfig, enable_http2: bool) -> UpstreamClient {
        let connector = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls).https_or_http().enable_http1();
        let connector = if enable_http2 { connector.enable_http2().build() } else { connector.build() };
        Client::builder(TokioExecutor::new()).build(connector)
    }

    pub fn get_client(&self, verify_tls: bool) -> UpstreamClient {
        if verify_tls {
            self.client_with_tls_verify.clone()
        } else {
            self.client_without_tls_verify.clone()
        }
    }

    pub(crate) fn get_http1_client(&self, verify_tls: bool) -> UpstreamClient {
        if verify_tls {
            self.http1_client_with_tls_verify.clone()
        } else {
            self.http1_client_without_tls_verify.clone()
        }
    }
}

static HTTP_CLIENT_SINGLETON: OnceLock<HttpClient> = OnceLock::new();

pub fn get_http_client() -> &'static HttpClient {
    HTTP_CLIENT_SINGLETON.get_or_init(HttpClient::new)
}
