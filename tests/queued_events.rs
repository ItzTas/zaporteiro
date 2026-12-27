#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/held_bot.rs"]
mod held_bot;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use serde_json::Value;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, DownloadSettings, router};
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::journal::Journal;
use zaporteiro::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind, RouteId,
};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::rules::{ChatMatcher, Conditions, Route};
use zaporteiro::secret::Secret;
use zaporteiro::store::{DeliveryLogRow, DeliveryStatus, NewRoute, Store};
use zaporteiro::timestamp::system_clock;

use db::TestDb;
use fake_wuzapi::{fixture_body, signed_webhook};
use held_bot::{HeldBot, Received};

struct Delivery {
    id: String,
    signature: String,
    body: String,
}

const BOUND: Duration = Duration::from_secs(10);
const LIMITS: Limits = Limits {
    command: BOUND,
    media: BOUND,
    answer_bytes: 64 * 1024 * 1024,
};
const OTHER_GROUP: &str = "120363000000000009@g.us";

fn ok(_request: usize) -> StatusCode {
    StatusCode::OK
}

fn unavailable_once(request: usize) -> StatusCode {
    match request {
        0 => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::OK,
    }
}

fn account(id: &str, enabled: bool) -> Account {
    Account {
        id: AccountId(id.to_owned()),
        provider: ProviderKind::WuzApi,
        base_url: "http://wuzapi.internal:8080".parse().unwrap(),
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled,
    }
}

fn bot(url: &reqwest::Url) -> Bot {
    Bot {
        id: BotId("alpha".to_owned()),
        name: "Alpha bot".to_owned(),
        delivery: Some(DeliveryTarget::Http { url: url.clone() }),
        format: Format::Canonical,
        token_hash: hash_token("alpha-token"),
        signing_secret: Secret::new("alpha-signing".to_owned()),
        enabled: true,
    }
}

struct Harness {
    _db: TestDb,
    store: Arc<Store>,
    state: AppState,
    app: Router,
    route: RouteId,
    bot: HeldBot,
}

impl Harness {
    async fn start(respond: fn(usize) -> StatusCode) -> Option<Self> {
        let db = TestDb::create().await?;
        let store = Arc::new(db.store().await);
        let held = HeldBot::start(respond).await;
        store.upsert_bot(&bot(&held.url)).await.unwrap();
        let mut routes = Vec::new();
        for id in ["main", "backup"] {
            store.upsert_account(&account(id, true)).await.unwrap();
            let route = NewRoute {
                account: AccountId(id.to_owned()),
                matcher: ChatMatcher::AllGroups,
                conditions: Conditions::default().validate().unwrap(),
                bots: [BotId("alpha".to_owned())].into(),
                enabled: true,
            };
            routes.push(store.insert_route(route).await.unwrap());
        }
        let clock = system_clock();
        let settings = QueueSettings {
            backoff: vec![Duration::ZERO],
            ..QueueSettings::default()
        };
        let dispatcher = Dispatcher::new(
            Journal::start(store.clone()),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
            clock.clone(),
            settings,
        );
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), LIMITS),
            clock,
            DownloadSettings::default(),
        );
        let app = router(state.clone(), Secret::new(String::new()));
        let harness = Self {
            _db: db,
            store,
            state,
            app,
            route: routes.remove(0),
            bot: held,
        };
        harness.reload().await;
        Some(harness)
    }

    async fn reload(&self) {
        timeout(BOUND, self.state.reload())
            .await
            .expect("timed out: the reload")
            .unwrap();
    }

    async fn receive(&self, account: &str) {
        let secret = Secret::new("fixture-secret".to_owned());
        let body = fixture_body("message-conversation-group-from-other");
        let webhook = signed_webhook(account, &secret, &body);
        let response = timeout(BOUND, self.app.clone().oneshot(webhook))
            .await
            .expect("timed out: the webhook answer")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn request(&mut self) -> Delivery {
        arrived(&mut self.bot).await
    }

    async fn queue_behind_an_attempt(&mut self) -> Delivery {
        self.receive("main").await;
        let first = self.request().await;
        self.receive("main").await;
        self.receive("backup").await;
        first
    }

    async fn rows(&self, count: usize) -> Vec<DeliveryLogRow> {
        let bot = BotId("alpha".to_owned());
        timeout(BOUND, async {
            loop {
                let mut rows = self.store.recent_deliveries(Some(&bot), 10).await.unwrap();
                if rows.len() >= count {
                    rows.reverse();
                    return rows;
                }
            }
        })
        .await
        .expect("timed out: the delivery log rows")
    }

    async fn main_route(&self) -> Route {
        let routes = self.store.routes().await.unwrap();
        routes
            .into_iter()
            .find(|route| route.id == self.route)
            .expect("the route of main")
    }

    async fn only_the_backup_event_arrives_after_the_change(&mut self, first: Delivery) {
        self.reload().await;
        self.bot.release();

        let next = self.request().await;

        assert_eq!(account_of(&next), "backup");
        let rows = self.rows(2).await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].delivery_id, first.id);
        assert_eq!(rows[0].status, DeliveryStatus::Failed);
        assert_eq!(rows[0].attempts, 1);
        assert_eq!(rows[0].error_class.as_deref(), Some("removed"));
        assert_eq!(rows[1].delivery_id, next.id);
        assert_eq!(rows[1].status, DeliveryStatus::Delivered);
        assert!(self.bot.received.try_recv().is_err());
    }
}

