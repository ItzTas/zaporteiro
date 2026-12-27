#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/admin_writes.rs"]
mod admin_writes;
#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::sync::{Arc, Mutex};

use axum::http::{Request, StatusCode};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use zaporteiro::crypto::verify;
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{AccountId, ChatId, DeliveryTarget};
use zaporteiro::rules::{ChatMatcher, Conditions, Route};
use zaporteiro::secret::Secret;
use zaporteiro::timestamp::Clock;

use admin_harness::{Answer, BOUND, Harness, Session, bot};
use admin_writes::{
    assert_no_secret, assert_scrolls_errors_to_the_top, assert_scrolls_to_the_flash,
    assert_scrolls_to_the_rejection, assert_writers_disable_themselves, break_routing,
    post_while_the_table_vanishes, start_with_database,
};
use fake_bot::{FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook};
use fake_wuzapi_server::FakeWuzApiServer;
use log_capture::logged;

const GROUP: &str = "120363000000000006@g.us";
const OTHER_GROUP: &str = "120363000000000000@g.us";
const PERSON: &str = "5500000000000@s.whatsapp.net";
const LID: &str = "100000000000000@lid";
const CREATE: &str = "/accounts/main/routes";
const NEW: &str = "/accounts/main/routes/new";

type Fields<'a> = Vec<(&'a str, &'a str)>;

#[derive(Clone)]
struct Provider {
    groups: Option<Value>,
    users: Option<Value>,
    held: Option<(&'static str, Arc<Semaphore>)>,
}

impl Provider {
    fn with_groups(groups: &[(&str, &str)]) -> Self {
        let groups: Vec<Value> = groups
            .iter()
            .map(|(id, name)| json!({"JID": id, "Name": name}))
            .collect();
        Self {
            groups: Some(json!({"Groups": groups})),
            users: None,
            held: None,
        }
    }

    fn with_users(users: &[(&str, bool, &str)]) -> Self {
        let users: Vec<Value> = users
            .iter()
            .map(|(query, found, jid)| {
                json!({"Query": query, "IsInWhatsapp": found, "JID": jid, "VerifiedName": ""})
            })
            .collect();
        Self {
            users: Some(json!({"Users": users})),
            ..Self::with_groups(&[])
        }
    }

    fn down() -> Self {
        Self {
            groups: None,
            users: None,
            held: None,
        }
    }

    fn holding(self, path: &'static str) -> (Self, Arc<Semaphore>) {
        let release = Arc::new(Semaphore::new(0));
        let provider = Self {
            held: Some((path, release.clone())),
            ..self
        };
        (provider, release)
    }

    fn answer(&self, path: &str) -> (StatusCode, String) {
        let data = match path {
            "/api/group/list" => self.groups.clone(),
            "/api/user/check" => self.users.clone(),
            _ => None,
        };
        let Some(data) = data else {
            return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
        };
        let body = json!({"code": 200, "success": true, "data": data});
        (StatusCode::OK, body.to_string())
    }
}

struct Calls(UnboundedReceiver<Request<String>>);

impl Calls {
    fn to(&mut self, path: &str) -> Vec<String> {
        std::iter::from_fn(|| self.0.try_recv().ok())
            .filter(|request| request.uri().path() == path)
            .map(Request::into_body)
            .collect()
    }

    async fn next(&mut self) -> Request<String> {
        timeout(BOUND, self.0.recv())
            .await
            .expect("timed out: a call to the provider")
            .unwrap()
    }
}

impl Harness {
    async fn provider(&self, provider: Provider) -> Calls {
        let (base_url, calls) = FakeWuzApiServer::start(move |path, _| {
            let answer = provider.answer(path);
            let held = provider.held.clone().filter(|(held, _)| *held == path);
            async move {
                if let Some((_, release)) = held {
                    release.acquire().await.unwrap().forget();
                }
                answer
            }
        })
        .await;
        let account = admin_harness::account(base_url);
        self.store.upsert_account(&account).await.unwrap();
        self.reload().await;
        Calls(calls)
    }

    async fn delivering_bot(&self) -> UnboundedReceiver<ReceivedDelivery> {
        let (url, deliveries) = FakeBot::start(|_| Some(StatusCode::OK)).await;
        let mut bot = bot();
        bot.delivery = Some(DeliveryTarget::Http { url });
        self.store.upsert_bot(&bot).await.unwrap();
        self.reload().await;
        deliveries
    }

    async fn group_message(&self) {
        let status = self.webhook("main", "fixture-secret").await;
        assert_eq!(status, StatusCode::OK);
    }

    async fn event(&self, fixture: &str) {
        let secret = Secret::new("fixture-secret".to_owned());
        let request = signed_webhook("main", &secret, &fixture_body(fixture));
        assert_eq!(self.send(request).await.status, StatusCode::OK);
    }

    async fn routes(&self) -> Vec<Route> {
        self.store.routes().await.unwrap()
    }

    async fn only_route(&self) -> Route {
        let mut routes = self.routes().await;
        assert_eq!(routes.len(), 1);
        routes.remove(0)
    }

    async fn stored_with_routes(&self) -> Vec<String> {
        let routes = self.routes().await;
        let routes = routes.iter().map(|route| {
            format!(
                "{} {} {:?} {:?} {:?} {}",
                route.id.0,
                route.account.0,
                route.matcher,
                route.conditions.source(),
                route.bots,
                route.enabled
            )
        });
        self.stored().await.into_iter().chain(routes).collect()
    }

