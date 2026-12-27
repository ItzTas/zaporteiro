#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/admin_seed.rs"]
mod admin_seed;
#[path = "support/db.rs"]
mod db;
#[path = "support/fake_bot.rs"]
mod fake_bot;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/held_bot.rs"]
mod held_bot;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/relay.rs"]
mod relay;
#[path = "support/unescape.rs"]
mod unescape;

use std::sync::Arc;
use std::time::Duration;

use axum::http::header::COOKIE;
use axum::http::{Method, Request, StatusCode};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use zaporteiro::crypto::hash_token;
use zaporteiro::delivery::queue::QueueSettings;
use zaporteiro::envelope::EventKind;
use zaporteiro::model::{AccountId, Bot, BotId, ChatId, DeliveryTarget};
use zaporteiro::rules::{ChatMatcher, Conditions};
use zaporteiro::secret::Secret;
use zaporteiro::store::{DeliveryLogRow, DeliveryStatus, NewRoute, Store, StoreLimits};

use admin_harness::{Answer, BOUND, Harness, Session, request};
use admin_seed::{account, bot};
use db::{TestDb, secret_box};
use fake_bot::FakeBot;
use fake_wuzapi::{fixture_body, signed_webhook};
use fake_wuzapi_server::FakeWuzApiServer;
use held_bot::HeldBot;
use log_capture::logged;
use relay::Relay;
use unescape::unescaped;

const GROUP: &str = "120363000000000006@g.us";
const OTHER_GROUP: &str = "120363000000000001@g.us";
const HOSTILE: &str = "Family <b>&</b>";
const LOGGED_AT: &str = "2026-03-04T05:06:07.891Z";
const DROPPED: &str = "Events were dropped: the bot was too slow and its queue was full, so the \
                       oldest ones went.";

type Calls = UnboundedReceiver<Request<String>>;

impl Harness {
    async fn account_with_groups(&self, id: &str, groups: Option<&[(&str, &str)]>) -> Calls {
        let groups = groups.map(|groups| {
            let groups: Vec<_> = groups
                .iter()
                .map(|(id, name)| json!({"JID": id, "Name": name}))
                .collect();
            json!({"code": 200, "success": true, "data": {"Groups": groups}}).to_string()
        });
        let (base_url, calls) = FakeWuzApiServer::start(move |_, _| {
            std::future::ready(match &groups {
                Some(body) => (StatusCode::OK, body.clone()),
                None => (StatusCode::INTERNAL_SERVER_ERROR, String::new()),
            })
        })
        .await;
        let mut listed = account(base_url);
        listed.id = AccountId(id.to_owned());
        self.store.upsert_account(&listed).await.unwrap();
        self.reload().await;
        calls
    }

    async fn add_bot(&self, id: &str, delivery: Option<&str>, enabled: bool) {
        let added = Bot {
            id: BotId(id.to_owned()),
            name: format!("{id} bot"),
            delivery: delivery.map(|url| DeliveryTarget::Http {
                url: url.parse().unwrap(),
            }),
            token_hash: hash_token(&format!("{id}-token")),
            enabled,
            ..bot()
        };
        self.store.upsert_bot(&added).await.unwrap();
    }

    async fn add_route(&self, matcher: ChatMatcher, kinds: &[EventKind]) {
        let conditions = Conditions {
            kinds: Some(kinds.iter().copied().collect()),
            ..Conditions::default()
        };
        let route = NewRoute {
            account: AccountId("main".to_owned()),
            matcher,
            conditions: conditions.validate().unwrap(),
            bots: [BotId("alpha".to_owned())].into(),
            enabled: true,
        };
        self.store.insert_route(route).await.unwrap();
        self.reload().await;
    }

    async fn log(&self, row: DeliveryLogRow) {
        self.store.log_delivery(&row).await.unwrap();
    }

