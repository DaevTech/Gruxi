use std::{env, fs, net::SocketAddr, path::PathBuf, process::Command, sync::Arc, time::Duration};

use gruxi::{
    admin_portal::init::get_admin_portal_binding,
    config::{
        binding::Binding,
        header::{HeaderConfig, HeaderKV},
        request_handler::{Processor, RequestHandler},
        site::Site,
    },
    core::{database_connection::get_database_connection, triggers::get_trigger_handler},
    database::database_schema::initialize_database,
    http::{request_handlers::processors::proxy_processor::ProxyProcessor, tcp_listener::tcp_connection_handler},
    logging::{
        access_logging::{AccessLogBuffer, get_access_logging},
        syslog::SYS_LOG,
    },
    runtime::{binding_manager::BindingRuntime, site_manager::get_site_manager},
};
use http::{HeaderMap, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::{body::Bytes, client::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};

const PASSWORD: &str = "fixture-admin-password";
const MALFORMED_LOGIN_VALUE: &str = "fixture-malformed-login-value";
const COOKIE_VALUE: &str = "fixture-extra-cookie-value";
const AUTHORIZATION_VALUE: &str = "fixture-proxy-authorization-value";
const QUERY_VALUE: &str = "fixture-query-value";
const CUSTOM_HEADER_VALUE: &str = "fixture-site-header-value";

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn request(address: SocketAddr, request: Request<Full<Bytes>>) -> (StatusCode, HeaderMap) {
    timeout(Duration::from_secs(10), async {
        let stream = TcpStream::connect(address).await.unwrap();
        let (mut client, connection) = http1::handshake(TokioIo::new(stream)).await.unwrap();
        tokio::spawn(connection);
        let (parts, body) = client.send_request(request).await.unwrap().into_parts();
        body.collect().await.unwrap();
        (parts.status, parts.headers)
    })
    .await
    .expect("HTTP request timed out")
}

fn cookie_value(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|value| {
            let (cookie, _) = value.to_str().ok()?.split_once(';')?;
            let (key, value) = cookie.split_once('=')?;
            (key == name).then(|| value.to_string())
        })
        .expect("expected authentication cookie")
}

