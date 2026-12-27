#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/raw_client.rs"]
mod raw_client;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use reqwest::Url;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, DownloadSettings, router};
use zaporteiro::crypto::{hash_token, sign, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::envelope::EventKind;
use zaporteiro::journal::Journal;
use zaporteiro::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind,
};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::rules::{ChatMatcher, Conditions};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store};
use zaporteiro::timestamp::system_clock;

use db::TestDb;
use fake_bot::{FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook, webhook};
use raw_client::{Client, Server};

const BOUND: Duration = Duration::from_secs(10);
const LIMITS: Limits = Limits {
    command: BOUND,
    media: BOUND,
    answer_bytes: 64 * 1024 * 1024,
};
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const GROUP_A: &str = "120363000000000006@g.us";
const GROUP_B: &str = "120363000000002045@g.us";
const FIXTURE_A: &str = "message-conversation-group-from-other";
const FIXTURE_B: &str = "message-extended-text-group-from-other";
const WEBHOOK_LIMIT: usize = 32 * 1024 * 1024;
const API_LIMIT: usize = 64 * 1024 * 1024;
const EVENT: &str = r#"{"type":"HistorySync"}"#;

fn webhook_secret() -> Secret {
    Secret::new("fixture-secret".to_owned())
}

fn bot(id: &str, url: Url) -> Bot {
    Bot {
        id: BotId(id.to_owned()),
        name: format!("{id} bot"),
        delivery: Some(DeliveryTarget::Http { url }),
        format: Format::Raw(ProviderKind::WuzApi),
        token_hash: hash_token(&format!("{id}-token")),
        signing_secret: Secret::new(format!("{id}-signing")),
        enabled: true,
    }
}

fn ok(_request: usize) -> Option<StatusCode> {
    Some(StatusCode::OK)
}

fn hang(_request: usize) -> Option<StatusCode> {
    None
}

struct Harness {
    _db: TestDb,
    store: Arc<Store>,
    state: AppState,
}

impl Harness {
    async fn start() -> Option<Self> {
        let db = TestDb::create().await?;
        let store = Arc::new(db.store().await);
        store
            .upsert_account(&Account {
                id: AccountId("main".to_owned()),
                provider: ProviderKind::WuzApi,
                base_url: "http://wuzapi.internal:8080".parse().unwrap(),
                token: Secret::new("provider-token".to_owned()),
                webhook_secret: webhook_secret(),
                enabled: true,
            })
            .await
            .unwrap();
        let clock = system_clock();
        let dispatcher = Dispatcher::new(
            Journal::start(store.clone()),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), ATTEMPT_TIMEOUT)),
            clock.clone(),
            QueueSettings::default(),
        );
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), LIMITS),
            clock,
            DownloadSettings::default(),
        );
        Some(Self {
            _db: db,
            store,
            state,
        })
    }

    async fn add_bot(
        &self,
        id: &str,
        respond: fn(usize) -> Option<StatusCode>,
    ) -> UnboundedReceiver<ReceivedDelivery> {
        let (url, receiver) = FakeBot::start(respond).await;
        self.store.upsert_bot(&bot(id, url)).await.unwrap();
        receiver
    }

    async fn route(&self, matcher: ChatMatcher, bots: &[&str]) {
        self.route_when(matcher, bots, Conditions::default()).await;
    }

    async fn route_when(&self, matcher: ChatMatcher, bots: &[&str], conditions: Conditions) {
        self.store
            .insert_route(NewRoute {
                account: AccountId("main".to_owned()),
                matcher,
                conditions: conditions.validate().unwrap(),
                bots: bots.iter().map(|id| BotId((*id).to_owned())).collect(),
                enabled: true,
            })
            .await
            .unwrap();
    }

    async fn serve(&self) -> Router {
        self.state.reload().await.unwrap();
        router(self.state.clone(), Secret::new(String::new()))
    }
}

fn chat(id: &str) -> ChatMatcher {
    ChatMatcher::Chat(ChatId(id.to_owned()))
}

