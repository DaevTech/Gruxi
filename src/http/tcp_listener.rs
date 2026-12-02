use crate::{core::monitoring::get_monitoring_state, info, runtime::binding_manager::BindingRuntime, tls::http_tls::build_unified_tls_acceptor};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    select,
};

use crate::error::{
    gruxi_error::GruxiError,
    gruxi_error_enums::{GruxiErrorKind, GruxiRuntimeError},
};

use crate::http::handle_request::handle_request;
use crate::runtime::site_manager::get_site_manager;
use crate::http::http_util::add_standard_headers_to_response;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::{debug, error, trace};
use futures::FutureExt;
use hyper::Request;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::time::timeout;

const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub fn create_tcp_listener_with_retry(ip: IpAddr, port: u16) -> Result<TcpListener, GruxiError> {
    let addr = SocketAddr::new(ip, port);

    // Implement a simple retry mechanism
    let mut attempts = 0;
    let max_attempts = 5;
    let retry_delay = std::time::Duration::from_millis(100);

    loop {
        let listener = std::net::TcpListener::bind(addr).and_then(|l| {
            l.set_nonblocking(true)?;
            TcpListener::from_std(l)
        });

        match listener {
            Ok(listener) => {
                return Ok(listener);
            }
            Err(e) => {
                attempts += 1;
                if attempts >= max_attempts {
                    error!("Failed to bind to {} after {} attempts: {}", addr, attempts, e);
                    return Err(GruxiError::new_with_kind_only(GruxiErrorKind::Runtime(GruxiRuntimeError::BindingError(format!(
                        "Failed to bind to {} after {} attempts: {}",
                        addr, attempts, e
                    )))));
                }
                error!("Failed to bind to {}: {}. Retrying in {:?}...", addr, e, retry_delay);
                std::thread::sleep(retry_delay);
            }
        }
    }
}

async fn accept_tcp_stream(listener: &TcpListener) -> std::io::Result<(TcpStream, SocketAddr)> {
    let (stream, remote_addr) = listener.accept().await?;
    if let Err(err) = stream.set_nodelay(true) {
        debug!("Failed to set TCP_NODELAY for {}: {}", remote_addr, err);
    }
    Ok((stream, remote_addr))
}