    async fn create(&self, session: &Session, fields: &[(&str, &str)]) -> String {
        let answer = self.post(session, CREATE, fields).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.header("hx-push-url").to_owned()
    }
}

fn route_of<'a>(matcher: &'a str, more: &[(&'a str, &'a str)]) -> Fields<'a> {
    let mut fields = vec![("matcher", matcher), ("bot", "alpha"), ("enabled", "on")];
    fields.extend_from_slice(more);
    fields
}

fn chat_route<'a>(more: &[(&'a str, &'a str)]) -> Fields<'a> {
    let mut fields = route_of("chat", &[("kind", "message")]);
    fields.extend_from_slice(more);
    fields
}

fn group_route<'a>(more: &[(&'a str, &'a str)]) -> Fields<'a> {
    let mut fields = chat_route(&[("chat", GROUP)]);
    fields.extend_from_slice(more);
    fields
}

fn unescaped(text: &str) -> String {
    [
        ("&#34;", "\""),
        ("&#39;", "'"),
        ("&#60;", "<"),
        ("&#62;", ">"),
        ("&#38;", "&"),
    ]
    .iter()
    .fold(text.to_owned(), |text, (entity, plain)| {
        text.replace(entity, plain)
    })
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let (_, rest) = tag.split_once(&format!(r#" {name}=""#))?;
    rest.split('"').next().map(unescaped)
}

fn has_flag(tag: &str, flag: &str) -> bool {
    let tag = tag.split('>').next().unwrap();
    tag.split_whitespace().any(|part| part == flag)
}

fn submitted(body: &str) -> Vec<(String, String)> {
    let (_, form) = body
        .split_once(r#"<form id="route-form""#)
        .unwrap_or_else(|| panic!("the page has the route form: {body}"));
    let form = form.split("</form>").next().unwrap();
    let mut fields = Vec::new();
    let mut select: Option<(String, Vec<(String, bool)>)> = None;
    for tag in form.split('<') {
        let name = attribute(tag, "name");
        if tag.starts_with("input ") {
            let kind = attribute(tag, "type").unwrap_or_default();
            let ticked = matches!(kind.as_str(), "checkbox" | "radio");
            if ticked && !has_flag(tag, "checked") {
                continue;
            }
            let value = attribute(tag, "value").unwrap_or_else(|| match ticked {
                true => "on".to_owned(),
                false => String::new(),
            });
            fields.push((name.unwrap(), value));
        } else if tag.starts_with("textarea ") {
            let (_, content) = tag.split_once('>').unwrap();
            fields.push((name.unwrap(), unescaped(content)));
        } else if tag.starts_with("select ") {
            select = Some((name.unwrap(), Vec::new()));
        } else if tag.starts_with("option ") {
            let (_, options) = select.as_mut().unwrap();
            options.push((attribute(tag, "value").unwrap(), has_flag(tag, "selected")));
        } else if tag.starts_with("/select") {
            let (name, options) = select.take().unwrap();
            let chosen = options
                .iter()
                .find(|(_, selected)| *selected)
                .or(options.first());
            fields.push((name, chosen.unwrap().0.clone()));
        }
    }
    fields
}

fn borrowed(fields: &[(String, String)]) -> Fields<'_> {
    fields
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

fn values(fields: &[(String, String)], wanted: &str) -> Vec<String> {
    fields
        .iter()
        .filter(|(name, _)| name == wanted)
        .map(|(_, value)| value.clone())
        .collect()
}

fn assert_error(answer: &Answer, field: &str, message: &str) {
    let error = format!("route-{field}-error");
    let id = format!(r#" id="route-{field}""#);
    let tag = answer
        .body
        .split('<')
        .find(|tag| tag.contains(&id))
        .unwrap_or_else(|| panic!("there is a {field} field: {}", answer.body));
    assert!(tag.contains(&error), "{field}: {tag}");
    let shown = answer
        .body
        .split('<')
        .find(|tag| tag.contains(&format!(r#"id="{error}""#)))
        .unwrap_or_else(|| panic!("{field} shows its error: {}", answer.body));
    assert!(unescaped(shown).contains(message), "{field}: {shown}");
}

async fn delivered(deliveries: &mut UnboundedReceiver<ReceivedDelivery>) -> ReceivedDelivery {
    timeout(BOUND, deliveries.recv())
        .await
        .expect("timed out: the delivery")
        .unwrap()
}

fn chat(id: &str) -> ChatMatcher {
    ChatMatcher::Chat(ChatId(id.to_owned()))
}

fn ids(raw: &[&str]) -> Vec<ChatId> {
    raw.iter().map(|id| ChatId((*id).to_owned())).collect()
}

#[tokio::test]
async fn creating_a_route_applies_immediately() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut deliveries = h.delivering_bot().await;

    let answer = h.post(&session, CREATE, &group_route(&[])).await;

    assert_scrolls_to_the_flash(&answer, CREATE);
    let route = h.only_route().await;
    assert_eq!(route.matcher, chat(GROUP));
    assert_eq!(*route.conditions.source(), Conditions::default());
    let path = format!("/routes/{}", route.id.0);
    assert_eq!(answer.header("hx-push-url"), path);
    assert!(answer.body.contains(&format!(r#"hx-post="{path}""#)));
    h.group_message().await;
    let delivery = delivered(&mut deliveries).await;
    assert!(delivery.body.contains(GROUP), "{}", delivery.body);
    assert!(!delivery.delivery_id.is_empty());
    assert_eq!(delivery.content_type, "application/json");
    let secret = Secret::new("alpha-signing".to_owned());
    assert!(verify(
        &secret,
        delivery.body.as_bytes(),
        &delivery.signature
    ));
    assert_no_secret(&answer.body);
    assert_scrolls_errors_to_the_top(&h.get(&session, NEW).await);
    let logs = logged();
    assert_no_secret(&logs);
    let line = format!("route created account=main route={}", route.id.0);
    assert!(logs.contains(&line), "{logs}");
    assert!(!logs.contains(GROUP), "{logs}");
}

#[tokio::test]
async fn disabling_and_deleting_a_route_apply_immediately() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut deliveries = h.delivering_bot().await;
    let marker = route_of("account", &[("account_kind", "logged_out")]);
    h.create(&session, &marker).await;
    let path = h.create(&session, &group_route(&[])).await;
    let toggle = format!("{path}/enabled");

    let disabled = h.post(&session, &toggle, &[]).await;
    h.group_message().await;
    h.event("logged-out").await;

    assert_scrolls_to_the_flash(&disabled, &toggle);
    assert!(disabled.body.contains(">Enable<"), "{}", disabled.body);
    let first = delivered(&mut deliveries).await;
    assert!(first.body.contains("LOGGED_OUT"), "{}", first.body);

    let enabled = h.post(&session, &toggle, &[("enabled", "on")]).await;
    h.group_message().await;

    assert!(!enabled.body.contains(">Enable<"), "{}", enabled.body);
    assert!(delivered(&mut deliveries).await.body.contains(GROUP));

    let deleted = h.post(&session, &format!("{path}/delete"), &[]).await;
    h.group_message().await;
    h.event("logged-out").await;

    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(deleted.header("hx-redirect"), "/");
    assert_eq!(h.routes().await.len(), 1);
    let last = delivered(&mut deliveries).await;
    assert!(last.body.contains("LOGGED_OUT"), "{}", last.body);
    let logs = logged();
    for action in ["route disabled", "route enabled", "route deleted"] {
        assert!(logs.contains(action), "{action}: {logs}");
    }
}

#[tokio::test]
async fn a_saved_route_shows_what_was_typed() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let blocked = "5500000000001@s.whatsapp.net";
    let typed = vec![
        ("matcher", "chat"),
        ("chat_typed", PERSON),
        ("kind", "message_edit"),
        ("kind", "reaction"),
        (
            "sender_allow",
            "5500000000000@s.whatsapp.net\n5500000000000@s.whatsapp.net",
        ),
        (
            "sender_block",
            "100000000000000@lid\r\n\r\n5500000000001@s.whatsapp.net\r\n",
        ),
        ("text_op", "starts_with"),
        ("text_value", "  <!ping> & \"go\"  "),
        ("case_sensitive", "on"),
        ("include_from_me", "on"),
        ("bot", "alpha"),
    ];

    let path = h.create(&session, &typed).await;
    let page = h.get(&session, &path).await;

    let fields = submitted(&page.body);
    for (name, expected) in [
        ("matcher", vec!["chat"]),
        ("chat", vec![""]),
        ("chat_typed", vec![PERSON]),
        ("kind", vec!["message_edit", "reaction"]),
        ("sender_allow", vec![PERSON]),
        ("text_op", vec!["starts_with"]),
        ("text_value", vec!["  <!ping> & \"go\"  "]),
        ("case_sensitive", vec!["on"]),
        ("include_from_me", vec!["on"]),
        ("bot", vec!["alpha"]),
        ("enabled", vec![]),
    ] {
        assert_eq!(values(&fields, name), expected, "{name}: {}", page.body);
    }
    let block = values(&fields, "sender_block").remove(0);
    assert_eq!(block.lines().collect::<Vec<_>>(), [LID, blocked]);
    let route = h.only_route().await;
    assert_eq!(route.matcher, chat(PERSON));
    assert!(!route.enabled);
    let text = route.conditions.source().text.clone().unwrap();
    assert_eq!(text.value, "  <!ping> & \"go\"  ");
}

#[tokio::test]
async fn editing_a_route_without_changes_keeps_it() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let group = group_route(&[
        ("kind", "receipt"),
        ("sender_allow", PERSON),
        ("sender_block", LID),
        ("text_op", "regex"),
        ("text_value", r"^!(ping|pong)\b"),
    ]);
    let account = route_of("account", &[("account_kind", "logged_out")]);
    let every = vec![
        ("matcher", "all_direct"),
        ("kind", "message"),
        ("bot", "alpha"),
    ];
    for fields in [&group, &account, &every] {
        h.create(&session, fields).await;
    }
    let before = h.stored_with_routes().await;

    for route in h.routes().await {
        let path = format!("/routes/{}", route.id.0);
        let page = h.get(&session, &path).await;
        let answer = h
            .post(&session, &path, &borrowed(&submitted(&page.body)))
            .await;

        assert_scrolls_to_the_flash(&answer, &path);
    }

    assert_eq!(h.stored_with_routes().await, before);
    assert!(logged().contains("route updated account=main route="));
}

#[tokio::test]
async fn route_form_offers_account_kinds() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let page = h.get(&session, NEW).await;

    assert_eq!(page.status, StatusCode::OK);
    let fields = submitted(&page.body);
    assert_eq!(
        values(&fields, "account_kind"),
        [
            "connected",
            "disconnected",
            "logged_out",
            "pairing_required",
            "history_sync"
        ]
    );
    assert_eq!(values(&fields, "kind"), ["message"]);
    assert_eq!(values(&fields, "matcher"), ["chat"]);
    assert_eq!(values(&fields, "enabled"), ["on"]);
    for value in ["all_groups", "all_direct", "account"] {
        assert!(
            page.body.contains(&format!(r#"value="{value}""#)),
            "{value}"
        );
    }
    assert!(!page.body.contains(r#"name="kind" value="account""#));
    let hint =
        "Only messages and edited messages with text or a caption can match a text condition.";
    assert!(page.body.contains(hint), "{}", page.body);
    assert_writers_disable_themselves(&page, NEW);
}

#[tokio::test]
async fn account_events_reach_the_bot_of_an_account_route() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut deliveries = h.delivering_bot().await;
    let ignored = [
        ("account_kind", "logged_out"),
        ("kind", "message"),
        ("chat", GROUP),
        ("chat_typed", "not a chat"),
        ("sender_block", "not a person"),
        ("text_op", "regex"),
        ("text_value", "("),
        ("include_from_me", "on"),
    ];

    h.create(&session, &route_of("account", &ignored)).await;

    let route = h.only_route().await;
    assert_eq!(route.matcher, ChatMatcher::Account);
    let conditions = route.conditions.source();
    assert_eq!(
        serde_json::to_value(conditions).unwrap(),
        json!({
            "version": 1,
            "kinds": ["account"],
            "account_kinds": ["logged_out"],
            "sender_allow": null,
            "sender_block": [],
            "text": null,
            "include_from_me": false
        })
    );
    h.event("connected").await;
    h.group_message().await;
    h.event("logged-out").await;
    let delivery = delivered(&mut deliveries).await;
    assert!(delivery.body.contains("LOGGED_OUT"), "{}", delivery.body);
    assert!(deliveries.try_recv().is_err());
}

#[tokio::test]
async fn invalid_route_forms_are_422_and_change_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut calls = h.provider(Provider::with_users(&[])).await;
    let existing = h.create(&session, &group_route(&[])).await;
    let before = h.stored_with_routes().await;
    let long = "a".repeat(1001);
    let many: Vec<String> = (0..101)
        .map(|number| format!("55{number:011}@s.whatsapp.net"))
        .collect();
    let many = many.join("\n");
    let typed = ("chat_typed", "+55 00 00000-0000");
    let person = "Type a phone number of 8 to 15 digits, or an id ending in";

    let cases: Vec<(Fields, &str, &str)> = vec![
        (
            route_of("everything", &[("kind", "message")]),
            "matcher",
            "Choose which chats from the list.",
        ),
        (
            chat_route(&[]),
            "chat_typed",
            "Choose a group, or type a phone number or a complete id.",
        ),
        (
            group_route(&[typed]),
            "chat_typed",
            "Choose a group or type a chat, not both.",
        ),
        (
            chat_route(&[("chat_typed", "1234567")]),
            "chat_typed",
            "Type a phone number of 8 to 15 digits, or a complete id",
        ),
        (
            chat_route(&[("chat", "status@broadcast")]),
            "chat",
            "Choose a group from the list.",
        ),
        (
            route_of("all_groups", &[]),
            "kinds",
            "Choose at least one event kind.",
        ),
        (
            route_of("all_groups", &[("kind", "message"), ("kind", "typing")]),
            "kinds",
            "Choose event kinds from the list.",
        ),
        (
            route_of("all_groups", &[("kind", "account")]),
            "kinds",
            "Choose event kinds from the list.",
        ),
        (
            route_of("account", &[]),
            "account_kinds",
            "Choose at least one account event.",
        ),
        (
            route_of("account", &[("account_kind", "banned")]),
            "account_kinds",
            "Choose account events from the list.",
        ),
        (
            group_route(&[("sender_allow", "120363000000000000@g.us")]),
            "sender_allow",
            person,
        ),
        (
            group_route(&[("sender_block", "Fixture Name")]),
            "sender_block",
            person,
        ),
        (
            group_route(&[("sender_allow", &many)]),
            "sender_allow",
            "Keep at most 100 people here.",
        ),
        (
            group_route(&[("sender_block", &many)]),
            "sender_block",
            "Keep at most 100 people here.",
        ),
        (
            group_route(&[("text_op", "like"), ("text_value", "x")]),
            "text_op",
            "Choose a comparison from the list.",
        ),
        (
            group_route(&[("text_value", "ping")]),
            "text_op",
            "Choose how to compare the text, or clear the text.",
        ),
        (
            group_route(&[("text_op", "contains")]),
            "text_value",
            "Type the text to look for, or choose no text condition.",
        ),
        (
            group_route(&[("text_op", "equals"), ("text_value", &long)]),
            "text_value",
            "Use at most 1000 characters.",
        ),
        (
            vec![("matcher", "all_groups"), ("kind", "message")],
            "bots",
            "Choose at least one bot.",
        ),
        (
            group_route(&[("bot", "ghost")]),
            "bots",
            "A chosen bot no longer exists. Choose again.",
        ),
        (
            chat_route(&[typed, ("text_op", "regex"), ("text_value", "(")]),
            "text_value",
            "Fix the pattern",
        ),
        (
            chat_route(&[typed, ("bot", "ghost")]),
            "bots",
            "A chosen bot no longer exists. Choose again.",
        ),
    ];
    for (fields, field, message) in cases {
        for path in [CREATE, &existing] {
            let answer = h.post(&session, path, &fields).await;

            assert_scrolls_to_the_rejection(&answer, path, "route");
            assert_error(&answer, field, message);
        }
    }

    assert_eq!(h.stored_with_routes().await, before);
    assert!(calls.to("/api/user/check").is_empty());
}

#[tokio::test]
async fn a_rejected_route_form_keeps_every_typed_value() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let typed = vec![
        ("matcher", "all_direct"),
        ("chat", GROUP),
        ("chat_typed", "+55 00 00000-0000"),
        ("kind", "presence"),
        ("account_kind", "history_sync"),
        ("sender_allow", "nobody"),
        ("sender_block", "+55 (00) 00000-0001"),
        ("text_op", "equals"),
        ("text_value", "a \"quoted\" <value>"),
        ("case_sensitive", "on"),
        ("include_from_me", "on"),
        ("bot", "alpha"),
    ];

    let answer = h.post(&session, CREATE, &typed).await;

    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    let kept = submitted(&answer.body);
    assert_eq!(borrowed(&kept).len(), typed.len(), "{kept:?}");
    for field in &typed {
        assert!(borrowed(&kept).contains(field), "{field:?}: {kept:?}");
    }
}

#[tokio::test]
async fn invalid_regex_is_422_with_the_reason() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let fields = group_route(&[("text_op", "regex"), ("text_value", "ping(")]);
    let answer = h.post(&session, CREATE, &fields).await;

    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(
        &answer,
        "text_value",
        "regex parse error:\n    ping(\n        ^\n",
    );
    assert_error(&answer, "text_value", "unclosed group");
    assert!(h.routes().await.is_empty());
}

#[tokio::test]
async fn typed_number_is_saved_with_the_id_whatsapp_uses() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let users = [
        ("+5500900000000", true, "550000000000:3@s.whatsapp.net"),
        ("+5500000000001", true, LID),
    ];
    let mut calls = h.provider(Provider::with_users(&users)).await;
    let fields = chat_route(&[
        ("chat_typed", "+55 (00) 90000-0000"),
        ("sender_allow", "5500900000000\n+55 00 00000-0001"),
        ("sender_block", "550000-0000001"),
    ]);

    let answer = h.post(&session, CREATE, &fields).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let asked = calls.to("/api/user/check");
    assert_eq!(asked.len(), 1);
    let asked: Value = serde_json::from_str(&asked[0]).unwrap();
    assert_eq!(
        asked,
        json!({"Phone": ["+5500000000001", "+5500900000000"]})
    );
    let saved = "550000000000@s.whatsapp.net";
    let route = h.only_route().await;
    assert_eq!(route.matcher, chat(saved));
    let conditions = route.conditions.source();
    let allow: Vec<ChatId> = conditions.sender_allow.iter().flatten().cloned().collect();
    assert_eq!(allow, ids(&[LID, saved]));
    let block: Vec<ChatId> = conditions.sender_block.iter().cloned().collect();
    assert_eq!(block, ids(&[LID]));
    assert!(
        !answer.body.contains("could not be checked"),
        "{}",
        answer.body
    );
    let logs = logged();
    assert!(!logs.contains("5500"), "{logs}");
}

#[tokio::test]
async fn number_not_on_whatsapp_is_422() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let users = [
        ("+5500000000000", true, PERSON),
        ("+5500000000001", false, ""),
    ];
    let _calls = h.provider(Provider::with_users(&users)).await;

    for (fields, field) in [
        (
            chat_route(&[("chat_typed", "+55 00 00000-0001")]),
            "chat_typed",
        ),
        (
            group_route(&[("sender_allow", "+5500000000000\n+55 00 00000-0001")]),
            "sender_allow",
        ),
        (
            group_route(&[("sender_block", "5500000000001")]),
            "sender_block",
        ),
    ] {
        let answer = h.post(&session, CREATE, &fields).await;

        assert_scrolls_to_the_rejection(&answer, CREATE, "route");
        assert_error(&answer, field, "+5500000000001 is not on WhatsApp.");
        assert!(!answer.body.contains("+5500000000000 is not"));
    }

    assert!(h.routes().await.is_empty());
}

#[tokio::test]
async fn typed_number_is_saved_unchecked_when_the_provider_fails() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let unusable = [("+5500000000000", true, "120363000000000000@g.us")];

    for provider in [
        Provider::down(),
        Provider::with_users(&[]),
        Provider::with_users(&unusable),
    ] {
        let _calls = h.provider(provider).await;
        let fields = chat_route(&[("chat_typed", "+55 00 00000-0000")]);

        let answer = h.post(&session, CREATE, &fields).await;

        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        let notice = "+5500000000000 could not be checked with WhatsApp, so this route may not \
                      match it. Type the number again later to check it.";
        assert!(answer.body.contains(notice), "{}", answer.body);
    }

    let routes = h.routes().await;
    assert_eq!(routes.len(), 3);
    assert!(routes.iter().all(|route| route.matcher == chat(PERSON)));
    let logs = logged();
    assert!(logs.contains("WARN"), "{logs}");
    assert!(!logs.contains("5500"), "{logs}");
}

#[tokio::test]
async fn typing_an_unchecked_number_again_checks_it() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let _calls = h.provider(Provider::down()).await;
    let fields = group_route(&[("sender_block", "+55 00 00000-0000\n+55 00 00000-0001")]);
    let path = h.post(&session, CREATE, &fields).await;
    let notice = "+5500000000000, +5500000000001 could not be checked with WhatsApp, so this \
                  route may not match them. Type the numbers again later to check them.";
    assert!(path.body.contains(notice), "{}", path.body);
    let path = path.header("hx-push-url").to_owned();
    let other = "5500900000001@s.whatsapp.net";
    let users = [
        ("+5500000000000", true, LID),
        ("+5500000000001", true, other),
    ];
    let mut calls = h.provider(Provider::with_users(&users)).await;

    let answer = h.post(&session, &path, &fields).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(calls.to("/api/user/check").len(), 1);
    assert!(!answer.body.contains("could not be checked"));
    let route = h.only_route().await;
    let block = &route.conditions.source().sender_block;
    assert_eq!(
        block.iter().cloned().collect::<Vec<_>>(),
        ids(&[LID, other])
    );
}

#[tokio::test]
async fn a_waiting_provider_does_not_hold_other_writes() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let (provider, release) =
        Provider::with_users(&[("+5500000000000", true, PERSON)]).holding("/api/user/check");
    let mut calls = h.provider(provider).await;
    let fields = chat_route(&[("chat_typed", "+55 00 00000-0000")]);
    let other = route_of("all_groups", &[("kind", "message")]);

    let (waiting, ()) = tokio::join!(h.post(&session, CREATE, &fields), async {
        assert_eq!(calls.next().await.uri().path(), "/api/user/check");
        let written = h.post(&session, CREATE, &other).await;
        assert_eq!(written.status, StatusCode::OK, "{}", written.body);
        release.add_permits(1);
    });

    assert_eq!(waiting.status, StatusCode::OK, "{}", waiting.body);
    assert!(
        !waiting.body.contains("could not be checked"),
        "{}",
        waiting.body
    );
    assert_eq!(h.routes().await.len(), 2);
}

