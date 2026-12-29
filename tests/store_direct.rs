#[path = "support/db.rs"]
mod db;

use jiff::{SignedDuration, Timestamp};
use zaporteiro::crypto::hash_token;
use zaporteiro::direct::{DirectPermission, DirectSession};
use zaporteiro::model::{Account, AccountId, Bot, BotId, ChatId, Format, ProviderKind};
use zaporteiro::secret::Secret;
use zaporteiro::store::Store;
use zaporteiro::store::direct::{OPEN_SESSIONS_LIMIT, Opening, SessionRequest};

use db::TestDb;

const GROUP: &str = "120363000000000000@g.us";
const OTHER_GROUP: &str = "120363000000000001@g.us";
const PLAYER: &str = "5500000000000@s.whatsapp.net";
const OTHER_PLAYER: &str = "100000000000001@lid";

fn main_account() -> AccountId {
    AccountId("main".to_owned())
}

fn alpha() -> BotId {
    BotId("alpha".to_owned())
}

fn chat(id: &str) -> ChatId {
    ChatId(id.to_owned())
}

fn after(minutes: i64) -> Timestamp {
    Timestamp::from_second(1_700_000_000).unwrap() + SignedDuration::from_mins(minutes)
}

fn permission(group: &str, minutes: u16) -> DirectPermission {
    DirectPermission {
        bot: alpha(),
        account: main_account(),
        group: chat(group),
        minutes,
    }
}

fn request(name: &str, group: &str, people: &[&str], wanted: Option<i64>) -> SessionRequest {
    SessionRequest {
        bot: alpha(),
        account: main_account(),
        name: name.to_owned(),
        group: chat(group),
        people: people.iter().map(|id| chat(id)).collect(),
        wanted: wanted.map(SignedDuration::from_mins),
    }
}

async fn permitted(db: &TestDb) -> Store {
    let store = db.store().await;
    store
        .upsert_account(&Account {
            id: main_account(),
            provider: ProviderKind::WuzApi,
            base_url: "http://wuzapi.internal:8080".parse().unwrap(),
            token: Secret::new("provider-token".to_owned()),
            webhook_secret: Secret::new("webhook-secret".to_owned()),
            enabled: true,
        })
        .await
        .unwrap();
    store
        .upsert_bot(&Bot {
            id: alpha(),
            name: "Alpha bot".to_owned(),
            delivery: None,
            format: Format::Canonical,
            token_hash: hash_token("alpha-token"),
            signing_secret: Secret::new("alpha-signing".to_owned()),
            enabled: true,
        })
        .await
        .unwrap();
    for group in [GROUP, OTHER_GROUP] {
        let permission = permission(group, 120);
        store.set_direct_permission(&permission).await.unwrap();
    }
    store
}

async fn open(store: &Store, request: SessionRequest, now: Timestamp) -> Opening {
    store.open_direct_session(&request, now).await.unwrap()
}

async fn only_session(store: &Store) -> DirectSession {
    let mut sessions = store.direct_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    sessions.remove(0)
}

#[tokio::test]
async fn a_session_lasts_as_long_as_asked_within_the_limit() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;

    for (name, wanted, minutes) in [
        ("short", Some(30), 30),
        ("whole", None, 120),
        ("long", Some(600), 120),
    ] {
        let opened = open(&store, request(name, GROUP, &[PLAYER], wanted), after(0)).await;

        let until = after(minutes);
        assert_eq!(opened, Opening::Open { until }, "{name}");
        let sessions = store.direct_sessions().await.unwrap();
        let session = sessions.iter().find(|session| session.name == name);
        assert_eq!(session.unwrap().expires_at, until, "{name}");
    }
}