async fn bounded<T>(what: &str, future: impl Future<Output = T>) -> T {
    timeout(BOUND, future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

async fn post(app: &Router, request: axum::http::Request<axum::body::Body>) -> StatusCode {
    bounded("the webhook answer", app.clone().oneshot(request))
        .await
        .unwrap()
        .status()
}

async fn next(receiver: &mut UnboundedReceiver<ReceivedDelivery>) -> ReceivedDelivery {
    bounded("a delivery", receiver.recv())
        .await
        .expect("the fake bot is running")
}

fn nothing_else(receiver: &mut UnboundedReceiver<ReceivedDelivery>, who: &str) {
    assert!(
        receiver.try_recv().is_err(),
        "{who} received an unexpected delivery"
    );
}

fn raw_text(delivery: &ReceivedDelivery) -> String {
    let body: serde_json::Value = serde_json::from_str(&delivery.body).unwrap();
    body["raw"]["event"]["Message"]["conversation"]
        .as_str()
        .or_else(|| body["raw"]["event"]["Message"]["extendedTextMessage"]["text"].as_str())
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_route_for_presence_delivers_a_typing_notice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", ok).await;
    let conditions = Conditions {
        kinds: Some([EventKind::Presence].into()),
        ..Conditions::default()
    };
    h.route_when(chat(GROUP_A), &["alpha"], conditions).await;
    let app = h.serve().await;

    let body = fixture_body("chat-presence");
    let status = post(&app, signed_webhook("main", &webhook_secret(), &body)).await;
    assert_eq!(status, StatusCode::OK);

    let delivery: serde_json::Value = serde_json::from_str(&next(&mut alpha).await.body).unwrap();
    assert_eq!(delivery["raw"]["type"], "ChatPresence");
}

#[tokio::test]
async fn routed_group_message_reaches_only_its_bot() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", ok).await;
    let mut beta = h.add_bot("beta", ok).await;
    h.route(chat(GROUP_A), &["alpha"]).await;
    h.route(chat(GROUP_B), &["beta"]).await;
    let app = h.serve().await;

    let status = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_A)),
    )
    .await;
    let control = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_B)),
    )
    .await;

    let again = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_A)),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(control, StatusCode::OK);
    assert_eq!(again, StatusCode::OK);
    let delivered = next(&mut alpha).await;
    assert_eq!(raw_text(&delivered), "sample text 3917");
    assert_eq!(delivered.content_type, "application/json");
    assert!(verify(
        &Secret::new("alpha-signing".to_owned()),
        delivered.body.as_bytes(),
        &delivered.signature
    ));
    assert_eq!(raw_text(&next(&mut alpha).await), "sample text 3917");
    assert_eq!(raw_text(&next(&mut beta).await), "sample text 3967");
}

#[tokio::test]
async fn fan_out_reaches_both_bots_once() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", ok).await;
    let mut beta = h.add_bot("beta", ok).await;
    h.route(ChatMatcher::AllGroups, &["alpha", "beta"]).await;
    h.route(chat(GROUP_A), &["alpha"]).await;
    let app = h.serve().await;

    let status = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_A)),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let for_alpha = next(&mut alpha).await;
    let for_beta = next(&mut beta).await;
    assert_ne!(for_alpha.delivery_id, for_beta.delivery_id);
    assert_eq!(raw_text(&for_alpha), "sample text 3917");
    assert_eq!(raw_text(&for_beta), "sample text 3917");
    let control = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_B)),
    )
    .await;
    assert_eq!(control, StatusCode::OK);
    assert_eq!(raw_text(&next(&mut alpha).await), "sample text 3967");
    assert_eq!(raw_text(&next(&mut beta).await), "sample text 3967");
}

