#[path = "support/fake_bot.rs"]
mod fake_bot;

use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use axum::http::StatusCode;
use jiff::Timestamp;
use reqwest::Url;
use serde_json::Value;
use serde_json::value::RawValue;
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Audience, Dispatcher, QueueSettings};
use zaporteiro::envelope::{Envelope, EventKind};
use zaporteiro::journal::{Journal, Record};
use zaporteiro::model::{AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind};
use zaporteiro::secret::Secret;
use zaporteiro::store::{DeliveryLogRow, DeliveryStatus};

use fake_bot::{FakeBot, ReceivedDelivery};

const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const GROUP: &str = "120363000000000000@g.us";

fn ok(_request: usize) -> Option<StatusCode> {
    Some(StatusCode::OK)
}

fn hang(_request: usize) -> Option<StatusCode> {
    None
}

async fn refused_url() -> Url {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("reserve a port");
    format!("http://{}/events", listener.local_addr().unwrap())
        .parse()
        .unwrap()
}

fn bot_id(id: &str) -> BotId {
    BotId(id.to_owned())
}

fn everyone() -> Audience {
    Arc::new(|_, _| true)
}

fn now() -> Timestamp {
    Timestamp::from_second(1_700_000_000).unwrap()
}

fn bot(id: &str, url: Option<Url>, format: Format) -> Bot {
    Bot {
        id: bot_id(id),
        name: format!("{id} bot"),
        delivery: url.map(|url| DeliveryTarget::Http { url }),
        format,
        token_hash: hash_token(&format!("{id}-token")),
        signing_secret: Secret::new(format!("{id}-signing-plain")),
        enabled: true,
    }
}

fn envelope(text: &str) -> Arc<Envelope> {
    Arc::new(Envelope {
        account: AccountId("main".to_owned()),
        provider: ProviderKind::WuzApi,
        received_at: now(),
        event: Default::default(),
        kind: EventKind::Message,
        account_kind: None,
        chat: Some(ChatId(GROUP.to_owned())),
        sender: None,
        pairs: Vec::new(),
        text: Some(text.to_owned()),
        from_me: false,
        raw: RawValue::from_string(format!(r#"{{"text":"{text}"}}"#)).unwrap(),
    })
}

const WALL_CLOCK_LIMIT: Duration = Duration::from_secs(30);

trait Receive<T> {
    async fn next(&mut self) -> Option<T>;
}

impl<T> Receive<T> for mpsc::Receiver<T> {
    async fn next(&mut self) -> Option<T> {
        self.recv().await
    }
}

impl<T> Receive<T> for UnboundedReceiver<T> {
    async fn next(&mut self) -> Option<T> {
        self.recv().await
    }
}

struct Harness {
    dispatcher: Dispatcher,
    records: mpsc::Receiver<Record>,
    rows: Vec<DeliveryLogRow>,
}

fn harness(capacity: usize) -> Harness {
    harness_with(QueueSettings {
        capacity,
        ..QueueSettings::default()
    })
}

fn byte_limited(max_bytes: usize) -> Harness {
    harness_with(QueueSettings {
        max_bytes,
        ..QueueSettings::default()
    })
}

fn harness_with(settings: QueueSettings) -> Harness {
    let http = HttpDelivery::new(reqwest::Client::new(), ATTEMPT_TIMEOUT);
    let (journal, records) = Journal::channel(16);
    let dispatcher = Dispatcher::new(journal, Deliveries::new(http), Arc::new(now), settings);
    Harness {
        dispatcher,
        records,
        rows: Vec::new(),
    }
}

impl Harness {
    async fn rows_for(&mut self, bot: &str, count: usize) -> Vec<DeliveryLogRow> {
        let id = bot_id(bot);
        loop {
            let rows: Vec<_> = self
                .rows
                .iter()
                .rev()
                .filter(|row| row.bot == id)
                .cloned()
                .collect();
            if rows.len() >= count {
                return rows;
            }
            let what = format!("{count} delivery log row(s) for {bot}");
            let Record::Delivery(row) = in_time(&mut self.records, &what).await else {
                panic!("the dispatcher journals only deliveries");
            };
            self.rows.push(row);
        }
    }

    async fn row_for(&mut self, bot: &str) -> DeliveryLogRow {
        self.rows_for(bot, 1).await.remove(0)
    }
}

fn taken(receiver: &mut UnboundedReceiver<ReceivedDelivery>, what: &str) -> ReceivedDelivery {
    receiver
        .try_recv()
        .unwrap_or_else(|_| panic!("no request had reached the fake bot: {what}"))
}

async fn in_time<T>(receiver: &mut impl Receive<T>, what: &str) -> T {
    let (expired, deadline) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        std::thread::sleep(WALL_CLOCK_LIMIT);
        let _ = expired.send(());
    });
    tokio::select! {
        received = receiver.next() => received.unwrap_or_else(|| panic!("nothing sends: {what}")),
        _ = deadline => panic!("timed out: {what}"),
    }
}

