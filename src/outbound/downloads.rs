use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use http_body::{Frame, SizeHint};
use tokio::sync::mpsc::error::SendTimeoutError;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub(crate) const BODY_LIMIT: u32 = 64 * 1024;
const AT_ONCE: usize = 2;
const CHUNK: usize = 64 * 1024;

pub(crate) struct Downloads {
    free: Arc<Semaphore>,
    unread: Duration,
}

impl Downloads {
    pub(crate) fn new(unread: Duration) -> Self {
        Self {
            free: Arc::new(Semaphore::new(AT_ONCE)),
            unread,
        }
    }

    pub(super) async fn slot(&self) -> Slot {
        let permit = Arc::clone(&self.free)
            .acquire_owned()
            .await
            .expect("the slots are never closed");
        Slot {
            _permit: permit,
            unread: self.unread,
        }
    }
}

pub(super) struct Slot {
    _permit: OwnedSemaphorePermit,
    unread: Duration,
}

impl Slot {
    pub(super) fn answer(self, answer: Bytes) -> Body {
        let (sender, chunks) = channel(1);
        let remaining = answer.len() as u64;
        tokio::spawn(self.hand_over(answer, sender));
        Body::new(HandedOver { chunks, remaining })
    }

    async fn hand_over(self, answer: Bytes, sender: Sender<Bytes>) {
        for chunk in answer.chunks(CHUNK) {
            let copy = Bytes::copy_from_slice(chunk);
            match sender.send_timeout(copy, self.unread).await {
                Ok(()) => {}
                Err(SendTimeoutError::Closed(_)) => return,
                Err(SendTimeoutError::Timeout(_)) => {
                    tracing::warn!("download answer cut short: the client stopped taking it");
                    return;
                }
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the answer was cut short")]
struct CutShort;

struct HandedOver {
    chunks: Receiver<Bytes>,
    remaining: u64,
}

impl HttpBody for HandedOver {
    type Data = Bytes;
    type Error = CutShort;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, CutShort>>> {
        self.chunks.poll_recv(context).map(|chunk| match chunk {
            Some(chunk) => {
                self.remaining -= chunk.len() as u64;
                Some(Ok(Frame::data(chunk)))
            }
            None => (self.remaining > 0).then_some(Err(CutShort)),
        })
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}
