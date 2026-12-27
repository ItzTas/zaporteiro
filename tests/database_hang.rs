#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/relay.rs"]
mod relay;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, DownloadSettings, router};
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::journal::Journal;
use zaporteiro::model::{Account, AccountId, Bot, BotId, DeliveryTarget, Format, ProviderKind};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::rules::{ChatMatcher, Conditions, RawPermission};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store, StoreError, StoreLimits};
use zaporteiro::timestamp::system_clock;

use db::{TestDb, secret_box};
use fake_bot::{FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook};
use log_capture::{capture_logs, logged};
use relay::Relay;

const BOUND: Duration = Duration::from_secs(10);
const LIMITS: Limits = Limits {
    command: BOUND,
    media: BOUND,
    answer_bytes: 64 * 1024 * 1024,
};
const EVENTS: usize = 300;
const POOL_SIZE: usize = 4;
const MIGRATION_LOCK: &str = "SELECT pg_advisory_xact_lock(7203394012)";
const SHORT_MIGRATION: StoreLimits = StoreLimits {
    answer: Duration::from_secs(2),
    migration: Duration::from_secs(2),
    trim_batch: 10_000,
};

fn short_answers() -> StoreLimits {
    StoreLimits {
        answer: Duration::from_secs(4),
        ..StoreLimits::default()
    }
}

async fn connected(url: String, limits: StoreLimits) -> Result<Store, StoreError> {
    let url = Secret::new(url);
    timeout(
        limits.migration + BOUND,
        Store::connect(&url, secret_box(), limits),
    )
    .await
    .expect("timed out: the connection to the store")
}

async fn raw(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("connect to the test database");
    tokio::spawn(connection);
    client
}

async fn waiting_on_a_lock(client: &tokio_postgres::Client, name: &str, longer_than: &str) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM pg_stat_activity
             WHERE application_name = $1 AND wait_event_type = 'Lock'
               AND now() - query_start >= $2::text::interval",
            &[&name, &longer_than],
        )
        .await
        .expect("read what the database is doing")
        .get(0)
}

