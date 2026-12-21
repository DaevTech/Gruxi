use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use futures::task::AtomicWaker;
use http::{HeaderMap, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use tokio::time::{Instant, Sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use super::{
    body_error::{BodyError, box_err},
    gruxi_response::GruxiResponse,
    idle_body::IdleBody,
};
use crate::config::server_settings::DEFAULT_GLOBAL_REQUEST_BODY_BUFFER_SIZE;
use crate::error::{gruxi_error::GruxiError, gruxi_error_enums::GruxiErrorKind};

pub(super) const UPLOAD_IDLE: Duration = Duration::from_secs(15);
pub(super) const UPLOAD_TOTAL: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestBodyError {
    Invalid,
    TooLarge,
    BudgetExhausted,
    Timeout,
}

impl RequestBodyError {
    pub fn status(self) -> StatusCode {
        match self {
            Self::Invalid => StatusCode::BAD_REQUEST,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::BudgetExhausted => StatusCode::SERVICE_UNAVAILABLE,
            Self::Timeout => StatusCode::REQUEST_TIMEOUT,
        }
    }

    pub(crate) fn response(self) -> GruxiResponse {
        GruxiResponse::new_empty_with_status(self.status().as_u16())
    }
}

impl std::fmt::Display for RequestBodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "invalid request body",
            Self::TooLarge => "request body exceeds size limit",
            Self::BudgetExhausted => "request body buffer capacity exhausted",
            Self::Timeout => "request body deadline expired",
        })
    }
}

impl std::error::Error for RequestBodyError {}

impl From<RequestBodyError> for GruxiError {
    fn from(error: RequestBodyError) -> Self {
        Self::new(GruxiErrorKind::HttpRequestValidation(error.status().as_u16()), error.to_string())
    }
}

pub(super) fn body_budget() -> &'static Arc<BodyBufferBudget> {
    static BODY_BUDGET: OnceLock<Arc<BodyBufferBudget>> = OnceLock::new();
    BODY_BUDGET.get_or_init(|| Arc::new(BodyBufferBudget::new(DEFAULT_GLOBAL_REQUEST_BODY_BUFFER_SIZE)))
}

pub(crate) fn set_body_buffer_budget(limit: u64) {
    body_budget().set_limit(limit);
}

pub(super) struct BodyBufferBudget {
    usage: Mutex<BufferUsage>,
}

struct BufferUsage {
    limit: u64,
    reserved: u64,
}

impl BodyBufferBudget {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            usage: Mutex::new(BufferUsage { limit, reserved: 0 }),
        }
    }

    fn set_limit(&self, limit: u64) {
        self.usage.lock().unwrap().limit = limit;
    }

    #[cfg(test)]
    pub(super) fn available_bytes(&self) -> u64 {
        let usage = self.usage.lock().unwrap();
        usage.limit.saturating_sub(usage.reserved)
    }
}

struct BufferReservation {
    budget: Arc<BodyBufferBudget>,
    bytes: u64,
}

impl BufferReservation {
    fn grow(&mut self, additional: u64) -> Result<(), RequestBodyError> {
        let mut usage = self.budget.usage.lock().unwrap();
        if additional > usage.limit.saturating_sub(usage.reserved) {
            return Err(RequestBodyError::BudgetExhausted);
        }
        usage.reserved += additional;
        self.bytes += additional;
        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.budget.usage.lock().unwrap().reserved -= bytes;
        self.bytes -= bytes;
    }
}

impl Drop for BufferReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.release(self.bytes);
        }
    }
}

struct BodyBuffer {
    data: Vec<u8>,
    reservation: BufferReservation,
}

impl AsRef<[u8]> for BodyBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl BodyBuffer {
    fn new(budget: &Arc<BodyBufferBudget>) -> Self {
        Self {
            data: Vec::new(),
            reservation: BufferReservation { budget: budget.clone(), bytes: 0 },
        }
    }

    fn append(&mut self, data: &[u8], max_size: usize) -> Result<(), RequestBodyError> {
        let needed = self.data.len().checked_add(data.len()).filter(|&size| size <= max_size).ok_or(RequestBodyError::TooLarge)?;
        if needed > self.data.capacity() {
            let capacity = needed.max(self.data.capacity().saturating_mul(2)).min(max_size);
            let increase = (capacity - self.data.capacity()) as u64;
            self.reservation.grow(increase)?;
            if self.data.try_reserve_exact(capacity - self.data.len()).is_err() {
                self.reservation.release(increase);
                return Err(RequestBodyError::BudgetExhausted);
            }
        }
        self.data.extend_from_slice(data);
        Ok(())
    }
}

pub(super) async fn collect(mut upload: UploadBody, max_size: u64, budget: &Arc<BodyBufferBudget>) -> Result<(Bytes, Option<HeaderMap>), RequestBodyError> {
    let max_size = usize::try_from(max_size).unwrap_or(usize::MAX);
    let mut buffer = BodyBuffer::new(budget);
    let mut trailers = None;
    while let Some(frame) = upload.frame().await {
        let frame = frame.map_err(|error| error.downcast_ref::<RequestBodyError>().copied().unwrap_or(RequestBodyError::Invalid))?;
        match frame.into_data() {
            Ok(data) => buffer.append(&data, max_size)?,
            Err(frame) => {
                if let Ok(headers) = frame.into_trailers() {
                    trailers.get_or_insert_with(HeaderMap::new).extend(headers);
                }
            }
        }
    }
    let bytes = if buffer.data.is_empty() { Bytes::new() } else { Bytes::from_owner(buffer) };
    Ok((bytes, trailers))
}

#[derive(Debug)]
pub(crate) struct UploadState {
    inner: Mutex<UploadInner>,
    finished: CancellationToken,
    failed: CancellationToken,
    waker: AtomicWaker,
}