#[tokio::test]
async fn bad_signature_delivers_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", ok).await;
    h.route(ChatMatcher::AllGroups, &["alpha"]).await;
    let app = h.serve().await;
    let body = fixture_body(FIXTURE_A);

    let wrong = post(&app, webhook("main", Some(&"0".repeat(64)), &body)).await;
    let missing = post(&app, webhook("main", None, &body)).await;
    let other_secret = post(
        &app,
        signed_webhook("main", &Secret::new("other".to_owned()), &body),
    )
    .await;
    let control = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_B)),
    )
    .await;

    assert_eq!(wrong, StatusCode::UNAUTHORIZED);
    assert_eq!(missing, StatusCode::UNAUTHORIZED);
    assert_eq!(other_secret, StatusCode::UNAUTHORIZED);
    assert_eq!(control, StatusCode::OK);
    assert_ne!(raw_text(&next(&mut alpha).await), "sample text 3917");
    nothing_else(&mut alpha, "alpha");
}

#[tokio::test]
async fn unparseable_body_delivers_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", ok).await;
    h.route(ChatMatcher::AllGroups, &["alpha"]).await;
    let app = h.serve().await;

    let garbage = post(
        &app,
        signed_webhook("main", &webhook_secret(), "this is not json"),
    )
    .await;
    let control = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_A)),
    )
    .await;

    assert_eq!(garbage, StatusCode::BAD_REQUEST);
    assert_eq!(control, StatusCode::OK);
    assert_eq!(raw_text(&next(&mut alpha).await), "sample text 3917");
    nothing_else(&mut alpha, "alpha");
}

#[tokio::test]
async fn unknown_or_disabled_account_is_not_found() {
    let Some(h) = Harness::start().await else {
        return;
    };
    h.store
        .upsert_account(&Account {
            id: AccountId("off".to_owned()),
            provider: ProviderKind::WuzApi,
            base_url: "http://wuzapi.internal:8080".parse().unwrap(),
            token: Secret::new("provider-token".to_owned()),
            webhook_secret: webhook_secret(),
            enabled: false,
        })
        .await
        .unwrap();
    let app = h.serve().await;
    let body = fixture_body(FIXTURE_A);

    let unknown = post(&app, signed_webhook("nobody", &webhook_secret(), &body)).await;
    let disabled = post(&app, signed_webhook("off", &webhook_secret(), &body)).await;

    assert_eq!(unknown, StatusCode::NOT_FOUND);
    assert_eq!(disabled, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn unmatched_chat_is_counted() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", ok).await;
    h.route(chat(GROUP_B), &["alpha"]).await;
    h.route(ChatMatcher::AllDirect, &["alpha"]).await;
    let app = h.serve().await;
    let account = AccountId("main".to_owned());

    let status = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_A)),
    )
    .await;
    let control = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_B)),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(control, StatusCode::OK);
    assert_eq!(raw_text(&next(&mut alpha).await), "sample text 3967");
    let rows = bounded("the unmatched row", async {
        loop {
            let rows = h.store.unmatched(&account, 10).await.unwrap();
            if !rows.is_empty() {
                return rows;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].chat, ChatId(GROUP_A.to_owned()));
    assert_eq!(rows[0].count, 1);
}

#[tokio::test]
async fn answers_before_slow_bot_finishes() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut slow = h.add_bot("slow", hang).await;
    h.route(ChatMatcher::AllGroups, &["slow"]).await;
    let app = h.serve().await;

    let status = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_A)),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(raw_text(&next(&mut slow).await), "sample text 3917");
}

#[tokio::test]
async fn large_webhook_is_accepted() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let app = h.serve().await;
    let body = serde_json::json!({"type": "HistorySync", "data": "x".repeat(3 * 1024 * 1024)});

    let status = post(
        &app,
        signed_webhook("main", &webhook_secret(), &body.to_string()),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
}

async fn paused_server(h: &Harness) -> Server {
    let server = Server::start(h.serve().await).await;
    tokio::time::pause();
    server
}

async fn declaring(server: Server, length: Option<usize>) -> Client {
    server.post("/webhooks/main", &[], length).await
}

async fn sending_event(server: Server, length: Option<usize>) -> Client {
    let signature = sign(&webhook_secret(), EVENT.as_bytes());
    let headers = [("x-hmac-signature", signature.as_str())];
    server.post("/webhooks/main", &headers, length).await
}

