#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/harness.rs"]
mod harness;
#[path = "support/raw_client.rs"]
mod raw_client;
#[path = "support/revocations.rs"]
mod revocations;
#[path = "support/unread_client.rs"]
mod unread_client;

use std::future::{Future, ready};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::{Semaphore, oneshot};
use tokio::time::{Instant, sleep, timeout};
use zaporteiro::app::{ConnectionLimits, DownloadSettings, serve};
use zaporteiro::model::{AccountId, BotId};
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::rules::{RawOperation, RawPermission};

use harness::{Answer, BOUND, Harness, LIMITS};
use raw_client::{Client, Server};
use unread_client::Unread;

const COMMANDS: &str = "/v1/accounts/main/commands";
const RAW_DOWNLOAD: &str = "/v1/accounts/main/raw/chat/downloadimage";
const GROUP: &str = "120363000000000000@g.us";
const MEDIA_LIMIT: u64 = 48 * 1024 * 1024;
const DOWNLOAD_BODY_LIMIT: usize = 64 * 1024;
const LARGE: usize = 16 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(1);
const UNREAD_CONNECTION: Duration = Duration::from_secs(4);
const NEVER_IN_A_TEST: Duration = Duration::from_secs(600);

fn downloaded(length: usize) -> (StatusCode, String) {
    let data = format!("data:image/png;base64,{}", "A".repeat(length));
    let data = json!({"Mimetype": "image/png", "Data": data});
    let body = json!({"code": 200, "success": true, "data": data});
    (StatusCode::OK, body.to_string())
}

fn small_download(_path: &str, _body: &str) -> (StatusCode, String) {
    downloaded(8)
}

fn sent_text() -> (StatusCode, String) {
    let data = json!({"Details": "Sent", "Id": "3EB0SENT", "Timestamp": 1_700_000_000});
    let body = json!({"code": 200, "success": true, "data": data});
    (StatusCode::OK, body.to_string())
}

fn text() -> String {
    json!({"sendText": {"chat": {"id": GROUP}, "text": "hello there"}}).to_string()
}

fn padded(body: String, length: usize) -> String {
    let spaces = " ".repeat(length - body.len());
    body + &spaces
}

fn failing(_path: &str, _body: &str) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, "{}".to_owned())
}

fn download(length: u64) -> String {
    let reference = json!({
        "kind": "image",
        "body": {
            "Url": "",
            "DirectPath": "/v/t62/m",
            "MediaKey": "a2V5",
            "Mimetype": "image/png",
            "FileEncSHA256": "ZW5j",
            "FileSHA256": "c2hh",
            "FileLength": length
        }
    });
    let media_ref = URL_SAFE_NO_PAD.encode(reference.to_string());
    json!({"downloadMedia": {"mediaRef": media_ref}}).to_string()
}

fn raw_download(length: u64) -> String {
    json!({"Url": "", "DirectPath": "/v/t62/m", "FileLength": length}).to_string()
}

struct Downloads {
    h: Harness,
    calls: UnboundedReceiver<Instant>,
}

impl Downloads {
    async fn start(answer: Answer, unread: Duration) -> Option<Self> {
        let respond = move |path: &str, body: &str| ready(answer(path, body));
        Self::serving(respond, unread).await
    }

    async fn serving<A>(
        respond: impl Fn(&str, &str) -> A + Send + Sync + 'static,
        unread: Duration,
    ) -> Option<Self>
    where
        A: Future<Output = (StatusCode, String)> + Send + 'static,
    {
        Self::limited(respond, LIMITS, unread).await
    }

    async fn limited<A>(
        respond: impl Fn(&str, &str) -> A + Send + Sync + 'static,
        limits: Limits,
        unread: Duration,
    ) -> Option<Self>
    where
        A: Future<Output = (StatusCode, String)> + Send + 'static,
    {
        let (called, calls) = unbounded_channel();
        let timed = move |path: &str, body: &str| {
            let _ = called.send(Instant::now());
            respond(path, body)
        };
        let settings = DownloadSettings { unread };
        let h = Harness::serving_with(timed, limits, settings).await?;
        h.grant(GROUP).await;
        permit(&h).await;
        Some(Self { h, calls })
    }

    async fn called(&mut self) -> Instant {
        timeout(BOUND, self.calls.recv())
            .await
            .expect("timed out: a call to WuzAPI")
            .unwrap()
    }

    async fn not_called(&mut self) {
        let call = timeout(IDLE, self.calls.recv()).await;
        assert!(call.is_err(), "WuzAPI was called");
    }
}

