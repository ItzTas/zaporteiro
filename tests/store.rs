#[path = "support/db.rs"]
mod db;

use std::collections::BTreeSet;
use std::time::Duration;

use jiff::Timestamp;
use serde_json::value::RawValue;
use zaporteiro::crypto::hash_token;
use zaporteiro::envelope::{Envelope, EventKind};
use zaporteiro::identity::{LidMap, LidPhone};
use zaporteiro::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind,
};
use zaporteiro::rules::{
    ChatMatcher, Conditions, RawOperation, RawPermission, SendGrant, TextCondition, TextOp,
};
use zaporteiro::secret::Secret;
use zaporteiro::store::{DeliveryLogRow, DeliveryStatus, NewRoute, Store, StoreLimits};

use db::TestDb;

const GROUP: &str = "120363000000000000@g.us";
const PERSON: &str = "5500000000000@s.whatsapp.net";

async fn raw(db: &TestDb) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(&db.url(), tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    client
}

fn account_id() -> AccountId {
    AccountId("main".to_owned())
}

fn bot_id(id: &str) -> BotId {
    BotId(id.to_owned())
}

fn chat(id: &str) -> ChatId {
    ChatId(id.to_owned())
}

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_second(seconds).unwrap()
}

fn account() -> Account {
    Account {
        id: account_id(),
        provider: ProviderKind::WuzApi,
        base_url: "http://wuzapi.internal:8080".parse().unwrap(),
        token: Secret::new("provider-token-plain".to_owned()),
        webhook_secret: Secret::new("webhook-secret-plain".to_owned()),
        enabled: true,
    }
}

fn bot(id: &str) -> Bot {
    Bot {
        id: bot_id(id),
        name: format!("{id} bot"),
        delivery: Some(DeliveryTarget::Http {
            url: format!("http://{id}.internal/events").parse().unwrap(),
        }),
        format: Format::Both(ProviderKind::WuzApi),
        token_hash: hash_token(&format!("{id}-token")),
        signing_secret: Secret::new(format!("{id}-signing-plain")),
        enabled: true,
    }
}

fn new_route(matcher: ChatMatcher, conditions: Conditions, bots: &[&str]) -> NewRoute {
    NewRoute {
        account: account_id(),
        matcher,
        conditions: conditions.validate().unwrap(),
        bots: bots.iter().map(|id| bot_id(id)).collect(),
        enabled: true,
    }
}

fn message_in(chat_id: &str) -> Envelope {
    Envelope {
        account: account_id(),
        provider: ProviderKind::WuzApi,
        received_at: Timestamp::UNIX_EPOCH,
        event: Default::default(),
        kind: EventKind::Message,
        account_kind: None,
        chat: Some(chat(chat_id)),
        sender: Some(chat(PERSON)),
        pairs: Vec::new(),
        text: None,
        from_me: false,
        raw: RawValue::from_string("{}".to_owned()).unwrap(),
    }
}

fn delivery(bot: &str, delivery_id: &str, seconds: i64) -> DeliveryLogRow {
    DeliveryLogRow {
        bot: bot_id(bot),
        delivery_id: delivery_id.to_owned(),
        account: account_id(),
        chat: Some(chat(GROUP)),
        kind: EventKind::Message,
        status: DeliveryStatus::Delivered,
        attempts: 1,
        latency: Duration::from_millis(42),
        error_class: None,
        at: at(seconds),
    }
}

async fn seeded(db: &TestDb) -> Store {
    let store = db.store().await;
    store.upsert_account(&account()).await.unwrap();
    store.upsert_bot(&bot("alpha")).await.unwrap();
    store.upsert_bot(&bot("beta")).await.unwrap();
    store
}

