use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub struct LookupRequest {
    pub path: String,
    pub token: String,
}

type Respond = Box<dyn Fn(&str) -> Option<(StatusCode, String)> + Send + Sync>;

struct ServerState {
    respond: Respond,
    received: UnboundedSender<LookupRequest>,
}

pub struct FakeWuzApiServer;

impl FakeWuzApiServer {
    pub async fn start(
        respond: impl Fn(&str) -> Option<(StatusCode, String)> + Send + Sync + 'static,
    ) -> (Url, UnboundedReceiver<LookupRequest>) {
        let (received, receiver) = unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake WuzAPI");
        let url = format!("http://{}/api/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let state = Arc::new(ServerState {
            respond: Box::new(respond),
            received,
        });
        let app = Router::new().fallback(handle).with_state(state);
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, receiver)
    }
}

async fn handle(
    State(state): State<Arc<ServerState>>,
    uri: Uri,
    headers: HeaderMap,
) -> (StatusCode, String) {
    let path = uri.path().to_owned();
    let answer = (state.respond)(&path);
    let token = headers
        .get("token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let _ = state.received.send(LookupRequest { path, token });
    match answer {
        Some(answer) => answer,
        None => std::future::pending().await,
    }
}