async fn arrived(
    receiver: &mut UnboundedReceiver<ReceivedDelivery>,
    what: &str,
) -> ReceivedDelivery {
    in_time(receiver, what).await
}

fn json(body: &str) -> Value {
    serde_json::from_str(body).unwrap()
}

#[tokio::test(start_paused = true)]
async fn delivers_signed_body_in_bot_format() {
    let mut h = harness(256);
    let (url, mut received) = FakeBot::start(ok).await;
    let bot = bot("alpha", Some(url), Format::Raw(ProviderKind::WuzApi));
    h.dispatcher
        .sync_bots(std::slice::from_ref(&bot), everyone());

    h.dispatcher.enqueue(&bot, envelope("hello"));

    let row = h.row_for("alpha").await;
    let request = taken(&mut received, "the signed delivery");
    assert_eq!(request.content_type, "application/json");
    assert!(verify(
        &bot.signing_secret,
        request.body.as_bytes(),
        &request.signature
    ));
    let body = json(&request.body);
    assert_eq!(body["raw"]["text"], "hello");
    assert!(body.get("event").is_none());
    assert_eq!(body["deliveryId"], request.delivery_id);
    assert_eq!(body["schemaVersion"], 1);
    assert_eq!(body["accountId"], "main");
    assert_eq!(body["provider"], "wuzapi");
    assert_eq!(
        body["receivedAt"]
            .as_str()
            .unwrap()
            .parse::<Timestamp>()
            .unwrap(),
        now()
    );
    assert_eq!(request.delivery_id.len(), 32);
    assert_eq!(row.status, DeliveryStatus::Delivered);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.error_class, None);
    assert_eq!(row.delivery_id, request.delivery_id);
    assert_eq!(row.at, now());
}

#[tokio::test(start_paused = true)]
async fn canonical_and_both_formats_carry_the_event() {
    let mut h = harness(256);
    let (url_a, mut received_a) = FakeBot::start(ok).await;
    let (url_b, mut received_b) = FakeBot::start(ok).await;
    let canonical = bot("canonical", Some(url_a), Format::Canonical);
    let both = bot("both", Some(url_b), Format::Both(ProviderKind::WuzApi));
    h.dispatcher
        .sync_bots(&[canonical.clone(), both.clone()], everyone());

    h.dispatcher.enqueue(&canonical, envelope("hi"));
    h.dispatcher.enqueue(&both, envelope("hi"));

    h.row_for("canonical").await;
    h.row_for("both").await;
    let canonical_body = json(&taken(&mut received_a, "canonical bot").body);
    assert!(canonical_body.get("event").is_some());
    assert!(canonical_body.get("raw").is_none());
    let both_body = json(&taken(&mut received_b, "both bot").body);
    assert!(both_body.get("event").is_some());
    assert_eq!(both_body["raw"]["text"], "hi");
}

