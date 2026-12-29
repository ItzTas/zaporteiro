#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/held_bot.rs"]
mod held_bot;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/movable_clock.rs"]
mod movable_clock;

use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, DownloadSettings, router};
use zaporteiro::crypto::hash_token;
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::direct::DirectPermission;
use zaporteiro::journal::Journal;
use zaporteiro::model::{Account, AccountId, Bot, BotId, ChatId, DeliveryTarget};
use zaporteiro::model::{Format, ProviderKind};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::secret::Secret;
use zaporteiro::store::Store;

use db::TestDb;
use fake_wuzapi::{fixture_body, signed_webhook};
use fake_wuzapi_server::FakeWuzApiServer;
use fixtures::{GROUP, LID, OTHER_GROUP, OTHER_PHONE, PHONE, TOKEN, failing, refusing, wuzapi};
use held_bot::HeldBot;
use log_capture::{capture_logs, logged};
use movable_clock::movable_clock;

const BOUND: Duration = Duration::from_secs(10);
const STRANGER: &str = "5500000000009@s.whatsapp.net";
const NIGHT: &str = "/v1/accounts/main/direct-sessions/night";

type Answer = fn(&str, &str) -> (StatusCode, String);

struct Harness {
    _db: TestDb,
    store: Arc<Store>,
    app: Router,
    bot: HeldBot,
    requests: UnboundedReceiver<Request<String>>,
    advance: Box<dyn Fn(SignedDuration)>,
    now: Box<dyn Fn() -> Timestamp>,
}

fn account(base_url: reqwest::Url) -> Account {
    Account {
        id: AccountId("main".to_owned()),
        provider: ProviderKind::WuzApi,
        base_url,
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled: true,
    }
}

fn permission() -> DirectPermission {
    DirectPermission {
        bot: BotId("alpha".to_owned()),
        account: AccountId("main".to_owned()),
        group: ChatId(GROUP.to_owned()),
        minutes: 120,
    }
}

impl Harness {
    async fn start() -> Option<Self> {
        Self::answering(wuzapi).await
    }

    async fn answering(answer: Answer) -> Option<Self> {
        Self::serving(move |path: &str, body: &str| ready(answer(path, body))).await
    }

