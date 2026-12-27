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
use reqwest::Url;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, router};
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind,
};
use zaporteiro::provider::Providers;
use zaporteiro::rules::{ChatMatcher, Conditions};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store};
use zaporteiro::timestamp::system_clock;

use db::TestDb;
use fake_bot::{FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook};

const BOUND: Duration = Duration::from_secs(10);
const PHONE: &str = "5500000000000@s.whatsapp.net";
const FIRST_LID: &str = "100000000000001@lid";
const SECOND_LID: &str = "100000000000002@lid";

fn webhook_secret() -> Secret {
    Secret::new("fixture-secret".to_owned())
}

fn account(id: &str) -> Account {
    Account {
        id: AccountId(id.to_owned()),
        provider: ProviderKind::WuzApi,
        base_url: "http://wuzapi.internal:8080".parse().unwrap(),
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: webhook_secret(),
        enabled: true,
    }
}

fn pair(lid: &str) -> (AccountId, LidPhone) {
    (
        AccountId("main".to_owned()),
        LidPhone::new(lid, PHONE).unwrap(),
    )
}

fn direct_message(lid: &str, phone: Option<&str>, text: &str) -> String {
    let fixture = fixture_body("message-extended-text-direct-from-other");
    let mut body: Value = serde_json::from_str(&fixture).unwrap();
    let info = &mut body["event"]["Info"];
    info["Chat"] = lid.into();
    info["Sender"] = lid.into();
    info["SenderAlt"] = phone.unwrap_or_default().into();
    body["event"]["Message"]["extendedTextMessage"]["text"] = text.into();
    body.to_string()
}

fn bot(url: Url) -> Bot {
    Bot {
        id: BotId("alpha".to_owned()),
        name: "alpha bot".to_owned(),
        delivery: Some(DeliveryTarget::Http { url }),
        format: Format::Both(ProviderKind::WuzApi),
        token_hash: hash_token("alpha-token"),
        signing_secret: Secret::new("alpha-signing".to_owned()),
        enabled: true,
    }
}

struct Harness {
    db: TestDb,
    store: Arc<Store>,
    state: AppState,
    alpha: UnboundedReceiver<ReceivedDelivery>,
}

fn app_state(store: &Arc<Store>) -> AppState {
    let clock = system_clock();
    let dispatcher = Dispatcher::new(
        store.clone(),
        Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
        clock.clone(),
        QueueSettings::default(),
    );
    AppState::new(store.clone(), dispatcher, Providers::new(), clock)
}

impl Harness {
    async fn start() -> Option<Self> {
        let db = TestDb::create().await?;
        let store = Arc::new(db.store().await);
        store.upsert_account(&account("main")).await.unwrap();
        let (url, alpha) = FakeBot::start(|_| Some(StatusCode::OK)).await;
        store.upsert_bot(&bot(url)).await.unwrap();
        let state = app_state(&store);
        Some(Self {
            db,
            store,
            state,
            alpha,
        })
    }

    async fn route(&self, account: &str, chat: &str) {
        self.store
            .insert_route(NewRoute {
                account: AccountId(account.to_owned()),
                matcher: ChatMatcher::Chat(ChatId(chat.to_owned())),
                conditions: Conditions::default().validate().unwrap(),
                bots: [BotId("alpha".to_owned())].into(),
                enabled: true,
            })
            .await
            .unwrap();
    }

    async fn serve(&self) -> Router {
        bounded("the reload", self.state.reload()).await.unwrap();
        router(self.state.clone())
    }

    async fn delivered(&mut self) -> Value {
        let delivery = bounded("a delivery", self.alpha.recv())
            .await
            .expect("the fake bot is running");
        assert!(!delivery.delivery_id.is_empty());
        assert_eq!(delivery.content_type, "application/json");
        assert!(verify(
            &Secret::new("alpha-signing".to_owned()),
            delivery.body.as_bytes(),
            &delivery.signature
        ));
        serde_json::from_str(&delivery.body).unwrap()
    }

