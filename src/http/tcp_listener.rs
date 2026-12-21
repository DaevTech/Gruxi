use crate::{info, network::connection_limit::ConnectionPermit, runtime::binding_manager::BindingRuntime, tls::http_tls::build_tls_acceptor_update};
use std::{
    future::Future,
    io::{self, IoSlice},
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    select,
    sync::watch,
};

use crate::error::{
    gruxi_error::GruxiError,
    gruxi_error_enums::{GruxiErrorKind, GruxiRuntimeError},
};

use crate::http::handle_request::handle_request;
use crate::http::http_util::add_standard_headers_to_response;
use crate::http::request_response::gruxi_request::GruxiRequest;
use crate::http::request_response::gruxi_response::GruxiResponse;
use crate::runtime::site_manager::get_site_manager;
use crate::{debug, error, trace, warn};
use futures::FutureExt;
use hyper::Request;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::time::{Sleep, sleep, timeout};

const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNSTREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(90);
const INITIAL_ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
const MAX_ACCEPT_BACKOFF: Duration = Duration::from_secs(5);

// Wrap the TCP stream below TLS so partial writes of encrypted data count as progress.
struct WriteTimeoutIo<S> {
    stream: S,
    stall_timer: Option<Pin<Box<Sleep>>>,
    _permits: Option<(ConnectionPermit, ConnectionPermit)>,
}

impl<S> WriteTimeoutIo<S> {
    fn new(stream: S, permits: Option<(ConnectionPermit, ConnectionPermit)>) -> Self {
        Self { stream, stall_timer: None, _permits: permits }
    }

    fn track_write(&mut self, cx: &mut Context<'_>, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        match result {
            Poll::Ready(Ok(written)) if written > 0 => {
                self.stall_timer = None;
                result
            }
            Poll::Pending => {
                let timer = self.stall_timer.get_or_insert_with(|| Box::pin(sleep(DOWNSTREAM_WRITE_TIMEOUT)));
                if timer.as_mut().poll(cx).is_ready() {
                    trace!("Downstream TCP write stalled");
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "downstream TCP write stalled")));
                }
                Poll::Pending
            }
            _ => result,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteTimeoutIo<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WriteTimeoutIo<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.track_write(cx, result)
    }

    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.track_write(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    // TCP has no userspace write buffer to flush.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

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
    let mut accept_backoff = INITIAL_ACCEPT_BACKOFF;
    if binding_runtime.binding.is_tls {
        let mut site_changes = get_site_manager().subscribe_changes();
        // Build unified TLS acceptor that handles both ACME and manual certificates
        let tls_acceptor = loop {
            let result = select! {
                _ = binding_runtime.stop_binding_token.cancelled() => return,
                result = build_tls_acceptor_update(&binding_runtime.binding, None) => result,
            };
            match result {
                Ok(acceptor) => break acceptor,
                Err(error) => {
                    error!("TLS setup failed for {}:{} => {}", binding_runtime.binding.ip, binding_runtime.binding.port, error);
                    binding_runtime.set_tls_resolver(Err(error.to_string()));
                    select! {
                        _ = binding_runtime.stop_binding_token.cancelled() => return,
                        changed = site_changes.changed() => {
                            if changed.is_err() {
                                error!("Site change notifications stopped for binding {}", binding_runtime.binding.id);
                                return;
                            }
                        }
                        _ = sleep(Duration::from_secs(10)) => {}
                    }
                }
            }
        };

        binding_runtime.set_tls_resolver(Ok(tls_acceptor.resolver.clone()));
        let (acceptor_updates, tls_acceptor) = watch::channel(tls_acceptor);
        let refresh_runtime = binding_runtime.clone();
        tokio::spawn(async move {
            let mut retry = acceptor_updates.borrow().needs_retry();
            loop {
                select! {
                    _ = refresh_runtime.stop_binding_token.cancelled() => break,
                    _ = acceptor_updates.closed() => break,
                    changed = site_changes.changed() => {
                        if changed.is_err() {
                            error!("Site change notifications stopped for binding {}", refresh_runtime.binding.id);
                            break;
                        }
                    }
                    _ = sleep(Duration::from_secs(10)), if retry => {}
                }
                let previous = acceptor_updates.borrow().resolver.clone();
                let result = select! {
                    _ = refresh_runtime.stop_binding_token.cancelled() => break,
                    _ = acceptor_updates.closed() => break,
                    result = build_tls_acceptor_update(&refresh_runtime.binding, Some(&previous)) => result,
                };
                match result {
                    Ok(acceptor) => {
                        retry = acceptor.needs_retry();
                        refresh_runtime.set_tls_resolver(Ok(acceptor.resolver.clone()));
                        if acceptor_updates.send(acceptor).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        error!("TLS refresh failed for {}:{}: {}", refresh_runtime.binding.ip, refresh_runtime.binding.port, e);
                        refresh_runtime.set_tls_resolver(Err(format!("TLS refresh failed: {e}")));
                        retry = true;
                    }
                }
            }
        });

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
                result = accept_tcp_stream(&listener) => {
                    match result {
                        Ok((tcp_stream, remote_socket)) => {
                            accept_backoff = INITIAL_ACCEPT_BACKOFF;
                            let Some(permits) = local_binding_runtime.try_admit_connection() else {
                                continue;
                            };
                            let acceptor = tls_acceptor.borrow().acceptor.clone();
                            let local_binding_runtime = local_binding_runtime.clone();

                            tokio::spawn(async move {
                                let handshake = select! {
                                    _ = local_binding_runtime.stop_binding_token.cancelled() => return,
                                    result = timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(WriteTimeoutIo::new(tcp_stream, Some(permits)))) => result,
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

                                // Check if the connection is using the ACME TLS-ALPN protocol and return early if it is
                                if tls_stream.get_ref().1.alpn_protocol() == Some(rustls_acme::acme::ACME_TLS_ALPN_NAME) {
                                    return;
                                }

                                let io = TokioIo::new(tls_stream);
                                if let Err(panic) = std::panic::AssertUnwindSafe(serve_connection(io, local_binding_runtime.clone(), remote_socket)).catch_unwind().await {
                                    handle_connection_panic(panic);
                                }
                            });
                        }
                        Err(err) => {
                            if wait_after_accept_error(&binding_runtime, &mut accept_backoff, err).await {
                                break;
                            }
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
                            accept_backoff = INITIAL_ACCEPT_BACKOFF;
                            let Some(permits) = local_binding_runtime.try_admit_connection() else {
                                continue;
                            };
                            let io = TokioIo::new(WriteTimeoutIo::new(tcp_stream, Some(permits)));
                            let local_binding_runtime = local_binding_runtime.clone();

                            tokio::spawn(async move {
                                if let Err(panic) = std::panic::AssertUnwindSafe(serve_connection(io, local_binding_runtime.clone(), remote_socket)).catch_unwind().await {
                                    handle_connection_panic(panic);
                                }
                            });
                        }
                        Err(err) => {
                            if wait_after_accept_error(&binding_runtime, &mut accept_backoff, err).await {
                                break;
                            }
                        }
                    }
                }
            };
        }
    }
}

