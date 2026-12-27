use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub type Received = (HeaderMap, String);

struct BotState {
    respond: fn(usize) -> StatusCode,
    requests: AtomicUsize,
    received: UnboundedSender<Received>,
    release: Arc<Semaphore>,
}

pub struct HeldBot {
    pub url: Url,
    pub received: UnboundedReceiver<Received>,
    release: Arc<Semaphore>,
}

impl HeldBot {
    pub async fn start(respond: fn(usize) -> StatusCode) -> Self {
        let (sender, received) = unbounded_channel();
        let release = Arc::new(Semaphore::new(0));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the held bot");
        let url = format!("http://{}/events", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let state = Arc::new(BotState {
            respond,
            requests: AtomicUsize::new(0),
            received: sender,
            release: release.clone(),
        });
        let app = Router::new().fallback(handle).with_state(state);
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            url,
            received,
            release,
        }
    }

    pub fn release(&self) {
        self.release.add_permits(Semaphore::MAX_PERMITS / 2);
    }
}

async fn handle(
    State(state): State<Arc<BotState>>,
    headers: HeaderMap,
    body: String,
) -> StatusCode {
    let request = state.requests.fetch_add(1, Ordering::SeqCst);
    let _ = state.received.send((headers, body));
    state.release.acquire().await.unwrap().forget();
    (state.respond)(request)
}