#[tokio::test]
async fn migrations_are_idempotent() {
    let Some(db) = TestDb::create().await else {
        return;
    };

    db.store().await;
    db.store().await;

    let versions: Vec<i32> = raw(&db)
        .await
        .query("SELECT version FROM schema_migrations", &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(versions, vec![1]);
}

#[tokio::test]
async fn account_secrets_are_sealed_at_rest() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;

    store.upsert_account(&account()).await.unwrap();

    let row = raw(&db)
        .await
        .query_one("SELECT token, webhook_secret FROM accounts", &[])
        .await
        .unwrap();
    let token: Vec<u8> = row.get(0);
    let webhook_secret: Vec<u8> = row.get(1);
    assert!(!String::from_utf8_lossy(&token).contains("provider-token-plain"));
    assert!(!String::from_utf8_lossy(&webhook_secret).contains("webhook-secret-plain"));
    let accounts = store.accounts().await.unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].id, account_id());
    assert_eq!(accounts[0].provider, ProviderKind::WuzApi);
    assert_eq!(accounts[0].base_url, account().base_url);
    assert_eq!(accounts[0].token.expose(), "provider-token-plain");
    assert_eq!(accounts[0].webhook_secret.expose(), "webhook-secret-plain");
    assert!(accounts[0].enabled);
}

#[tokio::test]
async fn bot_round_trip_seals_the_signing_secret() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    let alpha = bot("alpha");
    store.upsert_bot(&alpha).await.unwrap();

    let bots = store.bots().await.unwrap();

    assert_eq!(bots.len(), 1);
    let found = &bots[0];
    assert_eq!(found.id, alpha.id);
    assert_eq!(found.name, alpha.name);
    assert!(found.delivery == alpha.delivery);
    assert_eq!(found.format, alpha.format);
    assert_eq!(found.token_hash, alpha.token_hash);
    assert_eq!(found.signing_secret.expose(), "alpha-signing-plain");
    let sealed: Vec<u8> = raw(&db)
        .await
        .query_one("SELECT signing_secret FROM bots", &[])
        .await
        .unwrap()
        .get(0);
    assert!(!String::from_utf8_lossy(&sealed).contains("alpha-signing-plain"));

    store.delete_bot(&alpha.id).await.unwrap();

    assert!(store.bots().await.unwrap().is_empty());
}

#[tokio::test]
async fn route_round_trip_keeps_conditions() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let conditions = Conditions {
        kinds: Some(BTreeSet::from([EventKind::Message, EventKind::Reaction])),
        sender_allow: Some(BTreeSet::from([chat(PERSON)])),
        sender_block: BTreeSet::from([chat("5500000000001@s.whatsapp.net")]),
        text: Some(TextCondition {
            op: TextOp::Regex,
            value: "^deploy (prod|staging)$".to_owned(),
            case_sensitive: true,
        }),
        include_from_me: true,
        ..Conditions::default()
    };

    let id = store
        .insert_route(new_route(
            ChatMatcher::Chat(chat(GROUP)),
            conditions.clone(),
            &["alpha", "beta"],
        ))
        .await
        .unwrap();

    let routes = store.routes().await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].id, id);
    assert_eq!(routes[0].account, account_id());
    assert_eq!(routes[0].matcher, ChatMatcher::Chat(chat(GROUP)));
    assert_eq!(routes[0].conditions.source(), &conditions);
    assert_eq!(
        routes[0].bots,
        BTreeSet::from([bot_id("alpha"), bot_id("beta")])
    );
    assert!(routes[0].enabled);

    let mut updated = routes[0].clone();
    updated.matcher = ChatMatcher::AllGroups;
    updated.bots = BTreeSet::from([bot_id("beta")]);
    updated.enabled = false;
    store.update_route(&updated).await.unwrap();

    let routes = store.routes().await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].matcher, ChatMatcher::AllGroups);
    assert_eq!(routes[0].conditions.source(), &conditions);
    assert_eq!(routes[0].bots, BTreeSet::from([bot_id("beta")]));
    assert!(!routes[0].enabled);

    store.delete_route(id).await.unwrap();

    assert!(store.routes().await.unwrap().is_empty());
}