async fn permit(h: &Harness) {
    let operations = [RawOperation("POST /chat/downloadimage".to_owned())];
    h.store
        .set_raw_permission(&RawPermission {
            bot: BotId("alpha".to_owned()),
            account: AccountId("main".to_owned()),
            operations: operations.into_iter().collect(),
        })
        .await
        .unwrap();
    h.reload().await;
}

async fn listening(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let limits = ConnectionLimits {
        drain: BOUND,
        ..ConnectionLimits::default()
    };
    tokio::spawn(serve(listener, app, std::future::pending(), limits));
    address
}

async fn unread_download(address: SocketAddr) -> Unread {
    Unread::post(address, COMMANDS, &download(5)).await
}

async fn held() -> Option<(Downloads, Arc<Semaphore>)> {
    let release = Arc::new(Semaphore::new(0));
    let held = release.clone();
    let respond = move |path: &str, _: &str| {
        let release = held.clone();
        let download = path.contains("download");
        async move {
            if !download {
                return sent_text();
            }
            release.acquire().await.unwrap().forget();
            downloaded(8)
        }
    };
    let limits = Limits {
        media: NEVER_IN_A_TEST,
        ..LIMITS
    };
    let downloads = Downloads::limited(respond, limits, NEVER_IN_A_TEST).await?;
    Some((downloads, release))
}

async fn sent(server: Server, path: &str, body: &str) -> Client {
    let headers = [("authorization", "Bearer alpha-token")];
    let mut client = server.post(path, &headers, Some(body.len())).await;
    client.admitted().await;
    client.finish(body).await;
    client
}

#[tokio::test]
async fn downloads_nobody_reads_reach_wuzapi_two_at_a_time() {
    let unread = Duration::from_secs(5);
    let answer = Arc::new(downloaded(LARGE / 2));
    let large = move |_: &str, _: &str| ready((*answer).clone());
    let Some(mut downloads) = Downloads::serving(large, unread).await else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;
    let mut clients = Vec::new();
    for turn in 0..6 {
        let (path, body) = match turn % 2 {
            0 => (COMMANDS, download(5)),
            _ => (RAW_DOWNLOAD, raw_download(5)),
        };
        clients.push(Unread::post(address, path, &body).await);
    }
    let mut calls = Vec::new();

    for _ in 0..2 {
        calls.push(downloads.called().await);
    }
    downloads.not_called().await;
    for _ in 2..6 {
        calls.push(downloads.called().await);
    }

    for (position, pair) in calls.windows(3).enumerate() {
        let apart = pair[2] - pair[0];
        assert!(apart >= unread, "calls {position} and two after: {apart:?}");
    }
}

#[tokio::test]
async fn an_answer_nobody_reads_is_cut_short() {
    let large = |_: &str, _: &str| downloaded(LARGE);
    let Some(mut downloads) = Downloads::start(large, Duration::from_millis(500)).await else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;
    let stalled = unread_download(address).await;
    downloads.called().await;
    let _others = [
        unread_download(address).await,
        unread_download(address).await,
        unread_download(address).await,
    ];
    for _ in 0..3 {
        downloads.called().await;
    }

    let answer = stalled.answer().await;

    assert!(answer.head.starts_with("HTTP/1.1 200 "), "{}", answer.head);
    assert!(
        answer.body.len() < answer.declared,
        "{} of {} bytes",
        answer.body.len(),
        answer.declared
    );
}

#[tokio::test]
async fn a_client_that_keeps_reading_gets_the_whole_answer() {
    let larger = |_: &str, _: &str| downloaded(2 * LARGE);
    let unread = Duration::from_secs(5);
    let Some(downloads) = Downloads::start(larger, unread).await else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;
    let client = unread_download(address).await;
    let started = Instant::now();

    let answer = client.read_every(Duration::from_millis(100)).await;

    assert!(started.elapsed() > unread);
    assert!(answer.head.starts_with("HTTP/1.1 200 "), "{}", answer.head);
    let json = "content-type: application/json";
    assert!(answer.head.contains(json), "{}", answer.head);
    assert_eq!(answer.body.len(), answer.declared);
    let answer: Value = serde_json::from_slice(&answer.body).unwrap();
    assert_eq!(answer["downloadMedia"]["data"], "A".repeat(2 * LARGE));
}

#[tokio::test]
async fn a_client_that_leaves_during_its_answer_frees_its_slot_at_once() {
    let large = |_: &str, _: &str| downloaded(LARGE);
    let Some(mut downloads) = Downloads::start(large, NEVER_IN_A_TEST).await else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;
    let first = unread_download(address).await;
    let _second = unread_download(address).await;
    downloads.called().await;
    downloads.called().await;
    let _third = unread_download(address).await;
    downloads.not_called().await;

    drop(first);

    downloads.called().await;
}

