#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/form_reader.rs"]
mod form_reader;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/unescape.rs"]
mod unescape;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio::time::timeout;
use zaporteiro::crypto::sign;
use zaporteiro::delivery::queue::QueueSettings;
use zaporteiro::secret::Secret;
use zaporteiro::timestamp::system_clock;

use admin_harness::{Answer, BOUND, Harness, Session};
use db::TestDb;
use fake_bot::FakeBot;
use fake_wuzapi::{fixture_body, signed_webhook};
use fake_wuzapi_server::FakeWuzApiServer;
use form_reader::{attribute, forms};
use log_capture::logged;

const GROUP: &str = "120363000000000006@g.us";
const PROVIDER_TOKEN: &str = "example-provider-token";
const WEBHOOK_SECRET: &str = "example-webhook-secret";
const MESSAGE: &str = "sample text 3917";
const REPLY: &str = "example reply 8263";

impl Harness {
    async fn submit(
        &self,
        session: &Session,
        shown_on: &str,
        path: &str,
        fields: &[(&str, &str)],
    ) -> Answer {
        let page = self.get(session, shown_on).await;
        assert_eq!(page.status, StatusCode::OK, "{shown_on}: {}", page.body);
        let form = forms(&page.body)
            .into_iter()
            .find(|form| {
                let opening = form.split('>').next().unwrap();
                attribute(opening, "action").as_deref() == Some(path)
            })
            .unwrap_or_else(|| panic!("{shown_on} has a form for {path}: {}", page.body));
        let opening = form.split('>').next().unwrap();
        assert_eq!(
            attribute(opening, "hx-post").as_deref(),
            Some(path),
            "{opening}"
        );
        for (name, _) in fields {
            let field = format!(r#" name="{name}""#);
            assert!(form.contains(&field), "{path} has {name}: {form}");
        }
        let answer = self.post(session, path, fields).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.body);
        answer
    }
}

fn shown_once<'a>(answer: &'a Answer, field: &str) -> &'a str {
    let (_, rest) = answer
        .body
        .split_once(&format!(r#"<code class="secret" id="{field}""#))
        .unwrap_or_else(|| panic!("the page shows {field}: {}", answer.body));
    let (_, value) = rest.split_once('>').unwrap();
    value.split('<').next().unwrap()
}

#[tokio::test]
async fn message_flows_from_webhook_to_bot_and_reply_back() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let h = Harness::empty(db, system_clock(), QueueSettings::default()).await;
    assert_eq!(h.stored().await, [""; 0]);
    let (provider_url, mut provider_calls) = FakeWuzApiServer::start(|_, _| {
        let data = json!({"Details": "Sent", "Timestamp": 1700000000, "Id": "3EB0SENT"});
        let body = json!({"code": 200, "success": true, "data": data});
        std::future::ready((StatusCode::OK, body.to_string()))
    })
    .await;
    let (bot_url, mut deliveries) = FakeBot::start(|_| Some(StatusCode::OK)).await;
    let session = h.log_in().await;

    h.submit(
        &session,
        "/accounts",
        "/accounts",
        &[
            ("id", "main"),
            ("provider", "wuzapi"),
            ("base_url", provider_url.as_str()),
            ("token", PROVIDER_TOKEN),
            ("webhook_secret", WEBHOOK_SECRET),
            ("enabled", "on"),
        ],
    )
    .await;
    let created = h
        .submit(
            &session,
            "/bots",
            "/bots",
            &[
                ("id", "echo"),
                ("name", "Echo bot"),
                ("delivery_url", bot_url.as_str()),
                ("format", "raw:wuzapi"),
                ("enabled", "on"),
            ],
        )
        .await;
    let token = shown_once(&created, "bot-token");
    let signing_secret = Secret::new(shown_once(&created, "bot-signing-secret").to_owned());
    h.submit(
        &session,
        "/accounts/main/routes/new",
        "/accounts/main/routes",
        &[
            ("matcher", "chat"),
            ("chat_typed", GROUP),
            ("kind", "message"),
            ("bot", "echo"),
            ("enabled", "on"),
        ],
    )
    .await;
    h.submit(
        &session,
        "/accounts/main/grants/echo",
        "/accounts/main/grants/echo",
        &[("matcher", "chat"), ("chat_typed", GROUP)],
    )
    .await;

    let body = fixture_body("message-conversation-group-from-other");
    let secret = Secret::new(WEBHOOK_SECRET.to_owned());
    assert!(body.contains(MESSAGE), "{body}");
    let received = h.send(signed_webhook("main", &secret, &body)).await;
    assert_eq!(received.status, StatusCode::OK);

    let delivery = timeout(BOUND, deliveries.recv())
        .await
        .expect("timed out: the delivery to the bot")
        .unwrap();
    assert!(!delivery.delivery_id.is_empty());
    assert_eq!(delivery.content_type, "application/json");
    assert_eq!(
        delivery.signature,
        sign(&signing_secret, delivery.body.as_bytes())
    );
    let delivered: Value = serde_json::from_str(&delivery.body).unwrap();
    let captured: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(delivered["raw"], captured);
    assert!(delivered.get("event").is_none(), "{}", delivery.body);

    assert!(
        provider_calls.try_recv().is_err(),
        "the provider was called before the bot's command"
    );
    let command = json!({"sendText": {"chat": {"id": GROUP}, "text": REPLY}});
    let request = Request::post("/v1/accounts/main/commands")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(command.to_string()))
        .unwrap();
    let answer = h.send(request).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);

    let sent = timeout(BOUND, provider_calls.recv())
        .await
        .expect("timed out: the send to WuzAPI")
        .unwrap();
    assert_eq!(sent.uri().path(), "/api/chat/send/text");
    assert_eq!(sent.headers()["token"], PROVIDER_TOKEN);
    let sent: Value = serde_json::from_str(sent.body()).unwrap();
    assert_eq!(sent["Phone"], GROUP);
    assert_eq!(sent["Body"], REPLY);

    let activity = timeout(BOUND, async {
        loop {
            let page = h.get(&session, "/activity/echo").await;
            if page.body.contains(r#"<li class="delivery"#) {
                return page;
            }
        }
    })
    .await
    .expect("timed out: the delivery on the activity page");
    assert_eq!(activity.body.matches(r#"<li class="delivery""#).count(), 1);
    for part in [
        "<strong>Delivered</strong>",
        &format!("<code>{GROUP}</code>"),
        "Account main · Messages · 1 attempt ·",
    ] {
        assert!(activity.body.contains(part), "{part}: {}", activity.body);
    }
    let logs = logged();
    for private in [
        GROUP,
        token,
        signing_secret.expose(),
        PROVIDER_TOKEN,
        WEBHOOK_SECRET,
        MESSAGE,
        REPLY,
    ] {
        assert!(!logs.contains(private), "{logs}");
    }
}