#[tokio::test]
async fn load_routing_reflects_writes() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let id = store
        .insert_route(new_route(
            ChatMatcher::AllGroups,
            Conditions::default(),
            &["alpha"],
        ))
        .await
        .unwrap();
    store
        .insert_grant(&SendGrant {
            bot: bot_id("alpha"),
            account: account_id(),
            matcher: ChatMatcher::Chat(chat(GROUP)),
        })
        .await
        .unwrap();

    let routing = store.load_routing().await.unwrap();

    let account_ids: Vec<_> = routing.accounts.iter().map(|account| &account.id).collect();
    let bot_ids: Vec<_> = routing.bots.iter().map(|bot| &bot.id).collect();
    assert_eq!(account_ids, [&account_id()]);
    assert_eq!(bot_ids, [&bot_id("alpha"), &bot_id("beta")]);
    let rules = routing.rules;
    assert_eq!(
        rules.targets(&message_in(GROUP), &LidMap::default()).bots,
        BTreeSet::from([bot_id("alpha")])
    );
    assert!(
        rules
            .targets(&message_in(PERSON), &LidMap::default())
            .bots
            .is_empty()
    );
    assert!(rules.may_send(
        &bot_id("alpha"),
        &account_id(),
        &chat(GROUP),
        &LidMap::default()
    ));
    assert!(!rules.may_send(
        &bot_id("beta"),
        &account_id(),
        &chat(GROUP),
        &LidMap::default()
    ));

    let mut route = store.routes().await.unwrap().remove(0);
    route.enabled = false;
    store.update_route(&route).await.unwrap();

    let rules = store.load_routing().await.unwrap().rules;

    assert_eq!(route.id, id);
    assert!(
        rules
            .targets(&message_in(GROUP), &LidMap::default())
            .bots
            .is_empty()
    );
}

fn operations(names: &[&str]) -> BTreeSet<RawOperation> {
    names
        .iter()
        .map(|name| RawOperation((*name).to_owned()))
        .collect()
}

fn permission(bot: &str, names: &[&str]) -> RawPermission {
    RawPermission {
        bot: bot_id(bot),
        account: account_id(),
        operations: operations(names),
    }
}

#[tokio::test]
async fn raw_permission_round_trip() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let second = AccountId("second".to_owned());
    store
        .upsert_account(&Account {
            id: second.clone(),
            ..account()
        })
        .await
        .unwrap();
    let send = RawOperation("POST /chat/send/text".to_owned());
    let alpha = permission("alpha", &["GET /group/list", "POST /chat/send/text"]);
    let elsewhere = RawPermission {
        account: second,
        ..permission("alpha", &["GET /session/status"])
    };
    let beta = permission("beta", &["GET /user/contacts"]);
    for written in [&beta, &elsewhere, &alpha] {
        store.set_raw_permission(written).await.unwrap();
    }

    assert_eq!(
        store.raw_permissions().await.unwrap(),
        [alpha, elsewhere.clone(), beta.clone()]
    );
    let rules = store.load_routing().await.unwrap().rules;
    assert!(rules.may_call_raw(&bot_id("alpha"), &account_id(), &send));
    assert!(!rules.may_call_raw(&bot_id("beta"), &account_id(), &send));

    let replaced = permission("alpha", &["GET /group/info"]);
    store.set_raw_permission(&replaced).await.unwrap();

    assert_eq!(
        store.raw_permissions().await.unwrap(),
        [replaced, elsewhere.clone(), beta.clone()]
    );

    store
        .set_raw_permission(&permission("alpha", &[]))
        .await
        .unwrap();

    assert_eq!(store.raw_permissions().await.unwrap(), [elsewhere, beta]);
}

#[tokio::test]
async fn concurrent_raw_permission_writes_leave_one_of_the_sets() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let one = permission("alpha", &["GET /group/list"]);
    let other = permission("alpha", &["GET /user/contacts"]);

    for _ in 0..20 {
        let (first, second) = tokio::join!(
            store.set_raw_permission(&one),
            store.set_raw_permission(&other)
        );
        first.unwrap();
        second.unwrap();

        let stored = store.raw_permissions().await.unwrap();

        assert!(
            stored == [one.clone()] || stored == [other.clone()],
            "{stored:?}"
        );
    }
}

#[tokio::test]
async fn deleting_a_bot_removes_its_raw_permissions() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    for bot in ["alpha", "beta"] {
        store
            .set_raw_permission(&permission(bot, &["GET /group/list"]))
            .await
            .unwrap();
    }

    store.delete_bot(&bot_id("alpha")).await.unwrap();

    assert_eq!(
        store.raw_permissions().await.unwrap(),
        [permission("beta", &["GET /group/list"])]
    );
}

#[tokio::test]
async fn deleting_an_account_removes_its_raw_permissions() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    store
        .set_raw_permission(&permission("alpha", &["GET /group/list"]))
        .await
        .unwrap();

    raw(&db)
        .await
        .execute("DELETE FROM accounts", &[])
        .await
        .unwrap();

    assert!(store.raw_permissions().await.unwrap().is_empty());
}