    async fn delivered_text(&mut self) -> String {
        let body = self.delivered().await;
        body["raw"]["event"]["Message"]["extendedTextMessage"]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

async fn bounded<T>(what: &str, future: impl Future<Output = T>) -> T {
    timeout(BOUND, future)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

async fn post(app: &Router, account: &str, body: &str) {
    let request = signed_webhook(account, &webhook_secret(), body);
    let response = bounded("the webhook answer", app.clone().oneshot(request))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn first_message_teaches_its_pair_before_matching() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.route("main", PHONE).await;
    let app = h.serve().await;

    post(
        &app,
        "main",
        &direct_message(FIRST_LID, Some(PHONE), "first"),
    )
    .await;
    post(&app, "main", &direct_message(FIRST_LID, None, "second")).await;

    let first = h.delivered().await;
    assert_eq!(first["event"]["chat"]["id"], FIRST_LID);
    assert_eq!(first["event"]["sender"]["id"], PHONE);
    assert_eq!(h.delivered_text().await, "second");
}

#[tokio::test]
async fn pairs_of_one_account_do_not_apply_to_another() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.store.upsert_account(&account("other")).await.unwrap();
    h.route("main", PHONE).await;
    h.route("other", PHONE).await;
    let app = h.serve().await;

    post(
        &app,
        "main",
        &direct_message(FIRST_LID, Some(PHONE), "taught"),
    )
    .await;
    post(&app, "other", &direct_message(FIRST_LID, None, "foreign")).await;
    post(&app, "main", &direct_message(FIRST_LID, None, "control")).await;

    assert_eq!(h.delivered_text().await, "taught");
    assert_eq!(h.delivered_text().await, "control");
}

#[tokio::test(flavor = "multi_thread")]
async fn reload_keeps_pairs_learned_meanwhile() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    let (account, stored) = pair(FIRST_LID);
    h.store.save_lid_phone(&account, &stored).await.unwrap();
    h.route("main", PHONE).await;
    let app = h.serve().await;
    let (lock, connection) = tokio_postgres::connect(&h.db.url(), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    lock.batch_execute("BEGIN; LOCK TABLE lid_phones IN EXCLUSIVE MODE")
        .await
        .unwrap();

    post(
        &app,
        "main",
        &direct_message(SECOND_LID, Some(PHONE), "taught"),
    )
    .await;
    bounded("the reload", h.state.reload()).await.unwrap();
    post(&app, "main", &direct_message(SECOND_LID, None, "kept")).await;
    post(&app, "main", &direct_message(FIRST_LID, None, "stale")).await;
    post(&app, "main", &direct_message(SECOND_LID, None, "control")).await;

    assert_eq!(h.delivered_text().await, "taught");
    assert_eq!(h.delivered_text().await, "kept");
    assert_eq!(h.delivered_text().await, "control");
    lock.batch_execute("COMMIT").await.unwrap();
}

#[tokio::test]
async fn recycled_phone_stays_with_its_new_lid_across_a_restart() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.route("main", PHONE).await;
    let app = h.serve().await;

    post(
        &app,
        "main",
        &direct_message(FIRST_LID, Some(PHONE), "old owner"),
    )
    .await;
    post(
        &app,
        "main",
        &direct_message(SECOND_LID, Some(PHONE), "new owner"),
    )
    .await;
    bounded("the saved pair", async {
        while h.store.load_routing().await.unwrap().pairs != [pair(SECOND_LID)] {
            tokio::task::yield_now().await;
        }
    })
    .await;
    h.state = app_state(&h.store);
    let app = h.serve().await;
    post(&app, "main", &direct_message(FIRST_LID, None, "stale")).await;
    post(&app, "main", &direct_message(SECOND_LID, None, "control")).await;

    assert_eq!(h.delivered_text().await, "old owner");
    assert_eq!(h.delivered_text().await, "new owner");
    assert_eq!(h.delivered_text().await, "control");
}