#[test]
fn diagnostic_and_access_logs_exclude_secrets() {
    const CHILD: &str = "GRUXI_DIAGNOSTIC_TEST_CHILD";
    if env::var_os(CHILD).is_some() {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(check_logs());
        return;
    }

    // Gruxi uses process-wide paths and parses process arguments. Launch the test with an isolated working directory and a positional test filter.
    let path = env::temp_dir().join(format!("gruxi-log-test-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&path).unwrap();
    let directory = TestDirectory(path);
    for name in ["db", "logs", "www-admin"] {
        fs::create_dir(directory.0.join(name)).unwrap();
    }
    let child = Command::new(env::current_exe().unwrap())
        .args(["diagnostic_and_access_logs_exclude_secrets", "--exact"])
        .env(CHILD, "1")
        .current_dir(&directory.0)
        .output()
        .unwrap();
    assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
    assert!(directory.0.join("logs/gruxi.log").is_file(), "child did not exercise diagnostic logging");
}

async fn check_logs() {
    initialize_database().unwrap();
    {
        let database = get_database_connection().unwrap();
        database.execute("INSERT INTO gruxi (gruxi_key, gruxi_value) VALUES ('operation_mode', 'DEV')").unwrap();
        let mut user = database
            .prepare("INSERT INTO users (username, password_hash, created_at) VALUES ('log-test', ?, '2026-01-01T00:00:00Z')")
            .unwrap();
        user.bind((1, bcrypt::hash(PASSWORD, 4).unwrap().as_str())).unwrap();
        user.next().unwrap();
    }

    let admin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_address = admin_listener.local_addr().unwrap();
    let admin_binding = Binding {
        ip: admin_address.ip().to_string(),
        port: admin_address.port(),
        is_tls: false,
        ..get_admin_portal_binding()
    };

    let public_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public_address = public_listener.local_addr().unwrap();
    let public_binding = Binding {
        ip: public_address.ip().to_string(),
        port: public_address.port(),
        ..Binding::new()
    };
    public_binding.save().unwrap();

    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_address = upstream_listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move {
        let (stream, _) = upstream_listener.accept().await.unwrap();
        let service = service_fn(|request: Request<hyper::body::Incoming>| async move {
            assert!(request.headers()[header::AUTHORIZATION] == format!("Bearer {AUTHORIZATION_VALUE}"));
            assert!(request.uri().query() == Some(&format!("token={QUERY_VALUE}")));
            Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from_static(b"upstream response"))))
        });
        hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .await
            .unwrap();
    });

    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let private_key = certificate.signing_key.serialize_pem();
    let key_payload = private_key.lines().nth(1).unwrap().to_string();
    let site = Site {
        id: "inline-tls-test".to_string(),
        tls_cert_content: certificate.cert.pem(),
        tls_key_content: private_key,
        header_config: Some(HeaderConfig {
            extra_headers: vec![HeaderKV {
                key: "X-Fixture".to_string(),
                value: CUSTOM_HEADER_VALUE.to_string(),
            }],
        }),
        request_handlers: vec![RequestHandler {
            url_match: vec!["/proxy".to_string()],
            processor: Processor::Proxy(ProxyProcessor {
                upstream_servers: vec![format!("http://{upstream_address}")],
                health_check_path: String::new(),
                ..ProxyProcessor::new()
            }),
            ..RequestHandler::new()
        }],
        ..Site::new()
    };
    let sites = get_site_manager();
    sites.create_site(site).unwrap();
    sites.change_relationship("inline-tls-test", &public_binding.id, true).unwrap();

    let access_logger = tokio::spawn(AccessLogBuffer::start_flushing_thread(get_access_logging().clone()));
    let admin = tokio::spawn(tcp_connection_handler(Arc::new(BindingRuntime::new(admin_binding)), Arc::new(admin_listener)));
    let public = tokio::spawn(tcp_connection_handler(Arc::new(BindingRuntime::new(public_binding)), Arc::new(public_listener)));

    let login = Request::post(format!("/login?token={QUERY_VALUE}"))
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(serde_json::json!({"username": "log-test", "password": PASSWORD}).to_string())))
        .unwrap();
    let (status, headers) = request(admin_address, login).await;
    assert_eq!(status, StatusCode::OK);
    let session = cookie_value(&headers, "__Host-gruxi_admin_session");
    let csrf = cookie_value(&headers, "__Host-gruxi_admin_csrf");

    let malformed_login = Request::post("/login")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(serde_json::json!(MALFORMED_LOGIN_VALUE).to_string())))
        .unwrap();
    assert_eq!(request(admin_address, malformed_login).await.0, StatusCode::UNAUTHORIZED);

    let auth_headers = [
        (header::COOKIE, format!("__Host-gruxi_admin_session={session}; __Host-gruxi_admin_csrf={csrf}; fixture={COOKIE_VALUE}")),
        (header::AUTHORIZATION, format!("Bearer {session}")),
    ];
    for (name, value) in auth_headers {
        let authenticated = Request::get("/operation-mode").header(header::HOST, "localhost").header(name, value).body(Full::default()).unwrap();
        assert_eq!(request(admin_address, authenticated).await.0, StatusCode::OK);
    }

    let rejected = Request::builder()
        .method("INVALID")
        .uri("/")
        .header(header::HOST, "localhost")
        .header(header::COOKIE, format!("fixture={COOKIE_VALUE}"))
        .body(Full::default())
        .unwrap();
    assert_eq!(request(admin_address, rejected).await.0, StatusCode::NOT_IMPLEMENTED);

    let proxied = Request::get(format!("/proxy?token={QUERY_VALUE}"))
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {AUTHORIZATION_VALUE}"))
        .body(Full::default())
        .unwrap();
    let (status, headers) = request(public_address, proxied).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers["x-fixture"] == CUSTOM_HEADER_VALUE);
    upstream.await.unwrap();

    let unmatched = Request::get(format!("/unmatched?token={QUERY_VALUE}")).header(header::HOST, "localhost").body(Full::default()).unwrap();
    assert_eq!(request(public_address, unmatched).await.0, StatusCode::NOT_FOUND);

    admin.abort();
    public.abort();
    get_trigger_handler().run_shutdown_trigger_synchronous();
    timeout(Duration::from_secs(5), access_logger).await.unwrap().unwrap();
    let buffered_log = SYS_LOG.read().unwrap().buffered_log.clone();
    buffered_log.flush(true).await;

    let diagnostics = fs::read_to_string("logs/gruxi.log").unwrap();
    for message in [
        "Received request: method=POST, version=HTTP/1.1, path=/login",
        "Responding with: status=200",
        "Failed to parse login request: Data at line",
        "id: \"inline-tls-test\", has_inline_tls_key: true",
        "Unsupported HTTP method for request",
        "Forwarding request to upstream server",
        "No request handler matched for URL path: /unmatched",
    ] {
        assert!(diagnostics.contains(message), "missing diagnostic: {message}");
    }
    let access_log = fs::read_to_string("logs/admin-portal-access.log").unwrap();
    assert!(access_log.contains("POST /login HTTP/1.1"));
    for (name, value) in [
        ("password", PASSWORD),
        ("malformed login body", MALFORMED_LOGIN_VALUE),
        ("session token", &session),
        ("CSRF token", &csrf),
        ("cookie value", COOKIE_VALUE),
        ("authorization value", AUTHORIZATION_VALUE),
        ("query value", QUERY_VALUE),
        ("custom header value", CUSTOM_HEADER_VALUE),
        ("inline TLS key", &key_payload),
    ] {
        assert!(!diagnostics.contains(value), "diagnostic log contains {name}");
        assert!(!access_log.contains(value), "access log contains {name}");
    }
}