#[tokio::test]
async fn an_account_or_bot_deleted_while_the_provider_is_asked_is_refused() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let fields = chat_route(&[("chat_typed", "+55 00 00000-0000")]);

    for (delete, status) in [
        ("/bots/alpha/delete", StatusCode::UNPROCESSABLE_ENTITY),
        ("/accounts/main/delete", StatusCode::NOT_FOUND),
    ] {
        let (provider, release) =
            Provider::with_users(&[("+5500000000000", true, PERSON)]).holding("/api/user/check");
        let mut calls = h.provider(provider).await;

        let (answer, ()) = tokio::join!(h.post(&session, CREATE, &fields), async {
            calls.next().await;
            h.post(&session, delete, &[]).await;
            release.add_permits(1);
        });

        assert_eq!(answer.status, status, "{delete}: {}", answer.body);
        assert!(h.routes().await.is_empty());
        h.store.upsert_bot(&bot()).await.unwrap();
    }
}

#[tokio::test]
async fn person_is_shown_by_phone_number() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let pair = LidPhone::new(LID, PERSON).unwrap();
    h.store
        .save_lid_phone(&AccountId("main".to_owned()), &pair)
        .await
        .unwrap();
    h.reload().await;

    let path = h
        .create(
            &session,
            &chat_route(&[("chat_typed", LID), ("sender_allow", PERSON)]),
        )
        .await;
    let page = h.get(&session, &path).await;
    let list = h.get(&session, "/").await;

    for body in [&page.body, &list.body] {
        assert!(body.contains("+5500000000000"), "{body}");
        assert!(body.contains(LID), "{body}");
        assert!(!body.contains("does not know"), "{body}");
    }
    let named = format!("{LID} is +5500000000000");
    assert!(page.body.contains(&named), "{}", page.body);
    let fields = submitted(&page.body);
    assert_eq!(values(&fields, "chat_typed"), [LID]);
    assert_eq!(values(&fields, "sender_allow"), [PERSON]);
}

