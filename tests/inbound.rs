#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use jiff::Timestamp;
use reqwest::Url;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, router};
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind,
};
use zaporteiro::provider::Providers;
use zaporteiro::rules::{ChatMatcher, Conditions};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store};

use db::TestDb;
use fake_bot::{Behavior, FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook, webhook};

const BOUND: Duration = Duration::from_secs(10);
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const GROUP_A: &str = "120363000000000006@g.us";
const GROUP_B: &str = "120363000000002045@g.us";
const FIXTURE_A: &str = "message-conversation-group-from-other";
const FIXTURE_B: &str = "message-extended-text-group-from-other";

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

struct Harness {
    _db: TestDb,
    store: Arc<Store>,
    state: AppState,
}

impl Harness {
    async fn start() -> Option<Self> {
        Self::start_with(QueueSettings::default()).await
    }

    async fn start_with(settings: QueueSettings) -> Option<Self> {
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
        let clock: zaporteiro::timestamp::Clock = Arc::new(Timestamp::now);
        let dispatcher = Dispatcher::new(
            store.clone(),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), ATTEMPT_TIMEOUT)),
            clock.clone(),
            settings,
        );
        let state = AppState::new(store.clone(), dispatcher, Providers::new(), clock);
        Some(Self {
            _db: db,
            store,
            state,
        })
    }

    async fn add_bot(&self, id: &str, behavior: Behavior) -> UnboundedReceiver<ReceivedDelivery> {
        let (url, receiver) = FakeBot::start(behavior).await;
        self.store.upsert_bot(&bot(id, url)).await.unwrap();
        receiver
    }

    async fn route(&self, matcher: ChatMatcher, bots: &[&str]) {
        self.store
            .insert_route(NewRoute {
                account: AccountId("main".to_owned()),
                matcher,
                conditions: Conditions::default().validate().unwrap(),
                bots: bots.iter().map(|id| BotId((*id).to_owned())).collect(),
                enabled: true,
            })
            .await
            .unwrap();
    }

    async fn serve(&self) -> Router {
        self.state.reload().await.unwrap();
        router(self.state.clone())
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
async fn routed_group_message_reaches_only_its_bot() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", Behavior::Ok).await;
    let mut beta = h.add_bot("beta", Behavior::Ok).await;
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

    assert_eq!(status, StatusCode::OK);
    assert_eq!(control, StatusCode::OK);
    let delivered = next(&mut alpha).await;
    assert_eq!(raw_text(&delivered), "sample text 3917");
    assert_eq!(delivered.content_type, "application/json");
    assert!(verify(
        &Secret::new("alpha-signing".to_owned()),
        delivered.body.as_bytes(),
        &delivered.signature
    ));
    assert_eq!(raw_text(&next(&mut beta).await), "sample text 3967");
}

#[tokio::test]
async fn fan_out_reaches_both_bots_once() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", Behavior::Ok).await;
    let mut beta = h.add_bot("beta", Behavior::Ok).await;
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
    let mut alpha = h.add_bot("alpha", Behavior::Ok).await;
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
    let mut alpha = h.add_bot("alpha", Behavior::Ok).await;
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
    let mut alpha = h.add_bot("alpha", Behavior::Ok).await;
    h.route(ChatMatcher::AllGroups, &["alpha"]).await;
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
    nothing_else(&mut alpha, "alpha");
}

#[tokio::test]
async fn unmatched_chat_is_counted() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let mut alpha = h.add_bot("alpha", Behavior::Ok).await;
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
    let mut slow = h.add_bot("slow", Behavior::Hang).await;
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
async fn failing_bots_do_not_stop_a_healthy_one() {
    let settings = QueueSettings {
        backoff: vec![Duration::from_millis(1); 3],
        ..QueueSettings::default()
    };
    let Some(h) = Harness::start_with(settings).await else {
        return;
    };
    let _refusing = h.add_bot("refusing", Behavior::Refuse).await;
    let mut rejecting = h.add_bot("rejecting", Behavior::Status(400)).await;
    let mut flaky = h
        .add_bot(
            "flaky",
            Behavior::FailThenOk {
                status: 500,
                failures: 1,
            },
        )
        .await;
    let mut healthy = h.add_bot("healthy", Behavior::Ok).await;
    h.route(
        ChatMatcher::AllGroups,
        &["refusing", "rejecting", "flaky", "healthy"],
    )
    .await;
    let app = h.serve().await;

    let status = post(
        &app,
        signed_webhook("main", &webhook_secret(), &fixture_body(FIXTURE_A)),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(raw_text(&next(&mut healthy).await), "sample text 3917");
    assert_eq!(raw_text(&next(&mut rejecting).await), "sample text 3917");
    let first = next(&mut flaky).await;
    let retry = next(&mut flaky).await;
    assert_eq!(first.delivery_id, retry.delivery_id);
}
