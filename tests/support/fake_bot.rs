use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub struct ReceivedDelivery {
    pub delivery_id: String,
    pub signature: String,
    pub content_type: String,
    pub body: String,
}

type Respond = Box<dyn Fn(usize) -> Option<StatusCode> + Send + Sync>;

struct BotState {
    respond: Respond,
    requests: AtomicUsize,
    received: UnboundedSender<ReceivedDelivery>,
}

pub struct FakeBot;

impl FakeBot {
    pub async fn start(
        respond: impl Fn(usize) -> Option<StatusCode> + Send + Sync + 'static,
    ) -> (Url, UnboundedReceiver<ReceivedDelivery>) {
        let (received, receiver) = unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake bot");
        let url = format!("http://{}/events", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let state = Arc::new(BotState {
            respond: Box::new(respond),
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
    match (state.respond)(request) {
        Some(status) => status,
        None => std::future::pending().await,
    }
}