#[tokio::test]
async fn person_without_a_known_lid_shows_a_notice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let blocked = "5500000000001@s.whatsapp.net";

    let path = h
        .create(
            &session,
            &group_route(&[("sender_allow", PERSON), ("sender_block", blocked)]),
        )
        .await;
    let page = h.get(&session, &path).await;
    let list = h.get(&session, "/").await;

    for body in [&page.body, &list.body] {
        let body = unescaped(body);
        assert!(
            body.contains("The router does not know the LID of +5500000000000 yet, so messages that WhatsApp sends under it do not match."),
            "{body}"
        );
        assert!(
            body.contains("The router does not know the LID of +5500000000001 yet. Until it does, messages that WhatsApp sends under it still get through."),
            "{body}"
        );
    }
}

#[tokio::test]
async fn people_of_one_list_share_one_notice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let allowed = format!("{PERSON}\n5500000000001@s.whatsapp.net");

    let fields = group_route(&[("sender_allow", &allowed)]);
    let path = h.create(&session, &fields).await;
    let page = h.get(&session, &path).await;
    let list = h.get(&session, "/").await;

    let notice = "The router does not know the LIDs of +5500000000000, +5500000000001 yet, so messages that WhatsApp sends under them do not match.";
    for body in [&page.body, &list.body] {
        let body = unescaped(body);
        assert!(body.contains(notice), "{body}");
        assert_eq!(body.matches("does not know").count(), 1, "{body}");
    }
}