    async fn unmatched(&self, account: &str, chat: &str, at: Timestamp) {
        let account = AccountId(account.to_owned());
        let chat = ChatId(chat.to_owned());
        self.store
            .record_unmatched(&account, &chat, at)
            .await
            .unwrap();
    }

    async fn receive(&self, fixture: &str) {
        let secret = Secret::new("fixture-secret".to_owned());
        let webhook = signed_webhook("main", &secret, &fixture_body(fixture));
        assert_eq!(self.send(webhook).await.status, StatusCode::OK);
    }

    async fn shown(&self, session: &Session, path: &str) -> Answer {
        let answer = self.get(session, path).await;
        assert_eq!(answer.status, StatusCode::OK, "{path}: {}", answer.body);
        answer
    }
}

fn delivered(account: &str, chat: &str) -> DeliveryLogRow {
    DeliveryLogRow {
        bot: BotId("alpha".to_owned()),
        delivery_id: "0".repeat(32),
        account: AccountId(account.to_owned()),
        chat: Some(ChatId(chat.to_owned())),
        kind: EventKind::Message,
        status: DeliveryStatus::Delivered,
        attempts: 1,
        latency: Duration::from_millis(35),
        error_class: None,
        at: LOGGED_AT.parse().unwrap(),
    }
}

fn words(html: &str) -> String {
    let text: Vec<&str> = html
        .split('<')
        .map(|part| part.split_once('>').map_or(part, |(_, text)| text))
        .flat_map(str::split_whitespace)
        .collect();
    unescaped(&text.join(" "))
}

fn assert_says(html: &str, text: &str) {
    assert!(words(html).contains(text), "{text}: {html}");
}

fn part<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
    let (_, rest) = html
        .split_once(start)
        .unwrap_or_else(|| panic!("there is {start}: {html}"));
    rest.split(end).next().unwrap()
}

fn queue_of<'a>(page: &'a Answer, bot: &str) -> &'a str {
    let heading = format!(r#"aria-labelledby="queue-{bot}""#);
    part(&page.body, &heading, "</section>")
}