#[tokio::test]
async fn load_routing_names_a_route_whose_conditions_no_longer_validate() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let id = store
        .insert_route(new_route(
            ChatMatcher::AllGroups,
            Conditions::default(),
            &["alpha"],
        ))
        .await
        .unwrap();
    raw(&db)
        .await
        .execute(
            "UPDATE routes SET conditions = '{\"version\": 2}'::jsonb WHERE id = $1",
            &[&id.0],
        )
        .await
        .unwrap();

    let Err(error) = store.load_routing().await else {
        panic!("expected the invalid route to be rejected");
    };

    assert!(error.to_string().contains(&format!("route {}", id.0)));
}

#[tokio::test]
async fn grants_are_unique_per_triple_and_deletable() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let group_grant = SendGrant {
        bot: bot_id("alpha"),
        account: account_id(),
        matcher: ChatMatcher::Chat(chat(GROUP)),
    };
    let all_direct = SendGrant {
        bot: bot_id("alpha"),
        account: account_id(),
        matcher: ChatMatcher::AllDirect,
    };

    store.insert_grant(&group_grant).await.unwrap();
    store.insert_grant(&group_grant).await.unwrap();
    store.insert_grant(&all_direct).await.unwrap();

    let grants = store.grants().await.unwrap();
    assert_eq!(grants.len(), 2);
    assert!(
        grants
            .iter()
            .any(|grant| grant.matcher == ChatMatcher::Chat(chat(GROUP)))
    );
    assert!(
        grants
            .iter()
            .any(|grant| grant.matcher == ChatMatcher::AllDirect)
    );

    store.delete_grant(&group_grant).await.unwrap();

    let grants = store.grants().await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].matcher, ChatMatcher::AllDirect);
}

#[tokio::test]
async fn the_schema_refuses_a_grant_for_account_events() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let grant = SendGrant {
        bot: bot_id("alpha"),
        account: account_id(),
        matcher: ChatMatcher::Account,
    };

    assert!(store.insert_grant(&grant).await.is_err());
    assert!(store.grants().await.unwrap().is_empty());
}

#[tokio::test]
async fn recent_deliveries_filter_by_bot_and_list_newest_first() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    let mut failed = delivery("alpha", "d-2", 200);
    failed.status = DeliveryStatus::Failed;
    failed.attempts = 3;
    failed.chat = None;
    failed.error_class = Some("timeout".to_owned());
    store
        .log_delivery(&delivery("alpha", "d-1", 100))
        .await
        .unwrap();
    store.log_delivery(&failed).await.unwrap();
    store
        .log_delivery(&delivery("beta", "d-3", 300))
        .await
        .unwrap();

    let alpha = store
        .recent_deliveries(Some(&bot_id("alpha")), 10)
        .await
        .unwrap();
    let all = store.recent_deliveries(None, 2).await.unwrap();

    assert_eq!(alpha.len(), 2);
    assert_eq!(alpha[0].delivery_id, "d-2");
    assert_eq!(alpha[0].status, DeliveryStatus::Failed);
    assert_eq!(alpha[0].attempts, 3);
    assert_eq!(alpha[0].chat, None);
    assert_eq!(alpha[0].error_class.as_deref(), Some("timeout"));
    assert_eq!(alpha[0].at, at(200));
    assert_eq!(alpha[1].delivery_id, "d-1");
    assert_eq!(alpha[1].status, DeliveryStatus::Delivered);
    assert_eq!(alpha[1].chat, Some(chat(GROUP)));
    assert_eq!(alpha[1].kind, EventKind::Message);
    assert_eq!(alpha[1].latency, Duration::from_millis(42));
    assert_eq!(alpha[1].account, account_id());
    assert_eq!(
        all.iter()
            .map(|row| row.delivery_id.as_str())
            .collect::<Vec<_>>(),
        vec!["d-3", "d-2"]
    );
}

