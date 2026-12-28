use std::time::Duration;

use http::Uri;
use http_body_util::{BodyExt, Limited};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::debug;
use crate::http::client::http_client::get_http_client;

const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_SIZE: usize = 64 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct VersionCheck {
    pub should_update: bool,
    pub latest_version: Option<String>,
    pub message: Option<String>,
    pub critical_message: Option<String>,
}

#[derive(Deserialize)]
struct VersionCheckResponse {
    latest_version: String,
    update_available: bool,
    message: Option<String>,
    critical_message: Option<String>,
}

#[derive(Default)]
pub struct VersionChecker {
    result: RwLock<VersionCheck>,
}

impl VersionChecker {
    pub async fn result(&self) -> VersionCheck {
        self.result.read().await.clone()
    }

    pub async fn run(&self, shutdown: CancellationToken) {
        self.run_with_uri(version_check_uri(), shutdown).await;
    }

    async fn run_with_uri(&self, uri: Uri, shutdown: CancellationToken) {
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {}
            }

            tokio::select! {
                _ = shutdown.cancelled() => return,
                result = self.check(&uri) => {
                    if let Err(error) = result {
                        debug!("Version check failed: {}", error);
                    }
                }
            }
        }
    }

    async fn check(&self, uri: &Uri) -> Result<(), String> {
        let response = tokio::time::timeout(CHECK_TIMEOUT, async {
            let response = get_http_client().get_client(true).get(uri.clone()).await.map_err(|error| error.to_string())?;
            if !response.status().is_success() {
                return Err(format!("server returned HTTP {}", response.status()));
            }
            let body = Limited::new(response.into_body(), MAX_RESPONSE_SIZE).collect().await.map_err(|error| error.to_string())?.to_bytes();
            serde_json::from_slice::<VersionCheckResponse>(&body).map_err(|error| format!("invalid response: {error}"))
        })
        .await
        .map_err(|_| "request timed out".to_string())??;

        *self.result.write().await = VersionCheck {
            should_update: response.update_available,
            latest_version: Some(response.latest_version),
            message: response.message,
            critical_message: response.critical_message,
        };
        Ok(())
    }
}

fn version_check_uri() -> Uri {
    let version = urlencoding::encode(env!("CARGO_PKG_VERSION"));
    format!("https://gruxi.org/version-check/?v={version}").parse().expect("version check URL is valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, oneshot};

    const SUCCESS: &str = r#"{"current_version":"1.0.0","latest_version":"2.0.0","update_available":true,"message":"Important","critical_message":"Critical"}"#;

    async fn server(responses: Vec<(u16, String)>) -> (Uri, mpsc::UnboundedReceiver<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let uri = format!("http://{}/version-check/?v=1.0.0", listener.local_addr().unwrap()).parse().unwrap();
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let len = stream.read(&mut request).await.unwrap();
                sender.send(String::from_utf8_lossy(&request[..len]).into_owned()).unwrap();
                let response = format!("HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (uri, receiver)
    }

    #[tokio::test]
    async fn check_maps_response_and_replaces_cleared_notices() {
        assert_eq!(
            version_check_uri().to_string(),
            format!("https://gruxi.org/version-check/?v={}", urlencoding::encode(env!("CARGO_PKG_VERSION")))
        );
        let checker = VersionChecker::default();
        assert_eq!(
            serde_json::to_value(checker.result().await).unwrap(),
            serde_json::json!({"should_update": false, "latest_version": null, "message": null, "critical_message": null})
        );

        let (uri, mut requests) = server(vec![
            (200, SUCCESS.to_string()),
            (
                200,
                r#"{"current_version":"1.0.0","latest_version":"1.0.0","update_available":false,"message":null,"critical_message":null}"#.to_string(),
            ),
        ])
        .await;
        checker.check(&uri).await.unwrap();
        assert!(requests.recv().await.unwrap().starts_with("GET /version-check/?v=1.0.0 HTTP/1.1"));
        assert_eq!(
            serde_json::to_value(checker.result().await).unwrap(),
            serde_json::json!({"should_update": true, "latest_version": "2.0.0", "message": "Important", "critical_message": "Critical"})
        );

        checker.check(&uri).await.unwrap();
        assert_eq!(
            serde_json::to_value(checker.result().await).unwrap(),
            serde_json::json!({"should_update": false, "latest_version": "1.0.0", "message": null, "critical_message": null})
        );
    }

    #[tokio::test]
    async fn failed_checks_retain_the_last_success() {
        let checker = VersionChecker::default();
        let padded_success = format!("{}{}", SUCCESS, " ".repeat(MAX_RESPONSE_SIZE - SUCCESS.len()));
        let (uri, _requests) = server(vec![
            (200, padded_success.clone()),
            (503, "unavailable".to_string()),
            (200, "invalid json".to_string()),
            (200, format!("{padded_success} ")),
        ])
        .await;
        checker.check(&uri).await.unwrap();
        let last_success = checker.result().await;
        for expected in ["HTTP 503", "invalid response", "length limit exceeded", ""] {
            let error = checker.check(&uri).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert_eq!(checker.result().await, last_success);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_response_times_out() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let uri = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
        let (sent, received) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            stream.read(&mut request).await.unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nx").await.unwrap();
            sent.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let check = tokio::spawn(async move { VersionChecker::default().check(&uri).await });
        received.await.unwrap();
        tokio::time::advance(CHECK_TIMEOUT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!check.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(check.await.unwrap().unwrap_err(), "request timed out");
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn checks_immediately_then_every_twelve_hours_and_stops_on_shutdown() {
        let (uri, mut requests) = server(vec![(200, SUCCESS.to_string()), (200, SUCCESS.to_string()), (200, SUCCESS.to_string())]).await;
        let checker = Arc::new(VersionChecker::default());
        let shutdown = CancellationToken::new();
        let task = tokio::spawn({
            let checker = checker.clone();
            let shutdown = shutdown.clone();
            async move { checker.run_with_uri(uri, shutdown).await }
        });

        requests.recv().await.unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
            if checker.result().await.should_update {
                break;
            }
        }
        assert!(checker.result().await.should_update);
        tokio::time::advance(CHECK_INTERVAL - Duration::from_secs(1)).await;
        assert!(requests.try_recv().is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
        requests.recv().await.unwrap();
        shutdown.cancel();
        task.await.unwrap();
        tokio::time::advance(CHECK_INTERVAL).await;
        assert!(requests.try_recv().is_err());
    }
}