#[tokio::test(start_paused = true)]
async fn retries_5xx_then_succeeds() {
    let mut h = harness(256);
    let (url, mut received) = FakeBot::start(|request| match request {
        0 | 1 => Some(StatusCode::SERVICE_UNAVAILABLE),
        _ => Some(StatusCode::OK),
    })
    .await;
    let bot = bot("alpha", Some(url), Format::Canonical);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&bot), everyone());

    h.dispatcher.enqueue(&bot, envelope("hi"));

    let row = h.row_for("alpha").await;
    let first = taken(&mut received, "first attempt");
    let second = taken(&mut received, "second attempt");
    let third = taken(&mut received, "third attempt");
    assert_eq!(first.delivery_id, second.delivery_id);
    assert_eq!(first.delivery_id, third.delivery_id);
    assert_eq!(row.status, DeliveryStatus::Delivered);
    assert_eq!(row.attempts, 3);
    assert_eq!(row.latency, Duration::from_secs(6));
    assert_eq!(h.dispatcher.stats()[&bot_id("alpha")].delivered, 1);
}

#[tokio::test(start_paused = true)]
async fn does_not_retry_4xx() {
    let mut h = harness(256);
    let (url, mut received) = FakeBot::start(|_| Some(StatusCode::NOT_FOUND)).await;
    let bot = bot("alpha", Some(url), Format::Canonical);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&bot), everyone());

    h.dispatcher.enqueue(&bot, envelope("hi"));

    let row = h.row_for("alpha").await;
    assert_eq!(row.status, DeliveryStatus::Failed);
    assert_eq!(row.attempts, 1);
    assert_eq!(row.error_class.as_deref(), Some("status 404"));
    taken(&mut received, "the only attempt");
    assert!(received.try_recv().is_err());
    assert_eq!(h.dispatcher.stats()[&bot_id("alpha")].failed, 1);
}

#[tokio::test(start_paused = true)]
async fn gives_up_after_max_attempts_and_logs_failure() {
    let mut h = harness(256);
    let (url, mut received) = FakeBot::start(|_| Some(StatusCode::SERVICE_UNAVAILABLE)).await;
    let bot = bot("alpha", Some(url), Format::Canonical);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&bot), everyone());

    h.dispatcher.enqueue(&bot, envelope("secret text"));

    let row = h.row_for("alpha").await;
    assert_eq!(row.status, DeliveryStatus::Failed);
    assert_eq!(row.attempts, 4);
    assert_eq!(row.error_class.as_deref(), Some("status 503"));
    assert_eq!(row.latency, Duration::from_secs(26));
    for attempt in 1..=4 {
        taken(&mut received, &format!("attempt {attempt}"));
    }
    assert!(received.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn unreachable_bot_fails_with_a_connect_class() {
    let mut h = harness(256);
    let bot = bot("alpha", Some(refused_url().await), Format::Canonical);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&bot), everyone());

    h.dispatcher.enqueue(&bot, envelope("hi"));

    let row = h.row_for("alpha").await;
    assert_eq!(row.status, DeliveryStatus::Failed);
    assert_eq!(row.attempts, 4);
    assert_eq!(row.error_class.as_deref(), Some("connect"));
}

#[tokio::test(start_paused = true)]
async fn dead_bot_does_not_delay_healthy_bot() {
    let h = harness(256);
    let (url_a, mut received_a) = FakeBot::start(hang).await;
    let (url_b, mut received_b) = FakeBot::start(ok).await;
    let dead = bot("dead", Some(url_a), Format::Canonical);
    let healthy = bot("healthy", Some(url_b), Format::Canonical);
    h.dispatcher
        .sync_bots(&[dead.clone(), healthy.clone()], everyone());

    h.dispatcher.enqueue(&dead, envelope("one"));
    h.dispatcher.enqueue(&healthy, envelope("two"));

    let delivered = tokio::time::timeout(
        ATTEMPT_TIMEOUT,
        arrived(&mut received_b, "the healthy bot's delivery"),
    )
    .await;
    assert!(delivered.is_ok(), "the healthy bot waited on the dead bot");
    arrived(&mut received_a, "the dead bot's first attempt").await;
}

