#[path = "support/admin_disabling.rs"]
mod admin_disabling;
#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/admin_seed.rs"]
mod admin_seed;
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
#[path = "support/form_reader.rs"]
mod form_reader;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/route_harness.rs"]
mod route_harness;
#[path = "support/route_submission.rs"]
mod route_submission;
#[path = "support/unescape.rs"]
mod unescape;

use axum::body::Body;
use axum::http::header::AUTHORIZATION;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::yield_now;
use tokio::time::timeout;
use zaporteiro::crypto::verify;
use zaporteiro::model::DeliveryTarget;
use zaporteiro::rules::{ChatMatcher, Conditions};
use zaporteiro::secret::Secret;

use admin_disabling::assert_writers_disable_themselves;
use admin_harness::{BOUND, Harness};
use admin_seed::bot;
use admin_writes::{
    assert_no_secret, assert_scrolls_errors_to_the_top, assert_scrolls_to_the_flash, break_routing,
    connect, lock_waited_for, post_while_the_table_vanishes, start_with_database,
};
use fake_bot::{FakeBot, ReceivedDelivery};
use fake_wuzapi::{fixture_body, signed_webhook};
use log_capture::logged;
use route_harness::{CREATE, GROUP, assert_error, chat, group_route, route_of};
use route_submission::{borrowed, submitted, values};

const PERSON: &str = "5500000000000@s.whatsapp.net";
const LID: &str = "100000000000000@lid";
const NEW: &str = "/accounts/main/routes/new";

impl Harness {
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
}

async fn delivered(deliveries: &mut UnboundedReceiver<ReceivedDelivery>) -> ReceivedDelivery {
    timeout(BOUND, deliveries.recv())
        .await
        .expect("timed out: the delivery")
        .unwrap()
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
    let every_account_kind = route_of(
        "account",
        &[
            ("account_kind", "connected"),
            ("account_kind", "disconnected"),
            ("account_kind", "logged_out"),
            ("account_kind", "pairing_required"),
            ("account_kind", "history_sync"),
        ],
    );
    let every = vec![
        ("matcher", "all_direct"),
        ("kind", "message"),
        ("bot", "alpha"),
    ];
    for fields in [&group, &account, &every_account_kind, &every] {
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
        ["connected", "disconnected", "logged_out"]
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
    let private = "In a raw format, Pairing required carries the QR code that links a device to the account, \
                   and History sync carries past messages from every chat.";
    assert!(page.body.contains(private), "{}", page.body);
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
        h.get(&session, "/accounts/ghost/chats?prefix=route").await,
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

#[tokio::test]
async fn a_save_still_runs_when_its_request_is_dropped_while_it_waits() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    let toggle = format!("{}/enabled", h.create(&session, &group_route(&[])).await);
    let holder = connect(&database).await;
    let watcher = connect(&database).await;
    holder
        .batch_execute("BEGIN; LOCK TABLE routes IN SHARE MODE")
        .await
        .unwrap();
    let contacts = || async {
        let request = Request::get("/v1/accounts/main/raw/user/contacts")
            .header(AUTHORIZATION, "Bearer alpha-token")
            .body(Body::empty())
            .unwrap();
        h.send(request).await.status
    };
    assert_eq!(contacts().await, StatusCode::FORBIDDEN);

    let (first, ()) = tokio::join!(h.post(&session, &toggle, &[]), async {
        lock_waited_for(&watcher, "routes").await;
        let fields = [("operation", "GET /user/contacts")];
        let mut waiting = Box::pin(h.post(&session, "/accounts/main/grants/alpha/raw", &fields));
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("the second save waits for the first one"),
            () = std::future::ready(()) => {}
        }
        drop(waiting);
        holder.batch_execute("COMMIT").await.unwrap();
    });

    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    timeout(BOUND, async {
        while contacts().await == StatusCode::FORBIDDEN {
            yield_now().await;
        }
    })
    .await
    .expect("timed out: the dropped save is written and applied");
}