    async fn serving<A>(respond: impl Fn(&str, &str) -> A + Send + Sync + 'static) -> Option<Self>
    where
        A: Future<Output = (StatusCode, String)> + Send + 'static,
    {
        capture_logs();
        let db = TestDb::create().await?;
        let store = Arc::new(db.store().await);
        let (base_url, requests) = FakeWuzApiServer::start(respond).await;
        let bot = HeldBot::start(|_| StatusCode::OK).await;
        store.upsert_account(&account(base_url)).await.unwrap();
        store
            .upsert_bot(&Bot {
                id: BotId("alpha".to_owned()),
                name: "Alpha bot".to_owned(),
                delivery: Some(DeliveryTarget::Http {
                    url: bot.url.clone(),
                }),
                format: Format::Canonical,
                token_hash: hash_token(TOKEN),
                signing_secret: Secret::new("alpha-signing".to_owned()),
                enabled: true,
            })
            .await
            .unwrap();
        store.set_direct_permission(&permission()).await.unwrap();
        let (clock, advance) = movable_clock();
        let dispatcher = Dispatcher::new(
            Journal::start(store.clone()),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
            clock.clone(),
            QueueSettings::default(),
        );
        let limits = Limits {
            command: BOUND,
            slow: BOUND,
            answer_bytes: 1024 * 1024,
        };
        let now = clock.clone();
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), limits),
            clock,
            DownloadSettings::default(),
        );
        state.reload().await.unwrap();
        let app = router(state, Secret::new(String::new()));
        Some(Self {
            _db: db,
            store,
            app,
            bot,
            requests,
            advance: Box::new(advance),
            now: Box::new(move || now()),
        })
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: String,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(body))
            .unwrap();
        let response = timeout(BOUND, self.app.clone().oneshot(request))
            .await
            .expect("timed out: the answer")
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn put(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::PUT, path, TOKEN, body.to_string()).await
    }

    async fn opens(&self, people: &[&str]) -> Timestamp {
        let (status, body) = self.put(NIGHT, session(people)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["expiresAt"].as_str().unwrap().parse().unwrap()
    }

    async fn closes(&self) {
        let (status, body) = self.call(Method::DELETE, NIGHT, TOKEN, String::new()).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }

    async fn writes_to(&self, chat: &str) -> StatusCode {
        let command = json!({"sendText": {"chat": {"id": chat}, "text": "ping"}});
        let path = "/v1/accounts/main/commands";
        let (status, _) = self
            .call(Method::POST, path, TOKEN, command.to_string())
            .await;
        status
    }

    async fn whatsapp_brings(&self, chat: &str, sender: &str, text: &str) {
        let body = message(chat, sender, text);
        let secret = Secret::new("fixture-secret".to_owned());
        let webhook = signed_webhook("main", &secret, &body);
        let response = timeout(BOUND, self.app.clone().oneshot(webhook))
            .await
            .expect("timed out: the webhook answer")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    async fn delivered_text(&mut self) -> String {
        let (_, body) = timeout(BOUND, self.bot.received.recv())
            .await
            .expect("timed out: a delivery")
            .expect("the bot is running");
        let delivery: Value = serde_json::from_str(&body).unwrap();
        delivery["event"]["message"]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

fn session(people: &[&str]) -> Value {
    json!({"groupId": GROUP, "participantIds": people})
}

fn message(chat: &str, sender: &str, text: &str) -> String {
    let mut body: Value =
        serde_json::from_str(&fixture_body("message-conversation-group-from-other")).unwrap();
    let info = &mut body["event"]["Info"];
    info["Chat"] = chat.into();
    info["Sender"] = sender.into();
    for alternative in ["SenderAlt", "RecipientAlt"] {
        info[alternative] = "".into();
    }
    info["IsGroup"] = false.into();
    body["event"]["Message"] = json!({"conversation": text});
    body.to_string()
}

#[tokio::test]
async fn a_session_opens_the_private_chats_of_the_players_until_it_ends() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.bot.release();
    assert_eq!(h.writes_to(PHONE).await, StatusCode::FORBIDDEN);

    let until = h.opens(&[PHONE, OTHER_PHONE]).await;

    let limit = (h.now)() + SignedDuration::from_mins(120);
    assert_eq!(until.as_microsecond(), limit.as_microsecond());
    h.whatsapp_brings(STRANGER, STRANGER, "not a player").await;
    h.whatsapp_brings(PHONE, OTHER_PHONE, "written by another player")
        .await;
    h.whatsapp_brings(PHONE, PHONE, "a move").await;
    assert_eq!(h.delivered_text().await, "a move");
    assert_eq!(h.writes_to(PHONE).await, StatusCode::OK);
    assert_eq!(h.writes_to(STRANGER).await, StatusCode::FORBIDDEN);

    h.closes().await;
    h.closes().await;

    assert_eq!(h.writes_to(PHONE).await, StatusCode::FORBIDDEN);
    h.whatsapp_brings(PHONE, PHONE, "after the end").await;
    h.opens(&[PHONE]).await;
    h.whatsapp_brings(PHONE, PHONE, "a second game").await;
    assert_eq!(h.delivered_text().await, "a second game");
    let logs = logged();
    assert!(logs.contains("direct session changed"), "{logs}");
    for secret in ["5500000000", "120363", "a move"] {
        assert!(!logs.contains(secret), "{secret}: {logs}");
    }
}

#[tokio::test]
async fn a_player_named_by_phone_number_is_known_by_the_lid_too() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.bot.release();

    h.opens(&[PHONE]).await;

    h.whatsapp_brings(LID, LID, "from the LID").await;
    assert_eq!(h.delivered_text().await, "from the LID");
    assert_eq!(h.writes_to(LID).await, StatusCode::OK);
}

#[tokio::test]
async fn a_session_ends_by_itself_and_cannot_be_renewed_past_the_limit() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let until = h.opens(&[PHONE]).await;

    (h.advance)(SignedDuration::from_mins(119));
    let renewed = h.opens(&[PHONE]).await;

    assert_eq!(renewed, until);
    assert_eq!(h.writes_to(PHONE).await, StatusCode::OK);
    (h.advance)(SignedDuration::from_mins(1));
    assert_eq!(h.writes_to(PHONE).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_move_still_queued_when_the_game_ends_is_not_delivered() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.opens(&[PHONE]).await;
    h.whatsapp_brings(PHONE, PHONE, "being delivered").await;
    assert_eq!(h.delivered_text().await, "being delivered");
    h.whatsapp_brings(PHONE, PHONE, "queued").await;

    h.closes().await;
    h.opens(&[OTHER_PHONE]).await;
    h.whatsapp_brings(OTHER_PHONE, OTHER_PHONE, "of the next game")
        .await;
    h.bot.release();

    assert_eq!(h.delivered_text().await, "of the next game");
}

#[tokio::test]
async fn a_move_still_queued_when_the_time_is_over_is_not_delivered() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.opens(&[PHONE]).await;
    h.whatsapp_brings(PHONE, PHONE, "being delivered").await;
    assert_eq!(h.delivered_text().await, "being delivered");
    h.whatsapp_brings(PHONE, PHONE, "queued").await;

    (h.advance)(SignedDuration::from_mins(120));
    h.opens(&[OTHER_PHONE]).await;
    h.whatsapp_brings(OTHER_PHONE, OTHER_PHONE, "of the next game")
        .await;
    h.bot.release();

    assert_eq!(h.delivered_text().await, "of the next game");
}