#[tokio::test]
async fn opening_again_replaces_the_players_and_keeps_the_limit() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;
    let first = request("night", GROUP, &[PLAYER, OTHER_PLAYER], Some(30));
    open(&store, first, after(0)).await;

    let again = request("night", GROUP, &[OTHER_PLAYER], Some(119));
    let renewed = open(&store, again, after(20)).await;

    let until = after(120);
    assert_eq!(renewed, Opening::Open { until });
    let session = only_session(&store).await;
    assert_eq!(session.people, [chat(OTHER_PLAYER)].into());
    assert_eq!(session.opened_at, after(0));
    assert_eq!(session.expires_at, until);
}

#[tokio::test]
async fn a_name_is_free_again_once_its_session_ended() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;
    open(&store, request("night", GROUP, &[PLAYER], None), after(0)).await;
    let elsewhere = || request("night", OTHER_GROUP, &[PLAYER], None);

    let during = open(&store, elsewhere(), after(119)).await;
    let afterwards = open(&store, elsewhere(), after(120)).await;

    assert_eq!(during, Opening::OfAnotherGroup);
    assert_eq!(afterwards, Opening::Open { until: after(240) });
    assert_eq!(only_session(&store).await.opened_at, after(120));
}

#[tokio::test]
async fn a_group_without_a_permission_opens_nothing() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;
    let group = "120363000000000002@g.us";

    let opened = open(&store, request("night", group, &[PLAYER], None), after(0)).await;

    assert_eq!(opened, Opening::NotPermitted);
    assert!(store.direct_sessions().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_bot_has_a_limited_number_of_open_sessions() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;
    let named = |n: i64| request(&format!("game-{n}"), GROUP, &[PLAYER], None);
    for n in 0..OPEN_SESSIONS_LIMIT {
        let opened = open(&store, named(n), after(0)).await;
        assert!(matches!(opened, Opening::Open { .. }), "{n}: {opened:?}");
    }

    let one_more = open(&store, named(OPEN_SESSIONS_LIMIT), after(1)).await;
    let renewed = open(&store, named(0), after(1)).await;
    let later = open(&store, named(OPEN_SESSIONS_LIMIT), after(120)).await;

    assert_eq!(one_more, Opening::TooMany);
    assert!(matches!(renewed, Opening::Open { .. }), "{renewed:?}");
    assert!(matches!(later, Opening::Open { .. }), "{later:?}");
}

#[tokio::test]
async fn a_lower_limit_shortens_open_sessions_and_a_higher_one_does_not_extend_them() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;
    open(&store, request("night", GROUP, &[PLAYER], None), after(0)).await;

    for (minutes, ends) in [(45, 45), (300, 45)] {
        let changed = permission(GROUP, minutes);
        store.set_direct_permission(&changed).await.unwrap();

        assert_eq!(only_session(&store).await.expires_at, after(ends));
        let permissions = store.direct_permissions().await.unwrap();
        assert_eq!(permissions, [changed, permission(OTHER_GROUP, 120)]);
    }
}

#[tokio::test]
async fn sessions_end_with_their_permission_or_by_name() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;
    for (name, group) in [("one", GROUP), ("two", OTHER_GROUP), ("three", OTHER_GROUP)] {
        open(&store, request(name, group, &[PLAYER], None), after(0)).await;
    }

    store
        .delete_direct_permission(&alpha(), &main_account(), &chat(GROUP))
        .await
        .unwrap();
    let close = async || {
        store
            .close_direct_session(&alpha(), &main_account(), "two")
            .await
            .unwrap()
    };

    assert!(close().await);
    assert!(!close().await);
    assert_eq!(only_session(&store).await.name, "three");
}

#[tokio::test]
async fn trimming_deletes_only_the_sessions_that_ended() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = permitted(&db).await;
    open(&store, request("old", GROUP, &[PLAYER], Some(30)), after(0)).await;
    open(&store, request("new", GROUP, &[PLAYER], None), after(0)).await;

    let trimmed = store.trim_direct_sessions(after(30)).await.unwrap();

    assert_eq!(trimmed, 1);
    assert_eq!(only_session(&store).await.name, "new");
}
