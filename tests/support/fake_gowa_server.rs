use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::response::Response;
use reqwest::Url;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub type Answer = fn(&str) -> Response;

pub async fn start(answer: Answer) -> (Url, UnboundedReceiver<Request<String>>) {
    let (received, receiver) = unbounded_channel();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the fake GOWA");
    let url = format!("http://{}/api/", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let app = Router::new()
        .fallback(handle)
        .with_state((answer, received));
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, receiver)
}

async fn handle(
    State((answer, received)): State<(Answer, UnboundedSender<Request<String>>)>,
    request: Request,
) -> Response {
    let (head, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX)
        .await
        .expect("read the request body");
    let body = String::from_utf8(body.to_vec()).expect("the request body is text");
    let answer = answer(&head.uri.to_string());
    let _ = received.send(Request::from_parts(head, body));
    answer
}
