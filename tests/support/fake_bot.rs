use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Clone, Copy)]
pub enum Behavior {
    Ok,
    Status(u16),
    FailThenOk { status: u16, failures: usize },
    Hang,
    Refuse,
}

pub struct ReceivedDelivery {
    pub delivery_id: String,
    pub signature: String,
    pub content_type: String,
    pub body: String,
}

struct BotState {
    behavior: Behavior,
    requests: AtomicUsize,
    received: UnboundedSender<ReceivedDelivery>,
}

pub struct FakeBot;

impl FakeBot {
    pub async fn start(behavior: Behavior) -> (Url, UnboundedReceiver<ReceivedDelivery>) {
        let (received, receiver) = unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake bot");
        let url = format!("http://{}/events", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        if matches!(behavior, Behavior::Refuse) {
            return (url, receiver);
        }
        let state = Arc::new(BotState {
            behavior,
            requests: AtomicUsize::new(0),
            received,
        });
        let app = Router::new().fallback(handle).with_state(state);
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, receiver)
    }
}

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn handle(
    State(state): State<Arc<BotState>>,
    headers: HeaderMap,
    body: String,
) -> StatusCode {
    let request = state.requests.fetch_add(1, Ordering::SeqCst);
    let _ = state.received.send(ReceivedDelivery {
        delivery_id: header(&headers, "x-delivery-id"),
        signature: header(&headers, "x-signature-sha256"),
        content_type: header(&headers, "content-type"),
        body,
    });
    match state.behavior {
        Behavior::Ok | Behavior::Refuse => StatusCode::OK,
        Behavior::Status(code) => status(code),
        Behavior::FailThenOk {
            status: code,
            failures,
        } if request < failures => status(code),
        Behavior::FailThenOk { .. } => StatusCode::OK,
        Behavior::Hang => std::future::pending().await,
    }
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).expect("a valid status code")
}