#[tokio::test]
async fn a_client_that_leaves_while_wuzapi_answers_frees_its_slot() {
    let Some((mut downloads, _release)) = held().await else {
        return;
    };
    let server = Server::start(downloads.h.app.clone()).await;
    let first = sent(server, COMMANDS, &download(5)).await;
    let _second = sent(server, RAW_DOWNLOAD, &raw_download(5)).await;
    downloads.called().await;
    downloads.called().await;
    let _third = sent(server, COMMANDS, &download(5)).await;
    downloads.not_called().await;

    drop(first);

    downloads.called().await;
}

#[tokio::test]
async fn a_failed_download_frees_its_slot() {
    let Some(mut downloads) = Downloads::start(failing, NEVER_IN_A_TEST).await else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;

    for _ in 0..3 {
        let answer = unread_download(address).await.answer().await;

        assert!(answer.head.starts_with("HTTP/1.1 502 "), "{}", answer.head);
        downloads.called().await;
    }
}

#[tokio::test]
async fn a_refused_download_frees_its_slot() {
    let Some(mut downloads) = Downloads::start(small_download, NEVER_IN_A_TEST).await else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;
    let refused = [
        (COMMANDS, download(MEDIA_LIMIT + 1)),
        (RAW_DOWNLOAD, raw_download(MEDIA_LIMIT + 1)),
    ];

    for (path, body) in refused.iter().chain(&refused) {
        let answer = Unread::post(address, path, body).await.answer().await;

        assert!(answer.head.starts_with("HTTP/1.1 422 "), "{}", answer.head);
    }

    let answer = unread_download(address).await.answer().await;
    assert!(answer.head.starts_with("HTTP/1.1 200 "), "{}", answer.head);
    downloads.called().await;
}

async fn refused_after_waiting_for_a_slot<C>(
    (path, body): (&str, String),
    change: impl FnOnce(Arc<Harness>) -> C,
) -> Option<(u16, Value)>
where
    C: Future<Output = ()>,
{
    let (mut downloads, release) = held().await?;
    let server = Server::start(downloads.h.app.clone()).await;
    let _first = sent(server, COMMANDS, &download(5)).await;
    let _second = sent(server, COMMANDS, &download(5)).await;
    downloads.called().await;
    downloads.called().await;
    let mut third = sent(server, path, &body).await;
    third.waiting().await;
    let h = Arc::new(downloads.h);
    change(h.clone()).await;
    h.reload().await;

    release.add_permits(2);

    let (status, answer) = third.answer().await;
    assert!(downloads.calls.try_recv().is_err(), "WuzAPI was called");
    Some((status, serde_json::from_str(&answer).unwrap()))
}

#[tokio::test]
async fn a_token_rotated_while_a_download_waits_for_a_slot_is_401() {
    let request = (COMMANDS, download(5));
    let change = |h: Arc<Harness>| async move { h.rotate_token().await };

    let Some((status, answer)) = refused_after_waiting_for_a_slot(request, change).await else {
        return;
    };

    assert_eq!(status, 401, "{answer}");
}

#[tokio::test]
async fn a_bot_disabled_while_a_download_waits_for_a_slot_is_401() {
    let request = (RAW_DOWNLOAD, raw_download(5));
    let change = |h: Arc<Harness>| async move { h.disable_bot().await };

    let Some((status, answer)) = refused_after_waiting_for_a_slot(request, change).await else {
        return;
    };

    assert_eq!(status, 401, "{answer}");
}

#[tokio::test]
async fn an_account_disabled_while_a_download_waits_for_a_slot_is_404() {
    let request = (RAW_DOWNLOAD, raw_download(5));
    let change = |h: Arc<Harness>| async move { h.disable_account().await };

    let Some((status, answer)) = refused_after_waiting_for_a_slot(request, change).await else {
        return;
    };

    assert_eq!(status, 404, "{answer}");
}

#[tokio::test]
async fn a_grant_removed_while_a_download_waits_for_a_slot_is_403() {
    let request = (COMMANDS, download(5));
    let change = |h: Arc<Harness>| async move { h.remove_grant(GROUP).await };

    let Some((status, answer)) = refused_after_waiting_for_a_slot(request, change).await else {
        return;
    };

    assert_eq!(status, 403, "{answer}");
}