#[tokio::test]
async fn trim_removes_only_old_rows() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    store
        .log_delivery(&delivery("alpha", "old", 100))
        .await
        .unwrap();
    store
        .log_delivery(&delivery("alpha", "edge", 200))
        .await
        .unwrap();
    store
        .log_delivery(&delivery("alpha", "new", 300))
        .await
        .unwrap();

    let removed = store.trim_activity(at(200)).await.unwrap();

    assert_eq!(removed, 1);
    let left: BTreeSet<String> = store
        .recent_deliveries(None, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.delivery_id)
        .collect();
    assert_eq!(left, BTreeSet::from(["edge".to_owned(), "new".to_owned()]));
}

#[tokio::test]
async fn unmatched_counts_accumulate() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;

    store
        .record_unmatched(&account_id(), &chat(GROUP), at(100))
        .await
        .unwrap();
    store
        .record_unmatched(&account_id(), &chat(GROUP), at(300))
        .await
        .unwrap();
    store
        .record_unmatched(&account_id(), &chat(GROUP), at(200))
        .await
        .unwrap();
    store
        .record_unmatched(&account_id(), &chat(PERSON), at(250))
        .await
        .unwrap();

    let rows = store.unmatched(&account_id(), 10).await.unwrap();

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].chat, chat(GROUP));
    assert_eq!(rows[0].count, 3);
    assert_eq!(rows[0].last_seen, at(300));
    assert_eq!(rows[1].chat, chat(PERSON));
    assert_eq!(rows[1].count, 1);
    assert_eq!(rows[1].last_seen, at(250));
    assert_eq!(store.unmatched(&account_id(), 1).await.unwrap().len(), 1);
    assert!(
        store
            .unmatched(&AccountId("other".to_owned()), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn record(store: &Store, chat_id: &str, seconds: i64) {
    store
        .record_unmatched(&account_id(), &chat(chat_id), at(seconds))
        .await
        .unwrap();
}

async fn unmatched_chats(store: &Store) -> Vec<ChatId> {
    let rows = store.unmatched(&account_id(), 10).await.unwrap();
    rows.into_iter().map(|row| row.chat).collect()
}

#[tokio::test]
async fn trim_removes_the_unmatched_chats_not_seen_since_the_cutoff() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    record(&store, "old@g.us", 100).await;
    record(&store, "edge@g.us", 200).await;
    record(&store, "back@g.us", 100).await;
    record(&store, "back@g.us", 300).await;

    let removed = store.trim_activity(at(200)).await.unwrap();

    assert_eq!(removed, 1);
    assert_eq!(
        unmatched_chats(&store).await,
        [chat("back@g.us"), chat("edge@g.us")]
    );
}

#[tokio::test]
async fn a_trim_longer_than_one_answer_is_done_in_batches() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    seeded(&db).await;
    raw(&db)
        .await
        .batch_execute(
            "INSERT INTO delivery_log (bot, delivery_id, account, event_kind, status, attempts,
                                       latency_ms, logged_at)
                 SELECT 'alpha', 'delivery', 'main', 'message', 'delivered', 1, 0, to_timestamp(0)
                 FROM generate_series(1, 50);
             INSERT INTO unmatched_events (account, chat_id, last_seen, count)
                 SELECT 'main', number::text, to_timestamp(0), 1 FROM generate_series(1, 50) AS number;
             CREATE FUNCTION slow_delete() RETURNS trigger LANGUAGE plpgsql
                 AS $$ BEGIN PERFORM pg_sleep(0.1); RETURN OLD; END $$;
             CREATE TRIGGER slow_delete BEFORE DELETE ON delivery_log
                 FOR EACH ROW EXECUTE FUNCTION slow_delete();
             CREATE TRIGGER slow_delete BEFORE DELETE ON unmatched_events
                 FOR EACH ROW EXECUTE FUNCTION slow_delete()",
        )
        .await
        .unwrap();
    let limits = StoreLimits {
        answer: Duration::from_secs(3),
        trim_batch: 5,
        ..StoreLimits::default()
    };
    let store = Store::connect(&Secret::new(db.url()), db::secret_box(), limits)
        .await
        .unwrap();

    let removed = store.trim_activity(at(200)).await.unwrap();

    assert_eq!(removed, 100);
    assert!(store.recent_deliveries(None, 100).await.unwrap().is_empty());
    assert!(unmatched_chats(&store).await.is_empty());
}

#[tokio::test]
async fn unmatched_counts_go_with_their_account() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    record(&store, GROUP, 100).await;

    store.delete_account(&account_id()).await.unwrap();

    assert!(unmatched_chats(&store).await.is_empty());
}