pub async fn tcp_connection_handler(binding_runtime: Arc<BindingRuntime>, listener: Arc<TcpListener>) {
    let should_increment_connections_in_queue = !binding_runtime.binding.is_admin && !binding_runtime.binding.is_telemetry;

    if binding_runtime.binding.is_tls {
        let mut site_changes = get_site_manager().subscribe_changes();
        // Build unified TLS acceptor that handles both ACME and manual certificates
        let mut tls_acceptor = match build_unified_tls_acceptor(&binding_runtime.binding).await {
            Ok(result) => result,
            Err(e) => {
                error!("TLS setup failed for {}:{} => {}", binding_runtime.binding.ip, binding_runtime.binding.port, e);
                return;
            }
        };

        // Unified TLS accept loop
        loop {
            let local_binding_runtime = binding_runtime.clone();

            select! {
                biased;
                _ = local_binding_runtime.stop_binding_token.cancelled() => {
                    trace!("Binding stop signal received, stopping server on {}:{}", binding_runtime.binding.ip, binding_runtime.binding.port);
                    info!("Server stopped on {}:{}", binding_runtime.binding.ip, binding_runtime.binding.port);
                    break;
                },
                changed = site_changes.changed() => {
                    if changed.is_err() {
                        error!("Site change notifications stopped for binding {}", binding_runtime.binding.id);
                        break;
                    }
                    match build_unified_tls_acceptor(&binding_runtime.binding).await {
                        Ok(acceptor) => tls_acceptor = acceptor,
                        Err(e) => {
                            error!("TLS refresh failed for {}:{}: {}", binding_runtime.binding.ip, binding_runtime.binding.port, e);
                        }
                    }
                },
                result = accept_tcp_stream(&listener) => {
                    match result {
                        Ok((tcp_stream, remote_socket)) => {
                            let acceptor = tls_acceptor.clone();
                            let local_binding_runtime = local_binding_runtime.clone();

                            tokio::spawn(async move {
                                let handshake = select! {
                                    _ = local_binding_runtime.stop_binding_token.cancelled() => return,
                                    result = timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(tcp_stream)) => result,
                                };
                                let tls_stream = match handshake {
                                    Ok(Ok(tls_stream)) => tls_stream,
                                    Ok(Err(err)) => {
                                        debug!("TLS handshake error: {:?}", err);
                                        return;
                                    }
                                    Err(_) => {
                                        debug!("TLS handshake timed out for {}", remote_socket);
                                        return;
                                    }
                                };
                                let io = TokioIo::new(tls_stream);
                                // Increment connections in queue when connection is ready to be served
                                if should_increment_connections_in_queue {
                                    get_monitoring_state().increment_connections_in_queue();
                                }

                                if let Err(panic) = std::panic::AssertUnwindSafe(serve_connection(io, local_binding_runtime, remote_socket)).catch_unwind().await {
                                    handle_connection_panic(panic);
                                }

                                // Decrement when connection is fully handled
                                if should_increment_connections_in_queue {
                                    get_monitoring_state().decrement_connections_in_queue();
                                }
                            });
                        }
                        Err(err) => {
                            debug!("Failed to accept connection: {:?}", err);
                        }
                    }
                }
            };
        }
    } else {
        loop {
            let local_binding_runtime = binding_runtime.clone();

            select! {
                biased;
                _ = local_binding_runtime.stop_binding_token.cancelled() => {
                    trace!("Binding stop signal received, stopping server on {}:{}", binding_runtime.binding.ip, binding_runtime.binding.port);
                    info!("Server stopped on {}:{}", binding_runtime.binding.ip, binding_runtime.binding.port);
                    break;
                },
                result = accept_tcp_stream(&listener) => {
                    match result {
                        Ok((tcp_stream, remote_socket)) => {
                            let io = TokioIo::new(tcp_stream);
                            let local_binding_runtime = local_binding_runtime.clone();

                            tokio::spawn(async move {
                                // Increment connections in queue when connection is ready to be served
                                if should_increment_connections_in_queue {
                                    get_monitoring_state().increment_connections_in_queue();
                                }

                                if let Err(panic) = std::panic::AssertUnwindSafe(serve_connection(io, local_binding_runtime.clone(), remote_socket)).catch_unwind().await {
                                    handle_connection_panic(panic);
                                }

                                // Decrement when connection is fully handled
                                if should_increment_connections_in_queue {
                                    get_monitoring_state().decrement_connections_in_queue();
                                }
                            });
                        }
                        Err(err) => {
                            debug!("Failed to accept connection: {:?}", err);
                        }
                    }
                }
            };
        }
    }
}

fn handle_connection_panic(panic: Box<dyn std::any::Any + Send>) {
    let message = if let Some(s) = panic.downcast_ref::<&str>() {
        *s
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.as_str()
    } else {
        "Panic occured but payload is not a string"
    };
    error!(
        "Panic occurred in request handling while serving connection: {:?} - Please submit a bug with this information and message",
        message
    );
}