fn rows(list: &Answer) -> Vec<&str> {
    list.body
        .split(r#"<li class="delivery"#)
        .skip(1)
        .map(|row| row.split("</li>").next().unwrap())
        .collect()
}

#[tokio::test]
async fn activity_lists_the_last_deliveries_of_a_bot() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.add_bot("beta", None, true).await;
    let start: Timestamp = LOGGED_AT.parse().unwrap();
    let after = |seconds| start + SignedDuration::from_secs(seconds);
    h.log(delivered("main", OTHER_GROUP)).await;
    for second in 1..=97 {
        let mut row = delivered("main", GROUP);
        row.at = after(second);
        h.log(row).await;
    }
    let mut account_event = delivered("main", GROUP);
    account_event.chat = None;
    account_event.kind = EventKind::Account;
    account_event.latency = Duration::from_millis(2400);
    account_event.at = after(98);
    h.log(account_event).await;
    let mut orphan = delivered("gone", GROUP);
    orphan.kind = EventKind::Reaction;
    orphan.at = after(99);
    h.log(orphan).await;
    let mut failed = delivered("main", GROUP);
    failed.status = DeliveryStatus::Failed;
    failed.attempts = 4;
    failed.error_class = Some("status 503".to_owned());
    failed.at = after(100);
    h.log(failed).await;
    let mut other = delivered("main", GROUP);
    other.bot = BotId("beta".to_owned());
    other.error_class = Some("of-beta".to_owned());
    other.at = after(101);
    h.log(other).await;

    let page = h.shown(&session, "/activity/alpha").await;
    let list = h.shown(&session, "/activity/alpha/list").await;

    for answer in [&page, &list] {
        let rows = rows(answer);
        assert_eq!(rows.len(), 100);
        assert!(!answer.body.contains("of-beta"), "{}", answer.body);
        assert!(!answer.body.contains(OTHER_GROUP), "{}", answer.body);
        assert!(rows[0].starts_with(r#" failed""#), "{}", rows[0]);
        assert_says(rows[0], "Failed");
        assert_says(rows[0], "4 attempts");
        assert_says(rows[0], "took 35 ms");
        assert_says(rows[0], "The router gave up: status 503");
        assert!(rows[0].contains("<code>status 503</code>"), "{}", rows[0]);
        assert_says(rows[1], "Delivered");
        assert_says(rows[1], "Account gone");
        assert_says(rows[1], "Reactions");
        assert_says(rows[1], GROUP);
        assert_says(rows[2], "No chat");
        assert_says(rows[2], "Account events");
        assert_says(rows[2], "took 2.4 s");
        assert_says(rows[3], "Group 120363000000000006@g.us");
        assert_says(rows[3], "Account main · Messages · 1 attempt · took 35 ms");
    }
    let cached = h.shown(&session, "/activity/alpha").await;
    assert!(!cached.body.contains("hx-get"), "{}", cached.body);
    assert!(page.body.contains("<!DOCTYPE html>"));
    assert!(!list.body.contains("<!DOCTYPE html>"));
    assert_says(
        &page.body,
        "Not listed: events still waiting, being sent or retried now, or dropped, events removed \
         from the queue before their first attempt, and events lost when the router stopped or \
         when the bot was disabled, deleted or lost its delivery URL.",
    );
    assert!(!list.body.contains("hx-get"), "{}", list.body);
}

#[tokio::test]
async fn activity_shows_dropped_events() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let now = Timestamp::now();
    let queue = QueueSettings {
        capacity: 1,
        ..QueueSettings::default()
    };
    let h = Harness::seeded(db, Arc::new(move || now), queue).await;
    let session = h.log_in().await;
    let (url, mut received) = FakeBot::start(|_| None).await;
    h.add_bot("alpha", Some(url.as_str()), true).await;
    h.add_route(ChatMatcher::AllGroups, &[EventKind::Message])
        .await;

    h.receive("message-conversation-group-from-other").await;
    let first = timeout(BOUND, received.recv())
        .await
        .expect("timed out: the first delivery")
        .unwrap();
    assert!(!first.delivery_id.is_empty());
    assert!(!first.signature.is_empty());
    assert_eq!(first.content_type, "application/json");
    assert!(first.body.contains(GROUP));
    h.receive("message-conversation-group-from-other").await;
    let full = h.shown(&session, "/activity").await;
    h.receive("message-conversation-group-from-other").await;
    let dropped = h.shown(&session, "/activity").await;

    assert_says(queue_of(&full, "alpha"), "Waiting 1");
    assert_says(queue_of(&full, "alpha"), "Dropped 0");
    assert!(!words(&full.body).contains(DROPPED), "{}", full.body);
    assert_says(queue_of(&dropped, "alpha"), "Waiting 1");
    assert_says(
        queue_of(&dropped, "alpha"),
        "Delivered 0 Failed 0 Dropped 1",
    );
    assert_says(queue_of(&dropped, "alpha"), DROPPED);
    assert_says(
        &dropped.body,
        "Counted since the router started, or since the bot was last enabled or given a \
         delivery URL. Changing the URL does not reset the counts.",
    );
}

#[tokio::test]
async fn activity_says_which_bots_receive_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = "http://bot.example.invalid/events";
    h.add_bot("beta", Some(url), false).await;
    h.add_bot("gamma", Some(url), true).await;
    h.reload().await;
    h.add_bot("delta", Some(url), true).await;

    let page = h.shown(&session, "/activity").await;

    for (bot, reason) in [
        ("alpha", "This bot has no delivery URL"),
        ("beta", "This bot is disabled"),
        ("delta", "Its last change may not be applied"),
    ] {
        let card = queue_of(&page, bot);
        assert_says(card, reason);
        assert_says(card, "receives nothing");
        assert!(!words(card).contains("Waiting"), "{card}");
        assert!(
            card.contains(&format!(r#"href="/activity/{bot}""#)),
            "{card}"
        );
    }
    assert_says(queue_of(&page, "beta"), "beta bot (disabled)");
    let working = queue_of(&page, "gamma");
    assert_says(working, "Waiting 0 Delivered 0 Failed 0 Dropped 0");
    assert!(!words(working).contains("receives nothing"), "{working}");
    assert!(
        page.body.contains(
            r#"<a href="/accounts">Accounts</a>
      <a href="/activity">Activity</a>"#
        ),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn a_bot_that_still_receives_after_a_change_says_so() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = "http://bot.example.invalid/events";
    let warning = "This bot still receives events, because its last change is not applied yet.";
    h.add_bot("alpha", Some(url), true).await;
    h.reload().await;
    let applied = h.shown(&session, "/activity").await;
    assert!(!words(&applied.body).contains(warning), "{}", applied.body);

    for (delivery, enabled) in [(Some(url), false), (None, true)] {
        h.add_bot("alpha", delivery, enabled).await;

        let page = h.shown(&session, "/activity").await;

        let card = queue_of(&page, "alpha");
        assert_says(card, warning);
        assert_says(card, "Waiting 0 Delivered 0 Failed 0 Dropped 0");
        assert!(!words(card).contains("receives nothing"), "{card}");
    }
}

#[tokio::test]
async fn activity_counts_removed_events_apart() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let now = Timestamp::now();
    let queue = QueueSettings {
        backoff: vec![Duration::ZERO],
        ..QueueSettings::default()
    };
    let h = Harness::seeded(db, Arc::new(move || now), queue).await;
    let session = h.log_in().await;
    let mut held = HeldBot::start(|_| StatusCode::SERVICE_UNAVAILABLE).await;
    h.add_bot("alpha", Some(held.url.as_str()), true).await;
    h.add_route(ChatMatcher::AllGroups, &[EventKind::Message])
        .await;
    h.receive("message-conversation-group-from-other").await;
    timeout(BOUND, held.received.recv())
        .await
        .expect("timed out: the first attempt");
    h.receive("message-conversation-group-from-other").await;

    let route = h.store.routes().await.unwrap().remove(0);
    h.store.delete_route(route.id).await.unwrap();
    h.reload().await;
    held.release();

    let page = timeout(BOUND, async {
        loop {
            let page = h.shown(&session, "/activity").await;
            if words(queue_of(&page, "alpha")).contains("Removed 2") {
                return page;
            }
        }
    })
    .await
    .expect("timed out: two removed events");
    let card = queue_of(&page, "alpha");
    assert_says(card, "Waiting 0 Delivered 0 Failed 0 Dropped 0 Removed 2");
    assert_says(
        card,
        "Removed events were waiting when a change to a route, an account or this bot stopped \
         them from going to it. The router also removes a waiting event when it learns that a \
         number has another LID, or that the event's sender is blocked.",
    );
}

#[tokio::test]
async fn activity_shows_unmatched_chats_by_name() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut main = h
        .account_with_groups("main", Some(&[(GROUP, HOSTILE)]))
        .await;
    let mut other = h
        .account_with_groups("other", Some(&[(OTHER_GROUP, "Work")]))
        .await;
    let now = Timestamp::now();
    h.unmatched("main", GROUP, now).await;
    h.unmatched("main", GROUP, now).await;
    h.unmatched("other", OTHER_GROUP, now).await;

    let page = h.shown(&session, "/activity").await;

    for (account, chat) in [("main", GROUP), ("other", OTHER_GROUP)] {
        let loading = format!(r#"hx-get="/accounts/{account}/unmatched""#);
        assert!(page.body.contains(&loading), "{}", page.body);
        assert!(page.body.contains(chat), "{}", page.body);
    }
    assert!(!page.body.contains("Family"), "{}", page.body);
    assert!(main.try_recv().is_err());
    assert!(other.try_recv().is_err());

    let loaded = h.shown(&session, "/accounts/main/unmatched").await;

    assert!(
        loaded.body.contains("Family &#60;b&#62;&#38;&#60;/b&#62;"),
        "{}",
        loaded.body
    );
    assert!(!loaded.body.contains("<b>"), "{}", loaded.body);
    assert_says(&loaded.body, &format!("{HOSTILE} {GROUP} 2 events, last"));
    assert!(!loaded.body.contains(OTHER_GROUP), "{}", loaded.body);
    assert!(!loaded.body.contains("hx-get"), "{}", loaded.body);
    assert!(!loaded.body.contains("<!DOCTYPE html>"));
    let loaded = h.shown(&session, "/accounts/other/unmatched").await;
    assert_says(&loaded.body, &format!("Work {OTHER_GROUP} 1 event, last"));
    assert!(!loaded.body.contains(GROUP), "{}", loaded.body);
    let logs = logged();
    assert!(!logs.contains("120363"), "{logs}");
    assert!(!logs.contains("Family"), "{logs}");
}

#[tokio::test]
async fn an_unmatched_chat_may_have_a_route() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.add_route(
        ChatMatcher::Chat(ChatId(GROUP.to_owned())),
        &[EventKind::Reaction],
    )
    .await;
    h.add_route(ChatMatcher::AllDirect, &[EventKind::Message])
        .await;

    h.receive("message-extended-text-direct-from-other").await;
    h.receive("message-conversation-group-from-other").await;
    let page = timeout(BOUND, async {
        loop {
            let page = h.shown(&session, "/activity").await;
            if page.body.contains(GROUP) {
                return page;
            }
        }
    })
    .await
    .expect("timed out: the unmatched chat");

    assert!(!page.body.contains("@s.whatsapp.net"), "{}", page.body);
    assert!(!page.body.contains("@lid"), "{}", page.body);
    for sentence in [
        "An event is counted here when no enabled route covers its chat, when route conditions \
         leave it out (for example the account's own messages, reactions or read receipts, on a \
         route that takes only other people's messages), or when the routes that match it have no enabled bot that accepts this \
         account's provider. So a chat listed here may have a route. It stays on the list after \
         you add one.",
        "A chat leaves the list once no event of it has been counted for as many days as the \
         delivery log is kept.",
        "Not counted: events without a chat, events of a disabled account, and events that a \
         route sends to an enabled bot without a delivery URL.",
    ] {
        assert_says(&page.body, sentence);
    }
}

#[tokio::test]
async fn times_are_shown_as_ages_and_in_utc() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let at: Timestamp = LOGGED_AT.parse().unwrap();
    let now = at + SignedDuration::from_secs(3 * 60 + 59);
    let h = Harness::on(db, Arc::new(move || now)).await;
    let session = h.log_in().await;
    h.log(delivered("main", GROUP)).await;
    h.unmatched("main", GROUP, at).await;
    let shown =
        r#"<time datetime="2026-03-04T05:06:07Z">3 min ago, 2026-03-04 05:06:07 UTC</time>"#;

    for path in ["/activity", "/activity/alpha"] {
        let page = h.shown(&session, path).await;

        assert!(page.body.contains(shown), "{path}: {}", page.body);
    }
}