#[derive(Debug)]
struct UploadInner {
    body: Option<IdleBody<Incoming>>,
    error: Option<RequestBodyError>,
}

impl UploadState {
    pub(crate) fn error(&self) -> Option<RequestBodyError> {
        self.inner.lock().unwrap().error
    }

    pub(crate) async fn wait_failed(&self) -> RequestBodyError {
        self.failed.cancelled().await;
        self.error().expect("upload failure signaled without an error")
    }

    fn expire(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.body.take().is_some() {
            inner.error = Some(RequestBodyError::Timeout);
            drop(inner);
            self.failed.cancel();
            self.finished.cancel();
            self.waker.wake();
        }
    }
}

pub(super) struct UploadBody {
    state: Arc<UploadState>,
    deadline: Instant,
    timer: Pin<Box<Sleep>>,
    remaining: u64,
    reported_error: bool,
}

impl UploadBody {
    pub(super) fn new(body: Incoming, idle: Duration, total: Duration, max_size: u64) -> Self {
        let deadline = Instant::now() + total;
        let body = Some(IdleBody::new(body, idle));
        Self {
            state: Arc::new(UploadState {
                inner: Mutex::new(UploadInner { body, error: None }),
                finished: CancellationToken::new(),
                failed: CancellationToken::new(),
                waker: AtomicWaker::new(),
            }),
            deadline,
            timer: Box::pin(sleep_until(deadline)),
            remaining: max_size,
            reported_error: false,
        }
    }

    pub(super) fn set_limit(&mut self, max_size: u64) {
        self.remaining = max_size;
    }

    pub(super) fn state(&self) -> Arc<UploadState> {
        self.state.clone()
    }

    pub(super) fn enforce_deadline_while_forwarding(&self) {
        let state = self.state.clone();
        let deadline = self.deadline;
        // Hyper can stop polling an upload while waiting for upstream capacity.
        tokio::spawn(async move {
            tokio::select! {
                _ = state.finished.cancelled() => {},
                _ = sleep_until(deadline) => state.expire(),
            }
        });
    }
}

impl Body for UploadBody {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        let this = &mut *self;
        this.state.waker.register(cx.waker());
        let mut inner = this.state.inner.lock().unwrap();
        let error = inner.error;
        let result = match &mut inner.body {
            Some(_) if this.timer.as_mut().poll(cx).is_ready() => Poll::Ready(Some(Err(RequestBodyError::Timeout))),
            Some(body) => Pin::new(body).poll_frame(cx).map(|frame| {
                frame.map(|frame| {
                    let frame = frame.map_err(|error| {
                        if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut) {
                            RequestBodyError::Timeout
                        } else {
                            RequestBodyError::Invalid
                        }
                    })?;
                    if let Some(data) = frame.data_ref() {
                        this.remaining = this.remaining.checked_sub(data.len() as u64).ok_or(RequestBodyError::TooLarge)?;
                    }
                    Ok(frame)
                })
            }),
            None if !this.reported_error => Poll::Ready(error.map(Err)),
            None => Poll::Ready(None),
        };
        if let Poll::Ready(frame) = &result {
            if let Some(Err(error)) = frame {
                inner.error = Some(*error);
                this.reported_error = true;
                inner.body = None;
                this.state.failed.cancel();
            }
            if frame.is_none() || inner.body.as_ref().is_none_or(Body::is_end_stream) {
                inner.body = None;
                this.state.finished.cancel();
                this.state.waker.take();
            }
        }
        result.map(|frame| frame.map(|frame| frame.map_err(box_err)))
    }

    fn is_end_stream(&self) -> bool {
        let inner = self.state.inner.lock().unwrap();
        inner.body.is_none() && (inner.error.is_none() || self.reported_error)
    }

    fn size_hint(&self) -> SizeHint {
        self.state.inner.lock().unwrap().body.as_ref().map_or_else(SizeHint::default, Body::size_hint)
    }
}

impl Drop for UploadBody {
    fn drop(&mut self) {
        self.state.inner.lock().unwrap().body = None;
        self.state.finished.cancel();
        self.state.waker.take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloned_body_bytes_keep_the_reservation_until_the_last_owner_drops() {
        let budget = Arc::new(BodyBufferBudget::new(4));
        let mut buffer = BodyBuffer::new(&budget);
        buffer.append(b"data", 8).unwrap();
        let bytes = Bytes::from_owner(buffer);
        let slice = bytes.slice(1..);
        drop(bytes);
        assert_eq!(budget.available_bytes(), 0);
        assert_eq!(BodyBuffer::new(&budget).append(b"x", 8), Err(RequestBodyError::BudgetExhausted));
        drop(slice);
        assert_eq!(budget.available_bytes(), 4);
    }

    #[test]
    fn buffer_budget_resizes_with_retained_body_bytes() {
        let budget = Arc::new(BodyBufferBudget::new(8));
        let mut first = BodyBuffer::new(&budget);
        first.append(b"data", 8).unwrap();
        let bytes = Bytes::from_owner(first);
        let mut second = BodyBuffer::new(&budget);

        budget.set_limit(2);
        assert_eq!(bytes, "data");
        assert_eq!(second.append(b"x", 8), Err(RequestBodyError::BudgetExhausted));
        budget.set_limit(5);
        second.append(b"x", 8).unwrap();
        assert_eq!(budget.available_bytes(), 0);

        budget.set_limit(3);
        drop(bytes);
        assert_eq!(budget.available_bytes(), 2);
        second.append(b"yz", 8).unwrap();
        assert_eq!(budget.available_bytes(), 0);
        drop(second);
        assert_eq!(budget.available_bytes(), 3);
    }
}