async fn wait_after_accept_error(runtime: &BindingRuntime, backoff: &mut Duration, error: io::Error) -> bool {
    warn!("Failed to accept connection on {}:{}. Retrying in {:?}: {}", runtime.binding.ip, runtime.binding.port, backoff, error);
    select! {
        _ = runtime.stop_binding_token.cancelled() => true,
        _ = sleep(*backoff) => {
            *backoff = (*backoff * 2).min(MAX_ACCEPT_BACKOFF);
            false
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
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let local_binding_runtime = binding_runtime.clone();
    let svc = service_fn(move |req: Request<Incoming>| {
        let binding_runtime = local_binding_runtime.clone();
        async move {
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

            debug!("Responding with: status={}, body_size_hint={}", response.get_status(), response.get_body_size());

            // Convert gruxi_response to hyper response
            Ok::<_, std::convert::Infallible>(response.into_hyper())
        }
    });

    tokio::select! {
        _ = binding_runtime.http_builder.serve_connection_with_upgrades(io, svc) => {},
        _ = binding_runtime.stop_binding_token.cancelled() => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::binding::Binding;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn accept_error_retries_back_off_and_can_be_cancelled() {
        let runtime = BindingRuntime::new(Binding::new());
        let mut backoff = INITIAL_ACCEPT_BACKOFF;
        for expected in [200, 400, 800, 1600, 3200, 5000, 5000] {
            let start = tokio::time::Instant::now();
            let delay = backoff;
            assert!(!wait_after_accept_error(&runtime, &mut backoff, io::ErrorKind::Other.into()).await);
            assert!(start.elapsed() >= delay);
            assert_eq!(backoff, Duration::from_millis(expected));
        }

        runtime.stop_binding_token.cancel();
        let start = tokio::time::Instant::now();
        assert!(wait_after_accept_error(&runtime, &mut backoff, io::ErrorKind::Other.into()).await);
        assert!(start.elapsed() < backoff);
    }

    #[tokio::test]
    async fn http1_builder_times_out_incomplete_headers() {
        let mut runtime = BindingRuntime::new(Binding::new());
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

    #[tokio::test(start_paused = true)]
    async fn tls_listener_closes_stalled_handshake() {
        let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
        let addr = listener.local_addr().unwrap();
        let binding = Binding {
            ip: addr.ip().to_string(),
            port: addr.port(),
            is_tls: true,
            max_connections: 1,
            ..Binding::new()
        };
        let runtime = Arc::new(BindingRuntime::new(binding));
        let listener_task = tokio::spawn(tcp_connection_handler(Arc::clone(&runtime), listener));
        let mut client = TcpStream::connect(addr).await.unwrap();
        let mut buffer = [0];

        assert!(timeout(Duration::from_millis(100), client.read(&mut buffer)).await.is_err());
        assert!(runtime.try_admit_connection().is_none());
        let bytes_read = timeout(TLS_HANDSHAKE_TIMEOUT + Duration::from_secs(5), client.read(&mut buffer)).await.unwrap().unwrap();
        assert_eq!(bytes_read, 0);
        assert!(runtime.try_admit_connection().is_some());

        runtime.stop_binding_token.cancel();
        timeout(Duration::from_secs(1), listener_task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn upgraded_transport_holds_its_connection_permits_until_drop() {
        let runtime = BindingRuntime::new(Binding { max_connections: 1, ..Binding::new() });
        let permits = runtime.try_admit_connection().unwrap();
        let (mut client, server) = tokio::io::duplex(512);
        let (send_upgrade, mut upgrades) = tokio::sync::mpsc::channel(1);
        let service = service_fn(move |mut request: Request<Incoming>| {
            let send_upgrade = send_upgrade.clone();
            async move {
                send_upgrade.send(hyper::upgrade::on(&mut request)).await.unwrap();
                let mut response = GruxiResponse::new_empty_with_status(101);
                response.headers_mut().insert(hyper::header::CONNECTION, http::HeaderValue::from_static("upgrade"));
                response.headers_mut().insert(hyper::header::UPGRADE, http::HeaderValue::from_static("websocket"));
                Ok::<_, std::convert::Infallible>(response.into_hyper())
            }
        });
        let mut connection = std::pin::pin!(runtime.http_builder.serve_connection_with_upgrades(TokioIo::new(WriteTimeoutIo::new(server, Some(permits))), service));
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n").await.unwrap();
        timeout(Duration::from_secs(2), &mut connection).await.unwrap().unwrap();
        let transport = upgrades.recv().await.unwrap().await.unwrap();
        assert!(runtime.try_admit_connection().is_none());
        drop(transport);
        assert!(runtime.try_admit_connection().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_download_completes_past_the_old_connection_deadline() {
        use http_body_util::Full;
        use hyper::{Response, body::Bytes};
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::time::Instant;

        let runtime = BindingRuntime::new(Binding::new());
        let (client, server) = tokio::io::duplex(256);
        let mut client = BufReader::new(client);
        let task = tokio::spawn(async move {
            let service = service_fn(|_: Request<Incoming>| async { Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from_static(&[b'x'; 1024])))) });
            runtime.http_builder.serve_connection_with_upgrades(TokioIo::new(WriteTimeoutIo::new(server, None)), service).await
        });

        let started = Instant::now();
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
        let mut line = String::new();
        client.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("HTTP/1.1 200"));
        loop {
            line.clear();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }

        for _ in 0..8 {
            sleep(Duration::from_secs(15)).await;
            let mut chunk = [0; 128];
            client.read_exact(&mut chunk).await.unwrap();
            assert_eq!(chunk, [b'x'; 128]);
        }
        assert!(started.elapsed() > DOWNSTREAM_WRITE_TIMEOUT);

        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut second_response = Vec::new();
        client.read_to_end(&mut second_response).await.unwrap();
        assert!(second_response.starts_with(b"HTTP/1.1 200"));
        assert!(second_response.ends_with(&[b'x'; 1024]));
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_downstream_write_times_out() {
        let (_client, server) = tokio::io::duplex(1);
        let mut server = WriteTimeoutIo::new(server, None);
        server.write_all(b"x").await.unwrap();

        let mut write = std::pin::pin!(server.write_all(b"y"));
        assert!(timeout(DOWNSTREAM_WRITE_TIMEOUT / 2, &mut write).await.is_err());
        assert_eq!(timeout(DOWNSTREAM_WRITE_TIMEOUT, write).await.unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