#[tokio::test(start_paused = true)]
async fn full_queue_drops_oldest_for_that_bot_only() {
    let h = harness(2);
    let (url_a, mut received_a) = FakeBot::start(hang).await;
    let (url_b, mut received_b) = FakeBot::start(ok).await;
    let slow = bot("slow", Some(url_a), Format::Raw(ProviderKind::WuzApi));
    let fine = bot("fine", Some(url_b), Format::Canonical);
    h.dispatcher
        .sync_bots(&[slow.clone(), fine.clone()], everyone());

    h.dispatcher.enqueue(&slow, envelope("one"));
    h.dispatcher.enqueue(&slow, envelope("two"));
    h.dispatcher.enqueue(&slow, envelope("three"));
    h.dispatcher.enqueue(&fine, envelope("one"));
    h.dispatcher.enqueue(&fine, envelope("two"));

    let stats = h.dispatcher.stats();
    assert_eq!(stats[&bot_id("slow")].dropped, 1);
    assert_eq!(stats[&bot_id("slow")].queued, 2);
    assert_eq!(stats[&bot_id("fine")].dropped, 0);
    arrived(&mut received_b, "the first event of the healthy bot").await;
    arrived(&mut received_b, "the second event of the healthy bot").await;
    let first = json(
        &arrived(&mut received_a, "the slow bot's first attempt")
            .await
            .body,
    );
    assert_eq!(first["raw"]["text"], "two");
}

fn raw_bytes(text: &str) -> usize {
    envelope(text).raw.get().len()
}

fn hanging_bot(id: &str, url: Url) -> Bot {
    bot(id, Some(url), Format::Raw(ProviderKind::WuzApi))
}

async fn delivered_text(receiver: &mut UnboundedReceiver<ReceivedDelivery>) -> Value {
    let request = arrived(receiver, "the hanging bot's first attempt").await;
    json(&request.body)["raw"]["text"].clone()
}

#[tokio::test(start_paused = true)]
async fn queue_over_its_byte_limit_drops_the_oldest_for_each_bot() {
    let h = byte_limited(2 * raw_bytes("one"));
    let (url_a, mut received_a) = FakeBot::start(hang).await;
    let (url_b, mut received_b) = FakeBot::start(hang).await;
    let alpha = hanging_bot("alpha", url_a);
    let beta = hanging_bot("beta", url_b);
    h.dispatcher
        .sync_bots(&[alpha.clone(), beta.clone()], everyone());

    for text in ["one", "two", "six"] {
        let shared = envelope(text);
        h.dispatcher.enqueue(&alpha, shared.clone());
        h.dispatcher.enqueue(&beta, shared);
    }

    let stats = h.dispatcher.stats();
    for id in ["alpha", "beta"] {
        assert_eq!(stats[&bot_id(id)].dropped, 1, "{id}");
        assert_eq!(stats[&bot_id(id)].queued, 2, "{id}");
    }
    assert_eq!(delivered_text(&mut received_a).await, "two");
    assert_eq!(delivered_text(&mut received_b).await, "two");
}

#[tokio::test(start_paused = true)]
async fn event_over_the_byte_limit_waits_alone_and_is_delivered() {
    let h = byte_limited(3 * raw_bytes("one"));
    let (url, mut received) = FakeBot::start(hang).await;
    let alpha = hanging_bot("alpha", url);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&alpha), everyone());
    let large = "x".repeat(3 * raw_bytes("one"));
    for text in ["one", "two", "six"] {
        h.dispatcher.enqueue(&alpha, envelope(text));
    }

    h.dispatcher.enqueue(&alpha, envelope(&large));

    let stats = h.dispatcher.stats()[&bot_id("alpha")];
    assert_eq!(stats.dropped, 3);
    assert_eq!(stats.queued, 1);
    assert_eq!(delivered_text(&mut received).await, large.as_str());
}

#[tokio::test(start_paused = true)]
async fn bytes_are_given_back_when_the_worker_takes_an_event() {
    let h = byte_limited(2 * raw_bytes("one"));
    let (url, mut received) = FakeBot::start(hang).await;
    let alpha = hanging_bot("alpha", url);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&alpha), everyone());
    h.dispatcher.enqueue(&alpha, envelope("one"));
    assert_eq!(delivered_text(&mut received).await, "one");

    h.dispatcher.enqueue(&alpha, envelope("two"));
    h.dispatcher.enqueue(&alpha, envelope("six"));

    let stats = h.dispatcher.stats()[&bot_id("alpha")];
    assert_eq!(stats.dropped, 0);
    assert_eq!(stats.queued, 2);
}