// Helper function to serve a connection (works for both TLS and non-TLS)
async fn serve_connection<S>(io: TokioIo<S>, binding_runtime: Arc<BindingRuntime>, remote_addr: SocketAddr)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let local_binding_runtime = binding_runtime.clone();
    let svc = service_fn(move |req: Request<Incoming>| {
        let binding_runtime = local_binding_runtime.clone();
        async move {
            // Count the request in monitoring, except for admin bindings
            if !binding_runtime.binding.is_admin && !binding_runtime.binding.is_telemetry {
                get_monitoring_state().increment_requests_served();
            }

            let mut gruxi_request = GruxiRequest::from_hyper(req);
            gruxi_request.set_tls_connection(binding_runtime.binding.is_tls);
            gruxi_request.set_remote_ip(remote_addr);
            let gruxi_response_result = handle_request(gruxi_request, binding_runtime).await;
            let mut response = match gruxi_response_result {
                Err(err) => {
                    error!("Error handling request from {:?}: {:?}", remote_addr, err);

                    GruxiResponse::new_empty_with_status(hyper::StatusCode::INTERNAL_SERVER_ERROR.as_u16())
                }
                Ok(response) => response,
            };

            // Add standard headers
            add_standard_headers_to_response(&mut response);

            debug!("Responding with: {:?}", response);

            // Convert gruxi_response to hyper response
            Ok::<_, std::convert::Infallible>(response.into_hyper())
        }
    });

    // Serve the connection and listen for shutdown signals
    let binding_runtime = binding_runtime.clone();
    let hard_connection_timeout = binding_runtime.config.load().hard_connection_timeout;
    let result = tokio::select! {
        res = timeout(hard_connection_timeout, binding_runtime.http_builder.serve_connection_with_upgrades(io, svc)) => res,
          _ = binding_runtime.stop_binding_token.cancelled() => return,
    };

    if result.is_err() {
        trace!("Connection timed out due to hard timeout");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::binding::Binding;
    use crate::runtime::binding_manager::BindingRuntimeConfiguration;
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
    use tokio::sync::oneshot;

    struct NotifyingIo {
        stream: DuplexStream,
        started: Option<oneshot::Sender<()>>,
    }

    impl AsyncRead for NotifyingIo {
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
            if let Some(started) = self.started.take() {
                let _ = started.send(());
            }
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for NotifyingIo {
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.stream).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }

    fn start_connection(runtime: Arc<BindingRuntime>) -> (DuplexStream, oneshot::Receiver<()>, tokio::task::JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(1024);
        let (started, ready) = oneshot::channel();
        let io = TokioIo::new(NotifyingIo { stream: server, started: Some(started) });
        let task = tokio::spawn(serve_connection(io, runtime, "127.0.0.1:12345".parse().unwrap()));
        (client, ready, task)
    }

    #[tokio::test]
    async fn http1_builder_times_out_incomplete_headers() {
        let mut runtime = BindingRuntime::new(
            Binding::new(),
            BindingRuntimeConfiguration {
                hard_connection_timeout: Duration::from_secs(10),
            },
        );
        runtime.http_builder.http1().header_read_timeout(Duration::from_millis(50));

        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n").await.unwrap();
        let service = service_fn(|_: Request<Incoming>| async { Ok::<_, std::convert::Infallible>(GruxiResponse::new_empty_with_status(200).into_hyper()) });
        let connection = runtime.http_builder.serve_connection_with_upgrades(TokioIo::new(server), service);
        let error = timeout(Duration::from_secs(2), connection).await.unwrap().unwrap_err();
        assert!(error.downcast_ref::<hyper::Error>().unwrap().is_timeout());
    }

    #[tokio::test]
    async fn accepted_stream_has_nodelay_enabled() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (stream, _) = accept_tcp_stream(&listener).await.unwrap();
        assert!(stream.nodelay().unwrap());
    }

    #[tokio::test]
    async fn tls_listener_closes_stalled_handshake() {
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = listener.local_addr().unwrap();
        let binding = Binding {
            ip: addr.ip().to_string(),
            port: addr.port(),
            is_tls: true,
            ..Binding::new()
        };
        let runtime = Arc::new(BindingRuntime::new(
            binding,
            BindingRuntimeConfiguration {
                hard_connection_timeout: Duration::from_secs(30),
            },
        ));
        let listener_task = tokio::spawn(tcp_connection_handler(Arc::clone(&runtime), listener));
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut buffer = [0];

        assert!(timeout(Duration::from_millis(100), client.read(&mut buffer)).await.is_err());
        let bytes_read = timeout(TLS_HANDSHAKE_TIMEOUT + Duration::from_secs(5), client.read(&mut buffer)).await.unwrap().unwrap();
        assert_eq!(bytes_read, 0);

        runtime.stop_binding_token.cancel();
        timeout(Duration::from_secs(1), listener_task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn binding_config_updated_timeout_applies_to_new_connections_only() {
        let runtime = Arc::new(BindingRuntime::new(
            Binding::new(),
            BindingRuntimeConfiguration {
                hard_connection_timeout: Duration::from_secs(10),
            },
        ));

        let (_old_client, old_ready, mut old_connection) = start_connection(Arc::clone(&runtime));
        timeout(Duration::from_secs(1), old_ready).await.unwrap().unwrap();
        runtime.config.store(Arc::new(BindingRuntimeConfiguration {
            hard_connection_timeout: Duration::from_millis(300),
        }));

        let (_new_client, new_ready, mut new_connection) = start_connection(Arc::clone(&runtime));
        timeout(Duration::from_secs(1), new_ready).await.unwrap().unwrap();
        assert!(timeout(Duration::from_millis(50), &mut new_connection).await.is_err());
        timeout(Duration::from_secs(2), new_connection).await.unwrap().unwrap();
        assert!(timeout(Duration::from_millis(100), &mut old_connection).await.is_err());

        runtime.stop_binding_token.cancel();
        timeout(Duration::from_secs(1), old_connection).await.unwrap().unwrap();
    }
}