#[tokio::test]
async fn activity_of_a_missing_bot_or_account_is_404() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.log(delivered("gone", GROUP)).await;
    let headers = [(COOKIE.as_str(), &*session.cookie), ("hx-request", "true")];

    for path in [
        "/activity/ghost",
        "/activity/ghost/list",
        "/accounts/gone/unmatched",
    ] {
        let visited = h.get(&session, path).await;
        let loaded = h.send(request(Method::GET, path, &headers)).await;

        assert_eq!(visited.status, StatusCode::NOT_FOUND, "{path}");
        assert!(visited.body.contains("<!DOCTYPE html>"), "{path}");
        assert_eq!(loaded.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(loaded.header("hx-retarget"), "this", "{path}");
    }
}

#[tokio::test]
async fn both_activity_pages_say_what_delivered_and_failed_mean() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    for path in ["/activity", "/activity/alpha"] {
        let page = h.shown(&session, path).await;

        assert_says(
            &page.body,
            "Delivered means the bot answered with success. Failed means the router gave up \
             without getting that answer. The bot may still have received the event, even more \
             than once, if an attempt timed out, lost the connection or got an error back.",
        );
    }
}

#[tokio::test]
async fn activity_is_read_only() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.log(delivered("main", GROUP)).await;
    h.unmatched("main", GROUP, Timestamp::now()).await;
    let before = h.stored().await;

    for path in [
        "/activity",
        "/activity/alpha",
        "/activity/alpha/list",
        "/accounts/main/unmatched",
    ] {
        let page = h.shown(&session, path).await;
        let written = h.post(&session, path, &[]).await;

        assert!(!page.body.contains("<form"), "{path}: {}", page.body);
        assert_eq!(written.status, StatusCode::METHOD_NOT_ALLOWED, "{path}");
    }
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn activity_survives_a_provider_failure() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut main = h
        .account_with_groups("main", Some(&[(GROUP, "Family")]))
        .await;
    let mut down = h.account_with_groups("down", None).await;
    h.log(delivered("main", GROUP)).await;
    h.log(delivered("down", OTHER_GROUP)).await;
    h.unmatched("down", OTHER_GROUP, Timestamp::now()).await;
    let fragment = r#"hx-get="/activity/alpha/list""#;

    let page = h.shown(&session, "/activity/alpha").await;

    assert!(page.body.contains(fragment), "{}", page.body);
    assert!(page.body.contains(OTHER_GROUP));
    assert!(main.try_recv().is_err());

    let list = h.shown(&session, "/activity/alpha/list").await;
    let cached = h.shown(&session, "/activity/alpha").await;

    for answer in [&list, &cached] {
        assert_says(&answer.body, &format!("Family {GROUP}"));
        assert_says(&answer.body, &format!("Group {OTHER_GROUP}"));
        assert_says(
            &answer.body,
            "The group names of down could not be loaded, so its rows show no group names.",
        );
        assert!(
            !words(&answer.body).contains("names of main"),
            "{}",
            answer.body
        );
        assert!(!answer.body.contains(fragment), "{}", answer.body);
    }
    let unmatched = h.shown(&session, "/accounts/down/unmatched").await;
    assert!(unmatched.body.contains(OTHER_GROUP));
    assert_says(&unmatched.body, "The group names could not be loaded");
    assert!(!unmatched.body.contains("hx-get"), "{}", unmatched.body);
    for calls in [&mut main, &mut down] {
        assert!(calls.try_recv().is_ok());
        assert!(calls.try_recv().is_err());
    }
}

#[tokio::test]
async fn activity_answers_with_an_error_while_the_database_does_not() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let relay = Relay::start(&db.url()).await;
    let limits = StoreLimits {
        answer: Duration::from_secs(2),
        ..StoreLimits::default()
    };
    let store = Store::connect(&Secret::new(relay.url.clone()), secret_box(), limits)
        .await
        .unwrap();
    let h = Harness::with_store(
        db,
        store,
        Arc::new(Timestamp::now),
        QueueSettings::default(),
    )
    .await;
    let session = h.log_in().await;
    h.add_bot("alpha", None, true).await;
    relay.change(|flow| flow.stalled = true);

    for path in [
        "/activity",
        "/activity/alpha",
        "/activity/alpha/list",
        "/accounts/main/unmatched",
    ] {
        let page = h.get(&session, path).await;

        assert_eq!(page.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert_says(&page.body, "Something went wrong. Check the server log.");
    }
    relay.change(|flow| flow.stalled = false);
    h.shown(&session, "/activity").await;
}
