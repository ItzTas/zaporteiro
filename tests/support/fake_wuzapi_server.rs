use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

type Answer = Pin<Box<dyn Future<Output = (StatusCode, String)> + Send>>;
type Respond = Box<dyn Fn(&str, &str) -> Answer + Send + Sync>;

struct ServerState {
    respond: Respond,
    received: UnboundedSender<Request<String>>,
}

pub struct FakeWuzApiServer;

impl FakeWuzApiServer {
    pub async fn start<A>(
        respond: impl Fn(&str, &str) -> A + Send + Sync + 'static,
    ) -> (Url, UnboundedReceiver<Request<String>>)
    where
        A: Future<Output = (StatusCode, String)> + Send + 'static,
    {
        let (received, receiver) = unbounded_channel();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake WuzAPI");
        let url = format!("http://{}/api/", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let state = Arc::new(ServerState {
            respond: Box::new(move |path, body| Box::pin(respond(path, body))),
            received,
        });
        let app = Router::new().fallback(handle).with_state(state);
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, receiver)
    }
}

async fn handle(State(state): State<Arc<ServerState>>, request: Request) -> (StatusCode, String) {
    let (head, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX)
        .await
        .expect("read the request body");
    let body = String::from_utf8(body.to_vec()).expect("the request body is text");
    let answer = (state.respond)(head.uri.path(), &body);
    let _ = state.received.send(Request::from_parts(head, body));
    answer.await
}