#[tokio::test]
async fn a_chat_of_a_deleted_account_is_not_counted() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;

    record(&store, GROUP, 100).await;

    assert!(unmatched_chats(&store).await.is_empty());
}

fn pair(lid: &str, phone: &str) -> LidPhone {
    LidPhone::new(lid, phone).unwrap()
}

#[tokio::test]
async fn lid_pairs_round_trip_and_replace() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let other = Account {
        id: AccountId("other".to_owned()),
        ..account()
    };
    store.upsert_account(&other).await.unwrap();
    let first = pair("100000000000001@lid", "5500000000001@s.whatsapp.net");
    let second = pair("100000000000002@lid", "5500000000002@s.whatsapp.net");
    for stored in [&first, &second] {
        store.save_lid_phone(&account_id(), stored).await.unwrap();
    }
    store.save_lid_phone(&other.id, &first).await.unwrap();
    store.save_lid_phone(&account_id(), &first).await.unwrap();
    assert_eq!(
        store.load_routing().await.unwrap().pairs,
        [
            (account_id(), first.clone()),
            (account_id(), second.clone()),
            (other.id.clone(), first.clone()),
        ]
    );

    let crossed = pair("100000000000001@lid", "5500000000002@s.whatsapp.net");
    store.save_lid_phone(&account_id(), &crossed).await.unwrap();

    assert_eq!(
        store.load_routing().await.unwrap().pairs,
        [(account_id(), crossed), (other.id, first)]
    );
    raw(&db)
        .await
        .execute("DELETE FROM accounts", &[])
        .await
        .unwrap();
    assert!(store.load_routing().await.unwrap().pairs.is_empty());

    let orphan = pair("100000000000001@lid", "5500000000001@s.whatsapp.net");
    store.save_lid_phone(&account_id(), &orphan).await.unwrap();

    assert!(store.load_routing().await.unwrap().pairs.is_empty());
}

#[tokio::test]
async fn loading_the_routing_and_writing_activity_do_not_wait_for_each_other() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = seeded(&db).await;
    let holder = raw(&db).await;
    let learned = pair("100000000000001@lid", "5500000000001@s.whatsapp.net");
    let row = DeliveryLogRow {
        bot: bot_id("alpha"),
        delivery_id: "delivery-1".to_owned(),
        account: account_id(),
        chat: Some(chat(GROUP)),
        kind: EventKind::Message,
        status: DeliveryStatus::Delivered,
        attempts: 1,
        latency: Duration::ZERO,
        error_class: None,
        at: at(100),
    };

    holder
        .batch_execute(
            "BEGIN; LOCK TABLE delivery_log, unmatched_events, lid_phones IN ROW EXCLUSIVE MODE",
        )
        .await
        .unwrap();
    let loaded = store.load_routing().await;
    holder.batch_execute("ROLLBACK").await.unwrap();
    holder
        .batch_execute(
            "BEGIN; LOCK TABLE accounts, bots, routes, route_bots, send_grants, raw_permissions
             IN SHARE MODE",
        )
        .await
        .unwrap();
    record(&store, GROUP, 100).await;
    store.save_lid_phone(&account_id(), &learned).await.unwrap();
    store.log_delivery(&row).await.unwrap();

    assert!(loaded.is_ok());
    holder.batch_execute("ROLLBACK").await.unwrap();
}

#[tokio::test]
async fn a_database_error_carries_only_its_sqlstate() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = db.store().await;
    store.upsert_bot(&bot("alpha")).await.unwrap();
    let mut twin = bot("beta");
    twin.token_hash = bot("alpha").token_hash;

    let error = store.upsert_bot(&twin).await.unwrap_err();

    assert_eq!(error.to_string(), "database error: SQLSTATE 23505");
    assert!(std::error::Error::source(&error).is_none());
}

#[tokio::test]
async fn an_unreachable_database_is_named_by_its_network_error() {
    let url = Secret::new("postgres://zaporteiro@127.0.0.1:1/zaporteiro".to_owned());

    let error = Store::connect(&url, db::secret_box(), StoreLimits::default())
        .await
        .err()
        .unwrap();

    assert_eq!(
        error.to_string(),
        "could not get a database connection: connection refused"
    );
    assert!(std::error::Error::source(&error).is_none());
}
