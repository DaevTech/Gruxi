use crate::http::request_response::request_upload::RequestBodyError;

#[derive(Debug)]
pub enum GruxiErrorKind {
    ProxyProcessor(ProxyProcessorError),
    StaticFileProcessor(StaticFileProcessorError),
    PHPProcessor(PHPProcessorError),
    HttpRequestValidation(u16), // HTTP status code for request validation errors
    FastCgi(FastCgiError),
    Internal(&'static str),
    AdminApi(AdminApiError),
    TelemetryApi(TelemetryApiError),
    InitAdminPortal(InitAdminPortalError),
    GruxiRequest(GruxiRequestError),
    Runtime(GruxiRuntimeError),
    Database(DatabaseError),
    Site(SiteError),
    ManagedSystem(ManagedSystemErrorKind),
    AccessLogging(AccessLoggingError),
}

#[derive(Debug)]
pub enum ManagedSystemErrorKind {
    NotFound,
    Conflict,
    StartFailed,
    StopFailed,
}

#[derive(Debug)]
pub enum SiteError {
    NotFound,
    BindingNotFound,
    Conflict,
    Referenced,
}

#[derive(Debug)]
pub enum DatabaseError {
    ConnectionFailed,
    QueryFailed,
    ParseError,
}

#[derive(Debug)]
pub enum ProxyProcessorError {
    ConnectionFailed,
    InvalidRequest,
    InvalidResponse,
    UpstreamUnavailable,
    UpstreamTimeout,
    Internal,
}

#[derive(Debug)]
pub enum StaticFileProcessorError {
    PathError(std::io::Error),
    FileNotFound,
    FileBlockedDueToSecurity(String),
    Internal,
}

#[derive(Debug)]
pub enum PHPProcessorError {
    Connection,
    PathError(std::io::Error),
    FileNotFound,
    Timeout,
    Internal,
}

#[derive(Debug)]
pub enum FastCgiError {
    RequestBody(RequestBodyError),
    Initialization,
    Connection(std::io::Error),
    Communication(std::io::Error),
    ConnectionPermitAcquisition,
    Timeout,
    InvalidResponse,
    Internal, // Internal processing errors, that should not happen
}

#[derive(Debug)]
pub enum AdminApiError {
    NoRouteMatched,
    InvalidRequest,
}

#[derive(Debug)]
pub enum TelemetryApiError {
    NoRouteMatched,
}

#[derive(Debug)]
pub enum InitAdminPortalError {
    NoDatabaseConnection(String),
    CouldNotCreateAdminUser(String),
    CouldNotCreateAdminSite(String),
}

#[derive(Debug)]
pub enum GruxiRequestError {
    GetStreamingBodyError,
}

#[derive(Debug)]
pub enum GruxiRuntimeError {
    BindingError(String),
    RequestHandling
}

#[derive(Debug)]
pub enum AccessLoggingError {
    InitializationFailed,
    WriteFailed,
}
