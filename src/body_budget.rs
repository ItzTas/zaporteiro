use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::StatusCode;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

const READ_LIMIT: Duration = Duration::from_secs(30);

pub(crate) struct BodyBudget {
    free: Arc<Semaphore>,
    bytes: u32,
}

impl BodyBudget {
    pub(crate) fn new(bytes: u32) -> Self {
        Self {
            free: Arc::new(Semaphore::new(bytes as usize)),
            bytes,
        }
    }

    pub(crate) async fn read(
        &self,
        request: Request,
    ) -> Result<(Bytes, OwnedSemaphorePermit), StatusCode> {
        let bytes = self.size_to_reserve(request.body().size_hint().upper())?;
        let reservation = Arc::clone(&self.free)
            .acquire_many_owned(bytes)
            .await
            .expect("the budget is never closed");
        let body = timeout(READ_LIMIT, buffer(request.into_body(), bytes as usize))
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)??;
        Ok((body, reservation))
    }

    fn size_to_reserve(&self, length: Option<u64>) -> Result<u32, StatusCode> {
        let Some(length) = length else {
            return Ok(self.bytes);
        };
        u32::try_from(length)
            .ok()
            .filter(|length| *length <= self.bytes)
            .ok_or(StatusCode::PAYLOAD_TOO_LARGE)
    }
}

async fn buffer(mut body: Body, size: usize) -> Result<Bytes, StatusCode> {
    let mut buffer = Vec::with_capacity(size);
    while let Some(frame) = poll_fn(|context| Pin::new(&mut body).poll_frame(context)).await {
        let Ok(data) = frame.map_err(|_| StatusCode::BAD_REQUEST)?.into_data() else {
            continue;
        };
        if data.len() > size - buffer.len() {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        buffer.extend_from_slice(&data);
    }
    Ok(buffer.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn without_length(body: &'static str) -> Request {
        Request::new(Body::from_stream(Body::from(body).into_data_stream()))
    }

    async fn read(budget: &BodyBudget, request: Request) -> Result<Bytes, StatusCode> {
        budget.read(request).await.map(|(body, _)| body)
    }

    #[tokio::test]
    async fn a_body_without_a_length_is_read_up_to_the_budget() {
        let budget = BodyBudget::new(4);

        let fitting = read(&budget, without_length("abcd")).await;
        let over = read(&budget, without_length("abcde")).await;

        assert_eq!(fitting, Ok(Bytes::from("abcd")));
        assert_eq!(over, Err(StatusCode::PAYLOAD_TOO_LARGE));
    }
}
