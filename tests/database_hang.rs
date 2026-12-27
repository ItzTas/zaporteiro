#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/relay.rs"]
mod relay;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, router};
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::journal::Journal;
use zaporteiro::model::{Account, AccountId, Bot, BotId, DeliveryTarget, Format, ProviderKind};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::rules::{ChatMatcher, Conditions};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store};
use zaporteiro::timestamp::system_clock;

use db::{TestDb, secret_box};
use fake_bot::{FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook};
use relay::Relay;

const BOUND: Duration = Duration::from_secs(10);
const LIMITS: Limits = Limits {
    command: BOUND,
    media: BOUND,
    answer_bytes: 64 * 1024 * 1024,
};
const EVENTS: usize = 300;

fn account() -> Account {
    Account {
        id: AccountId("main".to_owned()),
        provider: ProviderKind::WuzApi,
        base_url: "http://wuzapi.example.invalid".parse().unwrap(),
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled: true,
    }
}

struct Harness {
    direct: Store,
    relay: Relay,
    app: Router,
    received: UnboundedReceiver<ReceivedDelivery>,
    _db: TestDb,
}

impl Harness {
    async fn start() -> Option<Self> {
        let db = TestDb::create().await?;
        let direct = db.store().await;
        let (url, received) = FakeBot::start(|_| Some(StatusCode::OK)).await;
        let bot = Bot {
            id: BotId("alpha".to_owned()),
            name: "alpha bot".to_owned(),
            delivery: Some(DeliveryTarget::Http { url }),
            format: Format::Canonical,
            token_hash: hash_token("alpha-token"),
            signing_secret: Secret::new("alpha-signing".to_owned()),
            enabled: true,
        };
        direct.upsert_account(&account()).await.unwrap();
        direct.upsert_bot(&bot).await.unwrap();
        let route = NewRoute {
            account: account().id,
            matcher: ChatMatcher::AllGroups,
            conditions: Conditions::default().validate().unwrap(),
            bots: [bot.id].into(),
            enabled: true,
        };
        direct.insert_route(route).await.unwrap();
        let relay = Relay::start(&db.url()).await;
        let url = Secret::new(relay.url.clone());
        let store = Arc::new(
            Store::connect(&url, secret_box())
                .await
                .expect("connect the store through the relay"),
        );
        let clock = system_clock();
        let dispatcher = Dispatcher::new(
            Journal::start(store.clone()),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
            clock.clone(),
            QueueSettings::default(),
        );
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), LIMITS),
            clock,
        );
        let app = router(state.clone(), Secret::new(String::new()));
        timeout(BOUND, state.reload())
            .await
            .expect("timed out: the first reload")
            .unwrap();
        Some(Self {
            direct,
            relay,
            app,
            received,
            _db: db,
        })
    }

    async fn delivered_event(&mut self) -> ReceivedDelivery {
        let secret = Secret::new("fixture-secret".to_owned());
        let body = fixture_body("message-conversation-group-from-other");
        let webhook = signed_webhook("main", &secret, &body);
        let response = timeout(BOUND, self.app.clone().oneshot(webhook))
            .await
            .expect("timed out: the webhook answer")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let delivery = timeout(BOUND, self.received.recv())
            .await
            .expect("timed out: a delivery")
            .expect("the fake bot is running");
        assert_eq!(delivery.content_type, "application/json");
        assert!(verify(
            &Secret::new("alpha-signing".to_owned()),
            delivery.body.as_bytes(),
            &delivery.signature
        ));
        delivery
    }

    async fn logged_row(&self, delivery_id: &str) {
        timeout(BOUND, async {
            loop {
                let rows = self.direct.recent_deliveries(None, 1000).await.unwrap();
                if rows.iter().any(|row| row.delivery_id == delivery_id) {
                    return;
                }
            }
        })
        .await
        .expect("timed out: the delivery log row")
    }
}

#[tokio::test]
async fn every_event_is_delivered_while_the_database_does_not_answer() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.relay.change(|flow| flow.stalled = true);

    let mut delivered = BTreeSet::new();
    for _ in 0..EVENTS {
        delivered.insert(h.delivered_event().await.delivery_id);
    }

    assert_eq!(delivered.len(), EVENTS);
    h.relay.change(|flow| flow.stalled = false);
    let after = h.delivered_event().await;
    h.logged_row(&after.delivery_id).await;
}