#[tokio::test(start_paused = true)]
async fn an_event_is_not_kept_once_it_is_finished() {
    let mut h = harness(256);
    let (url, _received) = FakeBot::start(ok).await;
    let alpha = hanging_bot("alpha", url);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&alpha), everyone());
    let event = envelope("one");
    let kept = Arc::downgrade(&event);

    h.dispatcher.enqueue(&alpha, event);

    h.row_for("alpha").await;
    assert!(kept.upgrade().is_none());
}

#[tokio::test(start_paused = true)]
async fn sync_bots_updates_a_kept_bot_in_place() {
    let mut h = harness(256);
    let (old_url, mut old_received) = FakeBot::start(ok).await;
    let (new_url, mut new_received) = FakeBot::start(ok).await;
    let original = bot("alpha", Some(old_url), Format::Canonical);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&original), everyone());
    h.dispatcher.enqueue(&original, envelope("before"));
    h.rows_for("alpha", 1).await;
    let mut rotated = bot("alpha", Some(new_url), Format::Raw(ProviderKind::WuzApi));
    rotated.signing_secret = Secret::new("rotated-secret".to_owned());

    h.dispatcher
        .sync_bots(std::slice::from_ref(&rotated), everyone());
    h.dispatcher.enqueue(&rotated, envelope("after"));

    h.rows_for("alpha", 2).await;
    taken(&mut old_received, "the delivery before the update");
    assert!(old_received.try_recv().is_err());
    let request = taken(&mut new_received, "the delivery after the update");
    assert!(verify(
        &rotated.signing_secret,
        request.body.as_bytes(),
        &request.signature
    ));
    assert_eq!(json(&request.body)["raw"]["text"], "after");
    assert_eq!(h.dispatcher.stats()[&bot_id("alpha")].delivered, 2);
}

#[tokio::test(start_paused = true)]
async fn bot_without_delivery_is_never_enqueued() {
    let h = harness(256);
    let commands_only = bot("commands", None, Format::Canonical);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&commands_only), everyone());

    h.dispatcher.enqueue(&commands_only, envelope("hi"));

    assert!(h.dispatcher.stats().is_empty());
}

#[tokio::test(start_paused = true)]
async fn sync_bots_stops_workers_of_disabled_and_removed_bots() {
    let h = harness(256);
    let (url_a, _a) = FakeBot::start(ok).await;
    let (url_b, _b) = FakeBot::start(ok).await;
    let (url_c, _c) = FakeBot::start(ok).await;
    let keep = bot("keep", Some(url_a), Format::Canonical);
    let mut disabled = bot("disabled", Some(url_b), Format::Canonical);
    let removed = bot("removed", Some(url_c), Format::Canonical);
    h.dispatcher
        .sync_bots(&[keep.clone(), disabled.clone(), removed], everyone());
    assert_eq!(h.dispatcher.stats().len(), 3);

    disabled.enabled = false;
    h.dispatcher.sync_bots(&[keep, disabled], everyone());

    let stats = h.dispatcher.stats();
    assert_eq!(
        stats.keys().cloned().collect::<Vec<_>>(),
        vec![bot_id("keep")]
    );
}

#[tokio::test(start_paused = true)]
async fn event_that_cannot_be_serialized_fails_without_a_request() {
    let mut h = harness(256);
    let (url, mut received) = FakeBot::start(ok).await;
    let bot = bot("alpha", Some(url), Format::Canonical);
    h.dispatcher
        .sync_bots(std::slice::from_ref(&bot), everyone());
    let mut broken = (*envelope("hi")).clone();
    broken.event.chat = Some(zaporteiro::contract::v1::Chat {
        id: GROUP.to_owned(),
        kind: 999,
    });

    h.dispatcher.enqueue(&bot, Arc::new(broken));

    let row = h.row_for("alpha").await;
    assert_eq!(row.status, DeliveryStatus::Failed);
    assert_eq!(row.attempts, 0);
    assert_eq!(row.error_class.as_deref(), Some("body"));
    assert!(received.try_recv().is_err());
    assert_eq!(h.dispatcher.stats()[&bot_id("alpha")].failed, 1);
}