fn header((headers, _): &Received, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn arrived(bot: &mut HeldBot) -> Delivery {
    let received = timeout(BOUND, bot.received.recv())
        .await
        .expect("timed out: a delivery")
        .expect("the held bot is running");
    Delivery {
        id: header(&received, "x-delivery-id"),
        signature: header(&received, "x-signature-sha256"),
        body: received.1,
    }
}

fn json(delivery: &Delivery) -> Value {
    serde_json::from_str(&delivery.body).unwrap()
}

fn account_of(delivery: &Delivery) -> String {
    json(delivery)["accountId"].as_str().unwrap().to_owned()
}

fn signed_with(delivery: &Delivery, secret: &str) -> bool {
    let secret = Secret::new(secret.to_owned());
    verify(&secret, delivery.body.as_bytes(), &delivery.signature)
}

#[tokio::test]
async fn events_of_a_deleted_route_are_removed() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    let first = h.queue_behind_an_attempt().await;

    h.store.delete_route(h.route.clone()).await.unwrap();

    h.only_the_backup_event_arrives_after_the_change(first)
        .await;
}

#[tokio::test]
async fn events_of_a_disabled_route_are_removed() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    let first = h.queue_behind_an_attempt().await;

    let mut route = h.main_route().await;
    route.enabled = false;
    h.store.update_route(&route).await.unwrap();

    h.only_the_backup_event_arrives_after_the_change(first)
        .await;
}

#[tokio::test]
async fn events_a_changed_route_no_longer_matches_are_removed() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    let first = h.queue_behind_an_attempt().await;

    let mut route = h.main_route().await;
    route.matcher = ChatMatcher::Chat(ChatId(OTHER_GROUP.to_owned()));
    h.store.update_route(&route).await.unwrap();

    h.only_the_backup_event_arrives_after_the_change(first)
        .await;
}

#[tokio::test]
async fn events_of_a_disabled_account_are_removed() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    let first = h.queue_behind_an_attempt().await;

    h.store
        .upsert_account(&account("main", false))
        .await
        .unwrap();

    h.only_the_backup_event_arrives_after_the_change(first)
        .await;
}

#[tokio::test]
async fn events_of_a_deleted_account_are_removed() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    let first = h.queue_behind_an_attempt().await;

    h.store
        .delete_account(&AccountId("main".to_owned()))
        .await
        .unwrap();

    h.only_the_backup_event_arrives_after_the_change(first)
        .await;
}

#[tokio::test]
async fn events_that_still_match_are_delivered_once() {
    let Some(mut h) = Harness::start(ok).await else {
        return;
    };
    let first = h.queue_behind_an_attempt().await;

    h.reload().await;
    h.bot.release();

    let second = h.request().await;
    let third = h.request().await;
    assert_eq!(
        [account_of(&first), account_of(&second), account_of(&third)],
        ["main", "main", "backup"]
    );
    let rows = h.rows(3).await;
    assert!(
        rows.iter()
            .all(|row| row.status == DeliveryStatus::Delivered && row.attempts == 1)
    );
    assert!(h.bot.received.try_recv().is_err());
}

#[tokio::test]
async fn an_attempt_in_flight_is_not_interrupted() {
    let Some(mut h) = Harness::start(ok).await else {
        return;
    };
    let first = h.queue_behind_an_attempt().await;

    h.store.delete_route(h.route.clone()).await.unwrap();
    h.reload().await;
    h.bot.release();

    let next = h.request().await;
    assert_eq!(account_of(&next), "backup");
    let rows = h.rows(2).await;
    assert_eq!(rows[0].delivery_id, first.id);
    assert_eq!(rows[0].status, DeliveryStatus::Delivered);
}

#[tokio::test]
async fn a_retry_is_signed_with_the_rotated_secret() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    h.receive("main").await;
    let first = h.request().await;
    let rotated = Bot {
        signing_secret: Secret::new("rotated-signing".to_owned()),
        ..bot(&h.bot.url)
    };

    h.store.upsert_bot(&rotated).await.unwrap();
    h.reload().await;
    h.bot.release();

    let retry = h.request().await;
    assert!(signed_with(&first, "alpha-signing"));
    assert!(signed_with(&retry, "rotated-signing"));
    assert_eq!(retry.id, first.id);
}

#[tokio::test]
async fn a_retry_goes_to_the_changed_url() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    h.receive("main").await;
    let first = h.request().await;
    let mut moved = HeldBot::start(ok).await;
    moved.release();

    h.store.upsert_bot(&bot(&moved.url)).await.unwrap();
    h.reload().await;
    h.bot.release();

    let retry = arrived(&mut moved).await;
    assert_eq!(retry.id, first.id);
    assert!(h.bot.received.try_recv().is_err());
}

#[tokio::test]
async fn a_retry_has_the_changed_format() {
    let Some(mut h) = Harness::start(unavailable_once).await else {
        return;
    };
    h.receive("main").await;
    let first = h.request().await;
    let raw = Bot {
        format: Format::Raw(ProviderKind::WuzApi),
        ..bot(&h.bot.url)
    };

    h.store.upsert_bot(&raw).await.unwrap();
    h.reload().await;
    h.bot.release();

    let retry = h.request().await;
    assert!(json(&first).get("raw").is_none());
    assert!(json(&retry).get("raw").is_some());
    assert!(json(&retry).get("event").is_none());
    assert_eq!(retry.id, first.id);
}