async fn accepted(client: &mut Client) {
    client.finish(EVENT).await;
    assert_eq!(client.answer().await.0, 200);
}

#[tokio::test]
async fn webhook_waits_while_the_budget_is_held_and_goes_on_when_the_client_leaves() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let server = paused_server(&h).await;
    let mut holder = declaring(server, Some(WEBHOOK_LIMIT)).await;
    holder.admitted().await;
    let mut second = sending_event(server, Some(EVENT.len())).await;
    second.waiting().await;
    let start = tokio::time::Instant::now();

    drop(holder);

    second.admitted().await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    accepted(&mut second).await;
}

#[tokio::test]
async fn webhook_without_a_length_reserves_the_whole_budget_until_its_answer() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let server = paused_server(&h).await;
    let mut unsized_request = sending_event(server, None).await;
    unsized_request.admitted().await;
    let mut second = declaring(server, Some(1)).await;
    second.waiting().await;

    accepted(&mut unsized_request).await;

    second.admitted().await;
}

#[tokio::test]
async fn webhooks_take_their_turn_in_order_of_arrival() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let server = paused_server(&h).await;
    let mut large = declaring(server, Some(WEBHOOK_LIMIT - 100)).await;
    large.admitted().await;
    let mut beside = sending_event(server, Some(EVENT.len())).await;
    beside.admitted().await;
    accepted(&mut beside).await;
    let mut too_big_for_the_room = declaring(server, Some(200)).await;
    too_big_for_the_room.waiting().await;
    let mut behind = declaring(server, Some(1)).await;
    behind.waiting().await;

    drop(large);

    too_big_for_the_room.admitted().await;
    behind.admitted().await;
}

#[tokio::test]
async fn refusals_do_not_wait_for_the_budget() {
    let Some(h) = Harness::start().await else {
        return;
    };
    h.store
        .upsert_account(&Account {
            id: AccountId("off".to_owned()),
            provider: ProviderKind::WuzApi,
            base_url: "http://wuzapi.internal:8080".parse().unwrap(),
            token: Secret::new("provider-token".to_owned()),
            webhook_secret: webhook_secret(),
            enabled: false,
        })
        .await
        .unwrap();
    let server = paused_server(&h).await;
    let mut holder = declaring(server, Some(WEBHOOK_LIMIT)).await;
    holder.admitted().await;

    let mut disabled = server.post("/webhooks/off", &[], Some(1)).await;
    let mut unknown = server.post("/webhooks/nobody", &[], Some(1)).await;
    let mut too_large = declaring(server, Some(WEBHOOK_LIMIT + 1)).await;

    assert_eq!(disabled.answer().await.0, 404);
    assert_eq!(unknown.answer().await.0, 404);
    assert_eq!(too_large.answer().await.0, 413);
}

#[tokio::test]
async fn webhook_passes_while_the_api_budget_is_full() {
    let Some(h) = Harness::start().await else {
        return;
    };
    h.add_bot("alpha", ok).await;
    let server = paused_server(&h).await;
    let authorization = [("authorization", "Bearer alpha-token")];
    let mut upload = server
        .post(
            "/v1/accounts/main/commands",
            &authorization,
            Some(API_LIMIT),
        )
        .await;
    upload.admitted().await;
    let start = tokio::time::Instant::now();

    let mut webhook = sending_event(server, Some(EVENT.len())).await;

    webhook.admitted().await;
    accepted(&mut webhook).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test]
async fn stalled_webhook_is_408_and_the_next_one_gets_its_own_time_to_be_read() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let server = paused_server(&h).await;
    let start = tokio::time::Instant::now();
    let mut stalled = declaring(server, Some(WEBHOOK_LIMIT)).await;
    stalled.admitted().await;
    let mut second = sending_event(server, Some(EVENT.len())).await;
    second.waiting().await;

    let status = stalled.answer().await.0;

    assert_eq!(status, 408);
    assert_eq!(start.elapsed().as_secs(), 30);
    second.admitted().await;
    second.waiting().await;
    accepted(&mut second).await;
}
