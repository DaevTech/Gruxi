use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use hyper::body::{Body, Bytes, Frame, SizeHint};
use tokio::time::{Sleep, sleep};

use super::body_error::BodyError;

pub(crate) struct IdleBody<B> {
    body: Option<B>,
    idle: Duration,
    timer: Option<Pin<Box<Sleep>>>,
    cancellation: Option<Pin<Box<dyn Future<Output = BodyError> + Send + Sync>>>,
}

impl<B> std::fmt::Debug for IdleBody<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdleBody").field("idle", &self.idle).finish_non_exhaustive()
    }
}

impl<B> IdleBody<B> {
    pub(crate) fn new(body: B, idle: Duration) -> Self {
        Self {
            body: Some(body),
            idle,
            timer: None,
            cancellation: None,
        }
    }

    pub(crate) fn cancel_on(mut self, future: impl Future<Output = BodyError> + Send + Sync + 'static) -> Self {
        self.cancellation = Some(Box::pin(future));
        self
    }
}

impl<B> Body for IdleBody<B>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: Into<BodyError>,
{
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BodyError>>> {
        let this = &mut *self;
        let Some(body) = &mut this.body else { return Poll::Ready(None) };
        if let Some(cancel) = &mut this.cancellation
            && let Poll::Ready(error) = cancel.as_mut().poll(cx)
        {
            this.body = None;
            return Poll::Ready(Some(Err(error)));
        }
        if let Some(timer) = &mut this.timer
            && timer.as_mut().poll(cx).is_ready()
        {
            this.body = None;
            this.timer = None;
            return Poll::Ready(Some(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out waiting for body data").into())));
        }
        let result = Pin::new(&mut *body).poll_frame(cx);
        match &result {
            Poll::Ready(None | Some(Err(_))) => {
                this.body = None;
                this.timer = None;
            }
            Poll::Ready(Some(Ok(frame))) if frame.data_ref().is_some_and(|data| !data.is_empty()) || body.is_end_stream() => {
                // Start the next wait when the caller asks for another frame.
                this.timer = None;
            }
            _ => {
                let timer = this.timer.get_or_insert_with(|| Box::pin(sleep(this.idle)));
                let _ = timer.as_mut().poll(cx);
            }
        }
        result.map(|frame| frame.map(|frame| frame.map_err(Into::into)))
    }

    fn is_end_stream(&self) -> bool {
        self.body.as_ref().is_none_or(Body::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.body.as_ref().map_or_else(|| SizeHint::with_exact(0), Body::size_hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::{BodyExt, StreamBody};
    use tokio::{sync::mpsc, time::advance};
    use tokio_stream::wrappers::ReceiverStream;

    #[tokio::test(start_paused = true)]
    async fn upstream_idle_timeout_drops_the_body_and_ignores_downstream_backpressure() {
        let (sender, receiver) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(1);
        let mut body = IdleBody::new(StreamBody::new(ReceiverStream::new(receiver)), Duration::from_secs(5));
        sender.send(Ok(Frame::data(Bytes::from_static(b"first")))).await.unwrap();
        assert_eq!(body.frame().await.unwrap().unwrap().into_data().unwrap(), "first");

        // The downstream is busy with its first frame and is not polling the body.
        advance(Duration::from_secs(10)).await;
        sender.send(Ok(Frame::data(Bytes::from_static(b"second")))).await.unwrap();
        assert_eq!(body.frame().await.unwrap().unwrap().into_data().unwrap(), "second");

        let start = tokio::time::Instant::now();
        let error = body.frame().await.unwrap().unwrap_err();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_secs(5));
        assert!(sender.is_closed());
        assert!(body.frame().await.is_none());
    }
}