#[tokio::test]
async fn media_over_the_limit_is_422_before_wuzapi() {
    let Some(mut h) = Harness::answering(small_download).await else {
        return;
    };
    h.grant(GROUP).await;
    permit(&h).await;
    let address = listening(h.app.clone()).await;
    let over = MEDIA_LIMIT + 1;
    let refused = [
        (COMMANDS, download(over)),
        (RAW_DOWNLOAD, raw_download(over)),
        (RAW_DOWNLOAD, format!(r#"{{"filelength":{over}}}"#)),
        (
            RAW_DOWNLOAD,
            format!(r#"{{"FILELENGTH":{over},"FileLength":1}}"#),
        ),
        (
            RAW_DOWNLOAD,
            format!(r#"{{"FileLength":1,"File\u004cength":{over}}}"#),
        ),
        (RAW_DOWNLOAD, format!(r#"{{"FileLength":{over}}} trailing"#)),
        (
            RAW_DOWNLOAD,
            format!(r#"{{"\ud800":1,"FileLength":{over}}}"#),
        ),
        (RAW_DOWNLOAD, r#"{"FileLength":1e400}"#.to_owned()),
    ];

    for (path, body) in &refused {
        let answer = Unread::post(address, path, body).await.answer().await;

        assert!(
            answer.head.starts_with("HTTP/1.1 422 "),
            "{body}: {}",
            answer.head
        );
        let error: Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(error["code"], "COMMAND_ERROR_CODE_INVALID");
        assert_eq!(
            error["message"],
            "the media is larger than the 48 MiB limit"
        );
        h.saw_nothing();
    }
}

#[tokio::test]
async fn media_up_to_the_limit_and_other_raw_bodies_reach_wuzapi() {
    let Some(mut downloads) = Downloads::start(small_download, NEVER_IN_A_TEST).await else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;
    let over = MEDIA_LIMIT + 1;
    let passed = [
        (COMMANDS, download(MEDIA_LIMIT), "/chat/downloadimage"),
        (
            RAW_DOWNLOAD,
            raw_download(MEDIA_LIMIT),
            "/chat/downloadimage",
        ),
        (
            RAW_DOWNLOAD,
            format!(r#"{{"FileLength":"{over}"}}"#),
            "/chat/downloadimage",
        ),
        (
            RAW_DOWNLOAD,
            format!(r#"{{"x":{{"FileLength":{over}}}}}"#),
            "/chat/downloadimage",
        ),
        (RAW_DOWNLOAD, "not json".to_owned(), "/chat/downloadimage"),
    ];

    for (path, body, operation) in passed {
        let answer = Unread::post(address, path, &body).await.answer().await;

        assert!(
            answer.head.starts_with("HTTP/1.1 200 "),
            "{body}: {}",
            answer.head
        );
        if path == COMMANDS {
            assert_eq!(downloads.h.posted(operation)["FileLength"], MEDIA_LIMIT);
            continue;
        }
        let request = downloads.h.received(Method::POST, operation);
        assert_eq!(request.body(), &body);
    }
}

#[tokio::test]
async fn shutting_down_does_not_wait_for_a_client_that_never_reads() {
    let large = |_: &str, _: &str| downloaded(LARGE);
    let Some(mut downloads) = Downloads::start(large, Duration::from_millis(500)).await else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let shutdown = async move {
        let _ = stopped.await;
    };
    let app = downloads.h.app.clone();
    let limits = ConnectionLimits {
        drain: Duration::from_secs(1),
        ..ConnectionLimits::default()
    };
    let served = tokio::spawn(serve(listener, app, shutdown, limits));
    let _stalled = unread_download(address).await;
    downloads.called().await;

    stop.send(()).unwrap();

    timeout(BOUND, served)
        .await
        .expect("timed out: the server to stop")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn downloads_waiting_for_a_slot_leave_the_body_budget_to_other_commands() {
    let Some((mut downloads, _release)) = held().await else {
        return;
    };
    let server = Server::start(downloads.h.app.clone()).await;
    let _first = sent(server, COMMANDS, &download(5)).await;
    let _second = sent(server, COMMANDS, &download(5)).await;
    downloads.called().await;
    downloads.called().await;
    let mut third = sent(server, COMMANDS, &download(5)).await;
    let mut fourth = sent(server, RAW_DOWNLOAD, &raw_download(5)).await;
    third.waiting().await;
    fourth.waiting().await;
    let headers = [("authorization", "Bearer alpha-token")];
    let body = text();
    let mut chunked = server.post(COMMANDS, &headers, None).await;
    chunked.finish(&body).await;
    let mut ordinary = server.post(COMMANDS, &headers, Some(body.len())).await;
    ordinary.finish(&body).await;

    for client in [&mut chunked, &mut ordinary] {
        client.admitted().await;
        let (status, answer) = client.answer().await;
        assert_eq!(status, 200, "{answer}");
    }
}

#[tokio::test]
async fn a_download_body_over_64_kib_is_413() {
    let Some(mut downloads) = Downloads::start(small_download, NEVER_IN_A_TEST).await else {
        return;
    };
    let server = Server::start(downloads.h.app.clone()).await;
    let headers = [("authorization", "Bearer alpha-token")];
    let over = DOWNLOAD_BODY_LIMIT + 1;

    let mut declared = server.post(RAW_DOWNLOAD, &headers, Some(over)).await;
    let mut chunked = server.post(RAW_DOWNLOAD, &headers, None).await;
    chunked.admitted().await;
    chunked.finish(&padded(raw_download(5), over)).await;
    let mut command = sent(server, COMMANDS, &padded(download(5), over)).await;

    for client in [&mut declared, &mut chunked, &mut command] {
        let (status, answer) = client.answer().await;
        assert_eq!(status, 413, "{answer}");
    }
    downloads.not_called().await;
    for (path, body) in [(COMMANDS, download(5)), (RAW_DOWNLOAD, raw_download(5))] {
        let body = padded(body, DOWNLOAD_BODY_LIMIT);
        let (status, answer) = sent(server, path, &body).await.answer().await;
        assert_eq!(status, 200, "{answer}");
    }
}

const SEND_TEXT: &str = "/v1/accounts/main/raw/chat/send/text";

async fn answering_at_length() -> Option<(Downloads, SocketAddr, String)> {
    let large = |_: &str, _: &str| downloaded(LARGE);
    let downloads = Downloads::start(large, NEVER_IN_A_TEST).await?;
    let operations = [RawOperation("POST /chat/send/text".to_owned())];
    downloads
        .h
        .store
        .set_raw_permission(&RawPermission {
            bot: BotId("alpha".to_owned()),
            account: AccountId("main".to_owned()),
            operations: operations.into_iter().collect(),
        })
        .await
        .unwrap();
    downloads.h.reload().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let limits = ConnectionLimits {
        unread: UNREAD_CONNECTION,
        ..ConnectionLimits::default()
    };
    let app = downloads.h.app.clone();
    tokio::spawn(serve(listener, app, std::future::pending(), limits));
    let body = json!({"Phone": GROUP, "Body": "hello there"}).to_string();
    Some((downloads, address, body))
}

#[tokio::test]
async fn a_connection_that_leaves_an_answer_unread_is_closed() {
    let Some((_downloads, address, body)) = answering_at_length().await else {
        return;
    };
    let client = Unread::post(address, SEND_TEXT, &body).await;
    sleep(3 * UNREAD_CONNECTION).await;

    let answer = client.answer().await;

    assert!(answer.head.starts_with("HTTP/1.1 200 "), "{}", answer.head);
    assert!(
        answer.body.len() < answer.declared,
        "{} of {} bytes",
        answer.body.len(),
        answer.declared
    );
}

#[tokio::test]
async fn a_connection_that_reads_slowly_is_kept() {
    let Some((_downloads, address, body)) = answering_at_length().await else {
        return;
    };
    let client = Unread::post(address, SEND_TEXT, &body).await;
    let started = Instant::now();

    let answer = client.read_every(Duration::from_millis(250)).await;

    assert!(started.elapsed() > UNREAD_CONNECTION);
    assert_eq!(answer.body.len(), answer.declared);
}

#[tokio::test]
async fn media_of_exactly_48_mib_is_answered_whole() {
    let encoded = usize::try_from(MEDIA_LIMIT).unwrap() / 3 * 4;
    let answer = Arc::new(downloaded(encoded));
    let largest = move |_: &str, _: &str| ready((*answer).clone());
    let Some(downloads) = Downloads::limited(largest, Limits::default(), NEVER_IN_A_TEST).await
    else {
        return;
    };
    let address = listening(downloads.h.app.clone()).await;

    let body = raw_download(MEDIA_LIMIT);
    let answer = Unread::post(address, RAW_DOWNLOAD, &body)
        .await
        .answer()
        .await;

    assert!(answer.head.starts_with("HTTP/1.1 200 "), "{}", answer.head);
    assert!(answer.body.len() > encoded);
    let answer = Unread::post(address, COMMANDS, &download(MEDIA_LIMIT)).await;
    let answer = answer.answer().await;
    assert!(answer.head.starts_with("HTTP/1.1 200 "), "{}", answer.head);
    assert!(answer.body.len() > encoded);
}