async fn answered(store: &Arc<Store>, calls: usize) -> usize {
    let mut running = JoinSet::new();
    for _ in 0..calls {
        let store = store.clone();
        running.spawn(async move { store.accounts().await.is_ok() });
    }
    let results = timeout(BOUND, running.join_all())
        .await
        .expect("timed out: the store calls");
    results.into_iter().filter(|answered| *answered).count()
}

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
    store: Arc<Store>,
    state: AppState,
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
        let store = Arc::new(
            connected(relay.url.clone(), short_answers())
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
            DownloadSettings::default(),
        );
        let app = router(state.clone(), Secret::new(String::new()));
        timeout(BOUND, state.reload())
            .await
            .expect("timed out: the first reload")
            .unwrap();
        Some(Self {
            direct,
            relay,
            store,
            state,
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

#[tokio::test]
async fn store_calls_give_up_while_the_database_does_not_answer_and_work_once_it_does() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.relay.change(|flow| flow.stalled = true);

    let reload = timeout(BOUND, h.state.reload())
        .await
        .expect("timed out: the reload");
    let calls = answered(&h.store, 3 * POOL_SIZE).await;

    assert!(reload.is_err());
    assert_eq!(calls, 0);
    h.relay.change(|flow| flow.stalled = false);
    timeout(BOUND, h.state.reload())
        .await
        .expect("timed out: the reload after the stall")
        .unwrap();
    assert_eq!(answered(&h.store, 3 * POOL_SIZE).await, 3 * POOL_SIZE);
    let after = h.delivered_event().await;
    h.logged_row(&after.delivery_id).await;
}

#[tokio::test]
async fn a_connection_that_stopped_answering_is_replaced() {
    let Some(h) = Harness::start().await else {
        return;
    };
    assert_eq!(answered(&h.store, 3 * POOL_SIZE).await, 3 * POOL_SIZE);
    let mut opened = 0;
    h.relay.change(|flow| {
        opened = flow.accepted;
        flow.stranded_below = flow.accepted;
    });
    assert_eq!(opened, POOL_SIZE);

    assert_eq!(answered(&h.store, POOL_SIZE).await, 0);

    assert_eq!(answered(&h.store, POOL_SIZE).await, POOL_SIZE);
}

#[tokio::test]
async fn a_pair_learned_while_the_database_does_not_answer_is_saved_afterwards() {
    capture_logs();
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.relay.change(|flow| flow.stalled = true);
    h.delivered_event().await;
    timeout(BOUND, async {
        while !logged().contains("could not save a LID and phone number pair") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out: the save to be given up");
    h.relay.change(|flow| flow.stalled = false);

    timeout(BOUND, h.state.reload())
        .await
        .expect("timed out: the reload after the stall")
        .unwrap();

    timeout(BOUND, async {
        while h.direct.load_routing().await.unwrap().pairs.is_empty() {}
    })
    .await
    .expect("timed out: the pair to be saved");
}

#[tokio::test]
async fn connecting_gives_up_when_the_database_does_not_answer() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let relay = Relay::start(&db.url()).await;
    relay.change(|flow| flow.stalled = true);

    let connection = connected(relay.url.clone(), SHORT_MIGRATION).await;

    assert!(connection.is_err());
}

#[tokio::test]
async fn a_call_that_gave_up_leaves_nothing_waiting_in_the_database() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let name = format!("given-up-{}", std::process::id());
    let url = format!("{}&application_name={name}", db.url());
    let store = connected(url, short_answers()).await.unwrap();
    let holder = raw(&db.url()).await;
    holder
        .batch_execute("BEGIN; LOCK TABLE accounts IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();

    let read = timeout(BOUND, store.accounts())
        .await
        .expect("timed out: the read of a locked table");

    assert!(read.is_err());
    let watching = raw(&db.url()).await;
    timeout(BOUND, async {
        while waiting_on_a_lock(&watching, &name, "0").await > 0 {}
    })
    .await
    .expect("timed out: the query to stop waiting");
    holder.batch_execute("ROLLBACK").await.unwrap();
}

#[tokio::test]
async fn a_transaction_the_router_cannot_close_is_ended_by_the_database() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let name = format!("abandoned-{}", std::process::id());
    let relay = Relay::start(&format!("{}&application_name={name}", db.url())).await;
    let store = Arc::new(connected(relay.url.clone(), short_answers()).await.unwrap());
    let watching = raw(&db.url()).await;
    let open = "SELECT count(*) FROM pg_stat_activity
                WHERE application_name = $1 AND state = 'idle in transaction'";
    let transactions = async || -> i64 { watching.query_one(open, &[&name]).await.unwrap().get(0) };
    relay.change(|flow| flow.mute_after = Some(b"FOR NO KEY UPDATE".to_vec()));
    let permission = RawPermission {
        bot: BotId("alpha".to_owned()),
        account: account().id,
        operations: BTreeSet::new(),
    };
    let writing = tokio::spawn(async move { store.set_raw_permission(&permission).await });
    timeout(BOUND, async { while transactions().await == 0 {} })
        .await
        .expect("timed out: the transaction to be open");

    relay.change(|flow| flow.stalled = true);

    assert!(writing.await.unwrap().is_err());
    timeout(BOUND, async { while transactions().await > 0 {} })
        .await
        .expect("timed out: the transaction to be ended");
}

#[tokio::test]
async fn a_second_router_waits_for_the_migration_longer_than_for_an_answer() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let name = format!("second-{}", std::process::id());
    let url = format!("{}&application_name={name}", db.url());
    let limits = StoreLimits {
        answer: Duration::from_millis(500),
        ..StoreLimits::default()
    };
    let holder = raw(&db.url()).await;
    holder
        .batch_execute(&format!("BEGIN; {MIGRATION_LOCK}"))
        .await
        .unwrap();
    let second = tokio::spawn(connected(url, limits));
    let watching = raw(&db.url()).await;
    timeout(BOUND, async {
        while waiting_on_a_lock(&watching, &name, "1 second").await == 0 {
            assert!(!second.is_finished(), "the second router gave up");
        }
    })
    .await
    .expect("timed out: the second router to wait for a second");

    holder.batch_execute("COMMIT").await.unwrap();

    assert!(second.await.unwrap().is_ok());
}

#[tokio::test]
async fn a_migration_lock_that_is_not_released_is_not_waited_for_without_end() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let holder = raw(&db.url()).await;
    holder
        .batch_execute(&format!("BEGIN; {MIGRATION_LOCK}"))
        .await
        .unwrap();

    let second = connected(db.url(), SHORT_MIGRATION).await;

    assert!(second.is_err());
    holder.batch_execute("ROLLBACK").await.unwrap();
}
