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
        self.read_at_most(request, self.bytes).await
    }

    pub(crate) async fn read_at_most(
        &self,
        request: Request,
        limit: u32,
    ) -> Result<(Bytes, OwnedSemaphorePermit), StatusCode> {
        let bytes = size_to_reserve(request.body().size_hint().upper(), limit)?;
        let mut reservation = Arc::clone(&self.free)
            .acquire_many_owned(bytes)
            .await
            .expect("the budget is never closed");
        let body = timeout(READ_LIMIT, buffer(request.into_body(), bytes as usize))
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)??;
        let unused = reservation.num_permits() - body.len();
        drop(reservation.split(unused));
        Ok((body, reservation))
    }
}

fn size_to_reserve(length: Option<u64>, limit: u32) -> Result<u32, StatusCode> {
    let Some(length) = length else {
        return Ok(limit);
    };
    u32::try_from(length)
        .ok()
        .filter(|length| *length <= limit)
        .ok_or(StatusCode::PAYLOAD_TOO_LARGE)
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
    buffer.shrink_to_fit();
    Ok(buffer.into())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    use axum::Router;
    use axum::routing::post;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    const BOUND: Duration = Duration::from_secs(10);

    async fn read_in_chunks(budget: u32, chunks: &'static str) -> Result<Bytes, StatusCode> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let budget = Arc::new(BodyBudget::new(budget));
        let (read, mut results) = unbounded_channel();
        let handler = move |request: Request| {
            let (budget, read) = (Arc::clone(&budget), read.clone());
            async move {
                let body = budget.read(request).await.map(|(body, _)| body);
                read.send(body).unwrap();
            }
        };
        let app = Router::new().route("/", post(handler));
        tokio::spawn(async move { axum::serve(listener, app).await });
        std::thread::spawn(move || {
            let mut stream = TcpStream::connect(address).unwrap();
            let head = "POST / HTTP/1.1\r\nhost: router.invalid\r\ntransfer-encoding: chunked";
            let request = format!("{head}\r\n\r\n{chunks}0\r\n\r\n");
            stream.write_all(request.as_bytes()).unwrap();
            stream.set_read_timeout(Some(BOUND)).unwrap();
            let _ = stream.read(&mut [0; 1]);
        });
        timeout(BOUND, results.recv())
            .await
            .expect("timed out: the read")
            .unwrap()
    }

    #[tokio::test]
    async fn a_body_without_a_length_is_read_up_to_the_budget_over_all_its_chunks() {
        let fitting = read_in_chunks(4, "1\r\na\r\n3\r\nbcd\r\n").await;
        let over = read_in_chunks(4, "4\r\nabcd\r\n1\r\ne\r\n").await;

        assert_eq!(fitting, Ok(Bytes::from("abcd")));
        assert_eq!(over, Err(StatusCode::PAYLOAD_TOO_LARGE));
    }
}