#[tokio::test]
async fn person_without_a_known_phone_number_shows_a_notice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let users = [("+5500000000001", true, LID)];
    let _calls = h.provider(Provider::with_users(&users)).await;

    let fields = group_route(&[("sender_block", "+55 00 00000-0001")]);
    let path = h.create(&session, &fields).await;
    let page = h.get(&session, &path).await;
    let list = h.get(&session, "/").await;

    let notice = format!(
        "The router does not know the phone number of {LID} yet. Until it does, messages that WhatsApp sends under the number still get through."
    );
    for body in [&page.body, &list.body] {
        assert!(unescaped(body).contains(&notice), "{body}");
    }
}

#[tokio::test]
async fn chat_picker_lists_group_names() {
    let now = Arc::new(Mutex::new(Timestamp::now()));
    let shared = now.clone();
    let clock: Clock = Arc::new(move || *shared.lock().unwrap());
    let Some(h) = Harness::with_clock(clock).await else {
        return;
    };
    let session = h.log_in().await;
    let groups = [(GROUP, "Family <b>&</b>"), (OTHER_GROUP, "Family <b>&</b>")];
    let (provider, release) = Provider::with_groups(&groups).holding("/api/group/list");
    let mut calls = h.provider(provider).await;
    let picker = "/accounts/main/chats";
    let empty = h.get(&session, NEW).await;
    assert!(empty.body.contains(&format!(r#"hx-get="{picker}""#)));
    assert!(empty.body.contains(r#"hx-swap="beforeend""#));
    assert!(calls.to("/api/group/list").is_empty());

    let (first, second, ()) =
        tokio::join!(h.get(&session, picker), h.get(&session, picker), async {
            calls.next().await;
            release.add_permits(2);
        });

    assert_eq!(first.body, second.body);
    for id in [GROUP, OTHER_GROUP] {
        let option = format!(r#"<option value="{id}">Family &#60;b&#62;&#38;&#60;/b&#62; ({id})"#);
        assert!(first.body.contains(&option), "{}", first.body);
    }
    assert!(calls.to("/api/group/list").is_empty());
    let chosen = h.get(&session, &format!("{picker}?chat={GROUP}")).await;
    let renamed = format!(
        r#"<option id="route-chat-current" value="{GROUP}" hx-swap-oob="innerHTML">Family"#
    );
    assert!(chosen.body.contains(&renamed), "{}", chosen.body);
    let added = format!(r#"<option value="{OTHER_GROUP}">"#);
    assert!(chosen.body.contains(&added), "{}", chosen.body);
    assert!(!chosen.body.contains("selected"), "{}", chosen.body);
    assert!(!chosen.body.contains("No group"), "{}", chosen.body);
    let cached = h.get(&session, NEW).await;
    assert!(cached.body.contains(GROUP), "{}", cached.body);
    assert!(!cached.body.contains(&format!(r#"hx-get="{picker}""#)));

    let advance = |seconds| {
        let mut now = now.lock().unwrap();
        *now = now.checked_add(SignedDuration::from_secs(seconds)).unwrap();
    };
    advance(299);
    h.get(&session, picker).await;
    assert!(calls.to("/api/group/list").is_empty());
    advance(1);
    release.add_permits(1);
    h.get(&session, picker).await;
    assert_eq!(calls.to("/api/group/list").len(), 1);

    release.add_permits(1);
    let base_url = h.store.accounts().await.unwrap()[0].base_url.to_string();
    let account = [("base_url", base_url.as_str()), ("enabled", "on")];
    h.post(&session, "/accounts/main", &account).await;
    h.get(&session, picker).await;
    assert_eq!(calls.to("/api/group/list").len(), 1);
}

#[tokio::test]
async fn chat_picker_survives_a_provider_failure() {
    let now = Arc::new(Mutex::new(Timestamp::now()));
    let shared = now.clone();
    let clock: Clock = Arc::new(move || *shared.lock().unwrap());
    let Some(h) = Harness::with_clock(clock).await else {
        return;
    };
    let session = h.log_in().await;
    let path = h.create(&session, &group_route(&[])).await;
    let mut calls = h.provider(Provider::down()).await;
    let selected = format!(r#"value="{GROUP}" selected>{GROUP}"#);

    let loading = h.get(&session, &path).await;
    let picker = h
        .get(&session, &format!("/accounts/main/chats?chat={GROUP}"))
        .await;

    assert!(loading.body.contains(&selected), "{}", loading.body);
    assert_eq!(picker.status, StatusCode::OK);
    assert!(!picker.body.contains("selected"), "{}", picker.body);
    assert!(picker.body.contains("could not be loaded"));
    assert!(!picker.body.contains("hx-get"), "{}", picker.body);
    let failed = h.get(&session, &path).await;
    assert!(failed.body.contains(&selected), "{}", failed.body);
    assert!(failed.body.contains("could not be loaded"));
    assert!(!failed.body.contains("/accounts/main/chats"));
    let answer = h
        .post(&session, &path, &borrowed(&submitted(&failed.body)))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(h.only_route().await.matcher, chat(GROUP));
    assert_eq!(calls.to("/api/group/list").len(), 1);

    let advance = |seconds| {
        let mut now = now.lock().unwrap();
        *now = now.checked_add(SignedDuration::from_secs(seconds)).unwrap();
    };
    advance(29);
    h.get(&session, "/accounts/main/chats").await;
    assert!(calls.to("/api/group/list").is_empty());
    advance(1);
    h.get(&session, "/accounts/main/chats").await;
    assert_eq!(calls.to("/api/group/list").len(), 1);
}

#[tokio::test]
async fn the_route_list_loads_chat_names_once() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.create(&session, &group_route(&[])).await;
    let mut calls = h
        .provider(Provider::with_groups(&[(GROUP, "Family")]))
        .await;
    let fragment = r#"hx-get="/accounts/main/routes""#;

    let page = h.get(&session, "/").await;

    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(fragment), "{}", page.body);
    for part in [
        r##"hx-select="#routes-main-list""##,
        r##"hx-target="#routes-main-list""##,
        r#"<div id="routes-main-list">"#,
        r#"hx-sync="closest section:abort""#,
        r#"hx-sync="closest section:replace""#,
    ] {
        assert!(page.body.contains(part), "{part}: {}", page.body);
    }
    assert!(page.body.contains(GROUP));
    assert!(!page.body.contains("Family"));
    assert!(calls.to("/api/group/list").is_empty());

    let loaded = h.get(&session, "/accounts/main/routes").await;
    let cached = h.get(&session, "/").await;

    for answer in [&loaded, &cached] {
        assert!(answer.body.contains("Family"), "{}", answer.body);
        assert!(answer.body.contains(GROUP));
        assert!(!answer.body.contains(fragment));
    }
    assert!(!loaded.body.contains("<!DOCTYPE html>"));
    assert_eq!(calls.to("/api/group/list").len(), 1);
    assert_writers_disable_themselves(&cached, "/");
}

#[tokio::test]
async fn the_route_list_keeps_the_ids_when_the_provider_fails() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.create(&session, &group_route(&[])).await;
    let _calls = h.provider(Provider::down()).await;

    let loaded = h.get(&session, "/accounts/main/routes").await;

    assert_eq!(loaded.status, StatusCode::OK);
    assert!(loaded.body.contains(GROUP));
    assert!(loaded.body.contains("could not be loaded"));
    assert!(!loaded.body.contains("hx-get"), "{}", loaded.body);
}

#[tokio::test]
async fn all_groups_matcher_shows_warning() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    for (matcher, warning) in [
        (
            "all_groups",
            "This route covers every group of this account, including groups it joins later.",
        ),
        (
            "all_direct",
            "This route covers every direct chat of this account, including chats that start later.",
        ),
    ] {
        let path = h
            .create(&session, &route_of(matcher, &[("kind", "message")]))
            .await;

        for page in [h.get(&session, &path).await, h.get(&session, "/").await] {
            assert!(page.body.contains(warning), "{matcher}: {}", page.body);
        }
    }
}

#[tokio::test]
async fn a_deleted_bot_leaves_its_route_without_bots() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let path = h.create(&session, &group_route(&[])).await;
    assert!(h.get(&session, "/").await.body.contains("Alpha bot"));

    h.post(&session, "/bots/alpha/delete", &[]).await;

    let list = h.get(&session, "/").await;
    assert!(list.body.contains("This route has no bot"), "{}", list.body);
    let page = h.get(&session, &path).await;
    assert!(page.body.contains("This route has no bot"), "{}", page.body);
    assert!(h.only_route().await.bots.is_empty());
}

#[tokio::test]
async fn an_unknown_account_or_route_is_404() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let fields = group_route(&[]);

    for answer in [
        h.get(&session, "/accounts/ghost/routes/new").await,
        h.get(&session, "/accounts/ghost/routes").await,
        h.get(&session, "/accounts/ghost/chats").await,
        h.get(&session, "/routes/7").await,
        h.get(&session, "/routes/seven").await,
        h.post(&session, "/accounts/ghost/routes", &fields).await,
        h.post(&session, "/routes/7", &fields).await,
        h.post(&session, "/routes/7/enabled", &[]).await,
        h.post(&session, "/routes/7/delete", &[]).await,
    ] {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }
    assert!(h.routes().await.is_empty());
}

#[tokio::test]
async fn a_route_write_answers_from_what_it_applied() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    let path = h.create(&session, &group_route(&[])).await;
    let toggle = format!("{path}/enabled");

    let answer =
        post_while_the_table_vanishes(&h, &database, &session, "routes", &toggle, &[]).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.body.contains(GROUP), "{}", answer.body);
    assert!(answer.body.contains("Alpha bot"), "{}", answer.body);
}

#[tokio::test]
async fn a_route_write_that_cannot_be_applied_says_it_was_saved() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    break_routing(&database).await;

    let answer = h.post(&session, CREATE, &group_route(&[])).await;

    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(answer.body.contains("saved, but it is not applied yet"));
}
