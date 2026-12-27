#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;

use std::cell::RefCell;
use std::future::{Future, pending, ready};
use std::io::{self, Write};
use std::sync::{Arc, Once};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use reqwest::Url;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, router};
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::identity::{LidPhone, look_up_lids};
use zaporteiro::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind,
};
use zaporteiro::provider::{Provider, ProviderError, Providers};
use zaporteiro::rules::{ChatMatcher, Conditions, SendGrant};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store};
use zaporteiro::timestamp::system_clock;

use db::TestDb;
use fake_bot::{FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook};
use fake_wuzapi_server::FakeWuzApiServer;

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
    AppState::new(
        store.clone(),
        dispatcher,
        Providers::new(reqwest::Client::new()),
        clock,
    )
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
        let matcher = ChatMatcher::Chat(ChatId(chat.to_owned()));
        self.route_with(account, matcher, Conditions::default())
            .await;
    }

    async fn route_with(&self, account: &str, matcher: ChatMatcher, conditions: Conditions) {
        self.store
            .insert_route(NewRoute {
                account: AccountId(account.to_owned()),
                matcher,
                conditions: conditions.validate().unwrap(),
                bots: [BotId("alpha".to_owned())].into(),
                enabled: true,
            })
            .await
            .unwrap();
    }

    async fn connect(&self) -> tokio_postgres::Client {
        let (client, connection) = tokio_postgres::connect(&self.db.url(), tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        client
    }

    async fn sql(&self, statement: &str) {
        self.connect().await.batch_execute(statement).await.unwrap();
    }

    async fn saved(&self, expected: &[(AccountId, LidPhone)]) {
        let client = self.connect().await;
        let select = "SELECT account, lid, phone FROM lid_phones ORDER BY account, lid";
        bounded("the saved pairs", async {
            loop {
                let rows = client.query(select, &[]).await.unwrap();
                let saved: Vec<_> = rows
                    .iter()
                    .map(|row| {
                        let pair = LidPhone::new(row.get("lid"), row.get("phone")).unwrap();
                        (AccountId(row.get("account")), pair)
                    })
                    .collect();
                if saved == expected {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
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

thread_local! {
    static LOGGED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct ThreadLog;

impl Write for ThreadLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LOGGED.with_borrow_mut(|logged| logged.extend_from_slice(bytes));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_logs() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(|| ThreadLog)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("install the log capture");
    });
}

fn logged() -> String {
    LOGGED.with_borrow(|logged| String::from_utf8(logged.clone()).unwrap())
}

fn lid_answer(lid: &str) -> (StatusCode, String) {
    let data = json!({"jid": "ignored", "lid": lid});
    let body = json!({"code": 200, "success": true, "data": data});
    (StatusCode::OK, body.to_string())
}

fn lookup_path(phone: &str) -> String {
    format!("/api/user/lid/{phone}")
}

async fn requested(receiver: &mut UnboundedReceiver<Request<String>>) -> String {
    let request = bounded("a lookup", receiver.recv())
        .await
        .expect("the fake WuzAPI is running");
    assert_eq!(request.headers()["token"], "provider-token");
    request.uri().path().to_owned()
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
    let lock = h.connect().await;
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
    h.saved(&[pair(SECOND_LID)]).await;
    assert_eq!(h.delivered_text().await, "old owner");
    assert_eq!(h.delivered_text().await, "new owner");
    h.state = app_state(&h.store);
    let app = h.serve().await;
    post(&app, "main", &direct_message(FIRST_LID, None, "stale")).await;
    post(&app, "main", &direct_message(SECOND_LID, None, "control")).await;

    assert_eq!(h.delivered_text().await, "control");
}

#[tokio::test]
async fn rule_phone_is_looked_up_after_reload() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    let [chat, blocked, allowed, granted] =
        [0, 1, 2, 3].map(|last| format!("550000000000{last}@s.whatsapp.net"));
    let known = lookup_path(&chat);
    let (base_url, mut lookups) = FakeWuzApiServer::start(move |path| {
        ready(match path == known {
            true => lid_answer(FIRST_LID),
            false => (StatusCode::NOT_FOUND, String::new()),
        })
    })
    .await;
    h.store
        .upsert_account(&Account {
            base_url: base_url.clone(),
            ..account("main")
        })
        .await
        .unwrap();
    h.store
        .upsert_account(&Account {
            base_url,
            enabled: false,
            ..account("off")
        })
        .await
        .unwrap();
    h.route("main", &chat).await;
    h.route("off", "5500000000009@s.whatsapp.net").await;
    let conditions = Conditions {
        sender_allow: Some([ChatId(allowed.clone())].into()),
        sender_block: [ChatId(blocked.clone())].into(),
        ..Conditions::default()
    };
    h.route_with("main", ChatMatcher::AllGroups, conditions)
        .await;
    h.store
        .insert_grant(&SendGrant {
            bot: BotId("alpha".to_owned()),
            account: AccountId("main".to_owned()),
            matcher: ChatMatcher::Chat(ChatId(granted.clone())),
        })
        .await
        .unwrap();
    tokio::spawn(look_up_lids(h.state.clone()));
    let app = h.serve().await;

    for phone in [&chat, &blocked, &allowed, &granted] {
        assert_eq!(requested(&mut lookups).await, lookup_path(phone));
    }
    post(&app, "main", &direct_message(FIRST_LID, None, "looked up")).await;
    assert_eq!(h.delivered_text().await, "looked up");
    bounded("the reload", h.state.reload()).await.unwrap();
    for phone in [&blocked, &allowed, &granted] {
        assert_eq!(requested(&mut lookups).await, lookup_path(phone));
    }
}

#[tokio::test]
async fn lookup_failure_does_not_stop_reload_or_webhooks() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    capture_logs();
    let (base_url, mut lookups) = FakeWuzApiServer::start(|_| pending()).await;
    h.store
        .upsert_account(&Account {
            base_url,
            ..account("main")
        })
        .await
        .unwrap();
    let conditions = Conditions {
        sender_block: [ChatId("5500000000001@s.whatsapp.net".to_owned())].into(),
        ..Conditions::default()
    };
    h.route_with(
        "main",
        ChatMatcher::Chat(ChatId(FIRST_LID.to_owned())),
        conditions,
    )
    .await;
    tokio::spawn(look_up_lids(h.state.clone()));
    let app = h.serve().await;
    let first = requested(&mut lookups).await;

    bounded("the reload", h.state.reload()).await.unwrap();
    post(&app, "main", &direct_message(FIRST_LID, None, "delivered")).await;

    assert_eq!(h.delivered_text().await, "delivered");
    assert_eq!(requested(&mut lookups).await, first);
    let logs = logged();
    let warned = |message: &str| {
        let mut lines = logs.lines().filter(|line| line.contains(message));
        let line = lines.next().expect("the warning was logged").to_owned();
        assert_eq!(lines.next(), None);
        line
    };
    let failure = warned("could not look up LIDs");
    assert!(failure.contains("account=main failed=1 classes=timeout"));
    assert!(warned("a blocked number has no known LID").contains("route=1"));
    assert!(!logs.contains("550000000000"));
    assert!(!logs.contains("provider-token"));
}

#[tokio::test]
async fn a_looked_up_pair_does_not_replace_one_an_event_taught_meanwhile() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    let second_phone = "5500000000001@s.whatsapp.net";
    let release = Arc::new(Notify::new());
    let held = lookup_path(PHONE);
    let released = release.clone();
    let (base_url, mut lookups) = FakeWuzApiServer::start(move |path| {
        let answer = match path == held {
            true => lid_answer(FIRST_LID),
            false => (StatusCode::NOT_FOUND, String::new()),
        };
        let released = released.clone();
        async move {
            released.notified().await;
            answer
        }
    })
    .await;
    h.store
        .upsert_account(&Account {
            base_url,
            ..account("main")
        })
        .await
        .unwrap();
    h.route("main", PHONE).await;
    h.route("main", second_phone).await;
    tokio::spawn(look_up_lids(h.state.clone()));
    let app = h.serve().await;
    assert_eq!(requested(&mut lookups).await, lookup_path(PHONE));

    post(
        &app,
        "main",
        &direct_message(SECOND_LID, Some(PHONE), "taught"),
    )
    .await;
    release.notify_one();
    assert_eq!(requested(&mut lookups).await, lookup_path(second_phone));
    post(&app, "main", &direct_message(FIRST_LID, None, "looked up")).await;
    post(&app, "main", &direct_message(SECOND_LID, None, "control")).await;

    assert_eq!(h.delivered_text().await, "taught");
    assert_eq!(h.delivered_text().await, "control");
}

#[tokio::test]
async fn a_pair_whose_write_failed_is_saved_by_a_later_drain_in_learning_order() {
    let Some(h) = Harness::start().await else {
        return;
    };
    capture_logs();
    let app = h.serve().await;
    h.sql("ALTER TABLE lid_phones ADD CONSTRAINT refused CHECK (false) NOT VALID")
        .await;
    let third_lid = "100000000000003@lid";
    let second_phone = "5500000000001@s.whatsapp.net";

    for (lid, phone) in [
        (FIRST_LID, PHONE),
        (SECOND_LID, PHONE),
        (third_lid, second_phone),
    ] {
        post(&app, "main", &direct_message(lid, Some(phone), "taught")).await;
    }
    bounded("the failed writes", async {
        while logged().matches("could not save a LID").count() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    h.sql("ALTER TABLE lid_phones DROP CONSTRAINT refused")
        .await;
    bounded("the reload", h.state.reload()).await.unwrap();

    let third = LidPhone::new(third_lid, second_phone).unwrap();
    h.saved(&[pair(SECOND_LID), (AccountId("main".to_owned()), third)])
        .await;
    assert!(!logged().contains("550000000000"));
}

#[tokio::test]
async fn a_pair_of_a_deleted_account_does_not_block_the_pairs_behind_it() {
    let Some(h) = Harness::start().await else {
        return;
    };
    h.store.upsert_account(&account("other")).await.unwrap();
    let app = h.serve().await;
    h.sql("DELETE FROM accounts WHERE id = 'other'").await;

    post(
        &app,
        "other",
        &direct_message(FIRST_LID, Some(PHONE), "gone"),
    )
    .await;
    post(
        &app,
        "main",
        &direct_message(SECOND_LID, Some(PHONE), "kept"),
    )
    .await;

    h.saved(&[pair(SECOND_LID)]).await;
}

#[tokio::test]
async fn an_account_created_again_learns_and_saves_its_pairs_anew() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let app = h.serve().await;
    let body = direct_message(FIRST_LID, Some(PHONE), "taught");
    post(&app, "main", &body).await;
    h.saved(&[pair(FIRST_LID)]).await;
    h.sql("DELETE FROM accounts WHERE id = 'main'").await;
    bounded("the reload", h.state.reload()).await.unwrap();
    h.store.upsert_account(&account("main")).await.unwrap();
    bounded("the reload", h.state.reload()).await.unwrap();

    post(&app, "main", &body).await;

    h.saved(&[pair(FIRST_LID)]).await;
}

#[tokio::test]
async fn a_lookup_reads_each_kind_of_provider_answer() {
    let plain = lookup_path(PHONE);
    let paired = || Ok(Some(LidPhone::new(FIRST_LID, PHONE).unwrap()));
    let device_lid = "100000000000001:5@lid";
    let cases = [
        (
            "",
            PHONE,
            (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            plain.clone(),
            Err(ProviderError::Status(500)),
        ),
        (
            "",
            PHONE,
            (StatusCode::UNAUTHORIZED, String::new()),
            plain.clone(),
            Err(ProviderError::Status(401)),
        ),
        (
            "",
            PHONE,
            (StatusCode::OK, "{".to_owned()),
            plain.clone(),
            Err(ProviderError::InvalidResponse),
        ),
        ("", PHONE, lid_answer(device_lid), plain.clone(), paired()),
        (
            "",
            PHONE,
            lid_answer(PHONE),
            plain,
            Err(ProviderError::InvalidResponse),
        ),
        (
            "deep/prefix",
            PHONE,
            lid_answer(FIRST_LID),
            format!("/api/deep/prefix/user/lid/{PHONE}"),
            paired(),
        ),
        (
            "",
            "55/00?00@s.whatsapp.net",
            (StatusCode::NOT_FOUND, String::new()),
            lookup_path("55%2F00%3F00@s.whatsapp.net"),
            Ok(None),
        ),
    ];
    let providers = Providers::new(reqwest::Client::new());
    let wuzapi = providers.for_kind(ProviderKind::WuzApi);

    for (prefix, phone, answer, path, expected) in cases {
        let (base_url, mut lookups) = FakeWuzApiServer::start(move |_| ready(answer.clone())).await;
        let account = Account {
            base_url: base_url.join(prefix).unwrap(),
            ..account("main")
        };

        let found = bounded(
            "the lookup answer",
            wuzapi.lookup_lid(&account, &ChatId(phone.to_owned())),
        )
        .await;

        assert_eq!(requested(&mut lookups).await, path);
        assert_eq!(found, expected, "{path}");
    }
}