#[tokio::test]
async fn sessions_that_break_the_rules_are_refused() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    let many: Vec<String> = (0..257).map(|n| format!("55{n:011}@lid")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let long_name = format!("/v1/accounts/main/direct-sessions/{}", "n".repeat(65));
    let in_a_person = json!({"groupId": PHONE, "participantIds": [PHONE]});
    let unknown_field = json!({"groupId": GROUP, "participantIds": [PHONE], "minutes": 5});
    for (path, body) in [
        (NIGHT, session(&[])),
        (NIGHT, session(&[GROUP])),
        (NIGHT, session(&["5500000000000"])),
        (NIGHT, session(&many)),
        (NIGHT, in_a_person),
        (NIGHT, unknown_field),
        (long_name.as_str(), session(&[PHONE])),
        ("/v1/accounts/main/direct-sessions/a%20b", session(&[PHONE])),
    ] {
        let (status, answer) = h.put(path, body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path} {body}");
        assert_eq!(answer["code"], "COMMAND_ERROR_CODE_INVALID", "{answer}");
    }
    let elsewhere = json!({"groupId": OTHER_GROUP, "participantIds": [PHONE]});

    let (status, answer) = h.put(NIGHT, elsewhere).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(answer["code"], "COMMAND_ERROR_CODE_NOT_GRANTED");
    let unknown_account = "/v1/accounts/backup/direct-sessions/night";
    let (status, _) = h.put(unknown_account, session(&[PHONE])).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for method in [Method::PUT, Method::DELETE] {
        let body = session(&[PHONE]).to_string();
        let (status, _) = h.call(method, NIGHT, "another-token", body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    assert!(h.requests.try_recv().is_err(), "WuzAPI was asked");
}

#[tokio::test]
async fn one_person_outside_the_group_refuses_the_whole_session() {
    let Some(h) = Harness::start().await else {
        return;
    };

    let (status, answer) = h.put(NIGHT, session(&[PHONE, STRANGER])).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["message"], "a participant is not in the group");
    assert!(h.store.direct_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_failing_wuzapi_opens_nothing() {
    for answer in [failing, refusing] {
        let Some(h) = Harness::answering(answer).await else {
            return;
        };

        let (status, answer) = h.put(NIGHT, session(&[PHONE])).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(answer["code"], "COMMAND_ERROR_CODE_PROVIDER_ERROR");
        assert!(h.store.direct_sessions().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_permission_removed_while_wuzapi_answers_refuses_the_session() {
    let gate = Arc::new(Semaphore::new(0));
    let held = gate.clone();
    let respond = move |path: &str, body: &str| {
        let (answer, held) = (wuzapi(path, body), held.clone());
        async move {
            held.acquire().await.unwrap().forget();
            answer
        }
    };
    let Some(mut h) = Harness::serving(respond).await else {
        return;
    };
    let removed = permission();
    let removal = async {
        timeout(BOUND, h.requests.recv())
            .await
            .expect("timed out: the group lookup");
        h.store
            .delete_direct_permission(&removed.bot, &removed.account, &removed.group)
            .await
            .unwrap();
        gate.add_permits(1);
    };
    let request = Request::put(NIGHT)
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::from(session(&[PHONE]).to_string()))
        .unwrap();

    let (answer, ()) = tokio::join!(h.app.clone().oneshot(request), removal);

    assert_eq!(answer.unwrap().status(), StatusCode::FORBIDDEN);
    assert!(h.store.direct_sessions().await.unwrap().is_empty());
}
