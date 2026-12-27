use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub struct LookupRequest {
    pub path: String,
    pub token: String,
}

type Respond = Box<dyn Fn(&str) -> Option<(StatusCode, String)> + Send + Sync>;

struct ServerState {
    respond: Respond,
    received: UnboundedSender<LookupRequest>,
    release: Option<Arc<Notify>>,
}

pub struct FakeWuzApiServer;

impl FakeWuzApiServer {
    pub async fn start(
        respond: impl Fn(&str) -> Option<(StatusCode, String)> + Send + Sync + 'static,
    ) -> (Url, UnboundedReceiver<LookupRequest>) {
        Self::serve(Box::new(respond), None).await
    }

    pub async fn start_held(
        release: Arc<Notify>,
        respond: impl Fn(&str) -> Option<(StatusCode, String)> + Send + Sync + 'static,
    ) -> (Url, UnboundedReceiver<LookupRequest>) {
        Self::serve(Box::new(respond), Some(release)).await
    }

    async fn serve(
        respond: Respond,
        release: Option<Arc<Notify>>,
    ) -> (Url, UnboundedReceiver<LookupRequest>) {
        let (received, receiver) = unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake WuzAPI");
        let url = format!("http://{}/api/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let state = Arc::new(ServerState {
            respond,
            received,
            release,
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
    if let Some(release) = &state.release {
        release.notified().await;
    }
    match answer {
        Some(answer) => answer,
        None => std::future::pending().await,
    }
}
