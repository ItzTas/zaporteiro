#[path = "support/admin_disabling.rs"]
mod admin_disabling;
#[path = "support/admin_fields.rs"]
mod admin_fields;
#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/admin_rejections.rs"]
mod admin_rejections;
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
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/relay.rs"]
mod relay;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use jiff::Timestamp;
use serde_json::json;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::queue::QueueSettings;
use zaporteiro::model::{AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind};
use zaporteiro::rules::{ChatMatcher, Conditions, SendGrant};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store, StoreLimits};

use admin_disabling::assert_writers_disable_themselves;
use admin_fields::assert_field_error;
use admin_harness::{Answer, BOUND, CSRF_MARKER, Harness};
use admin_rejections::assert_scrolls_to_the_rejection;
use admin_seed::bot;
use admin_writes::{
    assert_no_secret, assert_scrolls_errors_to_the_top, assert_scrolls_to_the_flash, break_routing,
    connect, post_while_the_table_vanishes, start_with_database,
};
use db::{TestDb, secret_box};
use fake_bot::{FakeBot, ReceivedDelivery};
use log_capture::logged;
use relay::Relay;

const GROUP: &str = "120363000000000000@g.us";

impl Harness {
    async fn bot(&self, id: &str) -> Bot {
        let bots = self.store.bots().await.unwrap();
        bots.into_iter()
            .find(|bot| bot.id.0 == id)
            .expect("the bot is stored")
    }

    async fn route_everything_to_alpha(&self) {
        self.store
            .insert_route(NewRoute {
                account: AccountId("main".to_owned()),
                matcher: ChatMatcher::AllGroups,
                conditions: Conditions::default().validate().unwrap(),
                bots: [BotId("alpha".to_owned())].into(),
                enabled: true,
            })
            .await
            .unwrap();
    }

    async fn grant_alpha(&self) {
        self.store
            .insert_grant(&SendGrant {
                bot: BotId("alpha".to_owned()),
                account: AccountId("main".to_owned()),
                matcher: ChatMatcher::Chat(ChatId(GROUP.to_owned())),
            })
            .await
            .unwrap();
    }

    async fn send_as(&self, token: &str) -> StatusCode {
        let command = json!({"sendText": {"chat": {"id": GROUP}, "text": "hello there"}});
        let request = Request::post("/v1/accounts/main/commands")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(command.to_string()))
            .unwrap();
        self.send(request).await.status
    }
}

fn bot_fields<'a>(
    id: &'a str,
    name: &'a str,
    delivery_url: &'a str,
    format: &'a str,
) -> [(&'a str, &'a str); 5] {
    [
        ("id", id),
        ("name", name),
        ("delivery_url", delivery_url),
        ("format", format),
        ("enabled", "on"),
    ]
}

fn shown(answer: &Answer, field: &str) -> String {
    let (_, rest) = answer
        .body
        .split_once(&format!(r#"id="{field}""#))
        .unwrap_or_else(|| panic!("{field} is shown: {}", answer.body));
    let (_, rest) = rest.split_once('>').unwrap();
    rest.split('<').next().unwrap().to_owned()
}

async fn delivery(deliveries: &mut UnboundedReceiver<ReceivedDelivery>) -> ReceivedDelivery {
    timeout(BOUND, deliveries.recv())
        .await
        .expect("timed out: the delivery")
        .unwrap()
}

#[tokio::test]
async fn bot_token_and_signing_secret_are_shown_once() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = "http://bot.example.invalid/events";

    let fields = bot_fields("beta", "  Beta bot  ", url, "canonical+raw:wuzapi");
    let created = h.post(&session, "/bots", &fields).await;

    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    assert!(created.body.contains("will not be shown again"));
    let token = shown(&created, "bot-token");
    let signing = shown(&created, "bot-signing-secret");
    let bot = h.bot("beta").await;
    assert_eq!(bot.name, "Beta bot");
    assert_eq!(bot.format, Format::Both(ProviderKind::WuzApi));
    assert!(bot.enabled);
    assert!(
        matches!(&bot.delivery, Some(DeliveryTarget::Http { url: kept }) if kept.as_str() == url)
    );
    assert_eq!(bot.token_hash, hash_token(&token));
    assert_eq!(bot.signing_secret.expose(), signing);
    assert_ne!(token, signing);

    for later in [
        h.get(&session, "/bots").await,
        h.get(&session, "/bots/beta").await,
        h.post(&session, "/bots/beta", &fields).await,
        h.post(&session, "/bots", &fields).await,
    ] {
        assert!(!later.body.contains(&token), "{}", later.body);
        assert!(!later.body.contains(&signing), "{}", later.body);
    }
    let logs = logged();
    assert!(logs.contains("bot created bot=beta"), "{logs}");
    assert!(!logs.contains(&token) && !logs.contains(&signing), "{logs}");
}

#[tokio::test]
async fn editing_a_bot_keeps_its_token_and_signing_secret() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let answer = h
        .post(
            &session,
            "/bots/alpha",
            &[("name", "Renamed"), ("format", "raw:wuzapi")],
        )
        .await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.body.contains("Renamed"));
    assert!(!answer.body.contains("alpha-signing"));
    let bot = h.bot("alpha").await;
    assert_eq!(bot.name, "Renamed");
    assert_eq!(bot.format, Format::Raw(ProviderKind::WuzApi));
    assert!(bot.delivery.is_none());
    assert!(!bot.enabled);
    assert_eq!(bot.token_hash, hash_token("alpha-token"));
    assert_eq!(bot.signing_secret.expose(), "alpha-signing");
    assert!(logged().contains("bot updated bot=alpha"));
}

#[tokio::test]
async fn rotating_a_token_revokes_the_old_one() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.grant_alpha().await;
    h.reload().await;
    assert_eq!(h.send_as("alpha-token").await, StatusCode::OK);

    let answer = h.post(&session, "/bots/alpha/token", &[]).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let token = shown(&answer, "bot-token");
    assert!(!answer.body.contains("alpha-signing"));
    assert_eq!(h.send_as("alpha-token").await, StatusCode::UNAUTHORIZED);
    assert_eq!(h.send_as(&token).await, StatusCode::OK);
    assert!(logged().contains("bot token rotated bot=alpha"));
}

#[tokio::test]
async fn an_edit_does_not_undo_a_rotation_made_at_the_same_time() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let fields = bot_fields("", "Alpha bot", "", "canonical");

    for _ in 0..20 {
        let (rotated, edited) = tokio::join!(
            h.post(&session, "/bots/alpha/token", &[]),
            h.post(&session, "/bots/alpha", &fields),
        );

        assert_eq!(edited.status, StatusCode::OK);
        let token = shown(&rotated, "bot-token");
        assert_eq!(h.bot("alpha").await.token_hash, hash_token(&token));
    }
}

#[tokio::test]
async fn rotating_the_signing_secret_changes_the_signature() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let (url, mut deliveries) = FakeBot::start(|_| Some(StatusCode::OK)).await;
    let mut listening = bot();
    listening.delivery = Some(DeliveryTarget::Http { url });
    h.store.upsert_bot(&listening).await.unwrap();
    h.route_everything_to_alpha().await;
    h.reload().await;
    let old = Secret::new("alpha-signing".to_owned());
    h.webhook("main", "fixture-secret").await;
    let before = delivery(&mut deliveries).await;
    assert!(verify(&old, before.body.as_bytes(), &before.signature));

    let answer = h.post(&session, "/bots/alpha/signing-secret", &[]).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let new = Secret::new(shown(&answer, "bot-signing-secret"));
    h.webhook("main", "fixture-secret").await;
    let after = delivery(&mut deliveries).await;
    assert!(verify(&new, after.body.as_bytes(), &after.signature));
    assert!(!verify(&old, after.body.as_bytes(), &after.signature));
    assert_ne!(after.delivery_id, before.delivery_id);
    assert_eq!(after.content_type, "application/json");
    assert_eq!(h.bot("alpha").await.token_hash, hash_token("alpha-token"));
    assert!(logged().contains("bot signing secret rotated bot=alpha"));
}

#[tokio::test]
async fn deleting_a_bot_detaches_its_routes_and_grants() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.route_everything_to_alpha().await;
    h.grant_alpha().await;
    h.reload().await;
    let page = h.get(&session, "/bots/alpha").await;
    assert!(page.body.contains("hx-confirm=\"Delete bot Alpha bot?"));

    let answer = h.post(&session, "/bots/alpha/delete", &[]).await;

    assert_eq!(answer.header("hx-redirect"), "/bots");
    assert!(h.store.bots().await.unwrap().is_empty());
    let routes = h.store.routes().await.unwrap();
    assert!(routes.iter().all(|route| route.bots.is_empty()));
    assert!(h.store.grants().await.unwrap().is_empty());
    assert_eq!(h.send_as("alpha-token").await, StatusCode::UNAUTHORIZED);
    assert!(logged().contains("bot deleted bot=alpha"));
}

#[tokio::test]
async fn an_unknown_bot_is_404() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.stored().await;
    let fields = bot_fields("ghost", "Ghost", "", "canonical");

    for answer in [
        h.get(&session, "/bots/ghost").await,
        h.post(&session, "/bots/ghost", &fields).await,
        h.post(&session, "/bots/ghost/delete", &[]).await,
        h.post(&session, "/bots/ghost/token", &[]).await,
        h.post(&session, "/bots/ghost/signing-secret", &[]).await,
    ] {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn names_are_escaped() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let name = r#"<script>"'&"#;
    let fields = bot_fields("beta", name, "", "canonical");
    let created = h.post(&session, "/bots", &fields).await;

    for answer in [
        created,
        h.get(&session, "/bots").await,
        h.get(&session, "/bots/beta").await,
        h.post(&session, "/bots/beta", &fields).await,
    ] {
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert!(
            answer.body.contains("&#60;script&#62;&#34;&#39;&#38;"),
            "{}",
            answer.body
        );
        assert!(!answer.body.contains("<script>"), "{}", answer.body);
    }
}

#[tokio::test]
async fn invalid_forms_are_422_and_change_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.stored().await;
    let slug = "Use 1 to 40 lowercase letters, digits or hyphens.";
    let address = "Enter an http or https URL, such as http://my-service:8080.";
    let credentials = "Remove the user name and password from the URL.";

    let long_name = "a".repeat(81);
    let name = "Enter a name of 1 to 80 characters, without control characters.";
    let format = "Choose a format from the list.";
    let cases = [
        ("/bots", bot_fields("", "Beta", "", "canonical"), "id", slug),
        (
            "/bots",
            bot_fields("Beta", "Beta", "", "canonical"),
            "id",
            slug,
        ),
        (
            "/bots",
            bot_fields("alpha", "Beta", "", "canonical"),
            "id",
            "A bot with this id already exists. Choose another id.",
        ),
        (
            "/bots",
            bot_fields("beta", "  ", "", "canonical"),
            "name",
            name,
        ),
        (
            "/bots",
            bot_fields("beta", &long_name, "", "canonical"),
            "name",
            name,
        ),
        (
            "/bots",
            bot_fields("beta", "a\u{7}b", "", "canonical"),
            "name",
            name,
        ),
        (
            "/bots/alpha",
            bot_fields("", "", "", "canonical"),
            "name",
            name,
        ),
        (
            "/bots",
            bot_fields("beta", "Beta", "example.invalid", "canonical"),
            "delivery_url",
            address,
        ),
        (
            "/bots/alpha",
            bot_fields("", "Beta", "http://user:pass@example.invalid/", "canonical"),
            "delivery_url",
            credentials,
        ),
        (
            "/bots",
            bot_fields("beta", "Beta", "", "raw:other"),
            "format",
            format,
        ),
        (
            "/bots/alpha",
            bot_fields("", "Beta", "", ""),
            "format",
            format,
        ),
    ];
    for (path, fields, field, message) in cases {
        let answer = h.post(&session, path, &fields).await;

        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{fields:?}"
        );
        assert_field_error(&answer, path, field, message);
        assert_no_secret(&answer.body);
    }
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn answers_scroll_their_message_into_view() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    assert_scrolls_errors_to_the_top(&h.get(&session, "/bots").await);

    let new_bot = bot_fields("beta", "Beta", "", "canonical");
    let bot = bot_fields("", "Beta", "", "canonical");
    for (path, fields) in [
        ("/bots", &new_bot[..]),
        ("/bots/beta", &bot[..]),
        ("/bots/beta/token", &[]),
        ("/bots/beta/signing-secret", &[]),
    ] {
        let answer = h.post(&session, path, fields).await;

        assert_scrolls_to_the_flash(&answer, path);
    }

    for (path, form) in [("/bots", "new"), ("/bots/alpha", "edit")] {
        let answer = h.post(&session, path, &[]).await;

        assert_scrolls_to_the_rejection(&answer, path, form);
    }
}

#[tokio::test]
async fn a_write_answers_from_what_it_applied() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    let fields = bot_fields("second", "Second bot", "", "canonical");

    let answer =
        post_while_the_table_vanishes(&h, &database, &session, "bots", "/bots", &fields).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.body.contains("second"), "{}", answer.body);
    assert!(answer.body.contains("bot-token"));
}

#[tokio::test]
async fn an_error_on_a_direct_visit_is_a_whole_page() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let visited = h.get(&session, "/bots/ghost").await;
    let swapped = h.post(&session, "/bots/ghost/delete", &[]).await;

    assert_eq!(visited.status, StatusCode::NOT_FOUND);
    for part in [
        "<!DOCTYPE html>",
        r#"<link rel="stylesheet" href="/static/admin.css">"#,
        r#"<a href="/bots">Bots</a>"#,
        CSRF_MARKER,
        "That does not exist. It may have been deleted.",
    ] {
        assert!(visited.body.contains(part), "{part}: {}", visited.body);
    }
    assert_eq!(swapped.status, StatusCode::NOT_FOUND);
    assert_eq!(
        swapped.body,
        r#"<p class="error card" role="alert">That no longer exists. Reload the page.</p>"#
    );
}

#[tokio::test]
async fn an_unapplied_write_that_lost_a_secret_says_to_rotate_it() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    break_routing(&database).await;
    let created = bot_fields("beta", "Beta", "", "canonical");
    let edited = bot_fields("", "Renamed", "", "canonical");

    let one = "The new secret was not shown. Rotate it again to get one you can copy.";
    let both =
        "The new token and signing secret were not shown. Rotate both to get ones you can copy.";

    for (path, fields, advice) in [
        ("/bots", &created[..], Some(both)),
        ("/bots/alpha/token", &[], Some(one)),
        ("/bots/alpha/signing-secret", &[], Some(one)),
        ("/bots/alpha", &edited[..], None),
        ("/bots/alpha/delete", &[], None),
    ] {
        let answer = h.post(&session, path, fields).await;

        assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert!(answer.body.contains("saved, but it is not applied yet"));
        let said = [one, both]
            .into_iter()
            .find(|text| answer.body.contains(text));
        assert_eq!(said, advice, "{path}: {}", answer.body);
    }
}

const UNAPPLIED: &str =
    "A change may not be applied yet. The router keeps trying to load what the database holds.";
const TRYING: &str = "loading the configuration again until that works";
const APPLIED: &str = "the configuration is loaded again";

async fn pass_the_retry_pause() {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
}

async fn mend_routing(database: &str) {
    connect(database)
        .await
        .batch_execute("DELETE FROM routes")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_saved_change_is_applied_once_the_routing_loads_again() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    break_routing(&database).await;
    for (id, name) in [("beta", "Beta"), ("gamma", "Gamma")] {
        let fields = bot_fields(id, name, "", "canonical");
        let answer = h.post(&session, "/bots", &fields).await;
        assert!(answer.body.contains(
            "Your change was saved, but it is not applied yet. The router keeps trying to apply it."
        ));
    }
    let waiting = h.get(&session, "/activity").await;
    assert!(waiting.body.contains(UNAPPLIED), "{}", waiting.body);
    mend_routing(&database).await;

    pass_the_retry_pause().await;

    timeout(BOUND, async {
        while h.get(&session, "/activity").await.body.contains(UNAPPLIED) {}
    })
    .await
    .expect("timed out: the change to be applied");
    let logs = logged();
    assert_eq!(logs.matches(TRYING).count(), 1, "{logs}");
    assert_eq!(logs.matches(APPLIED).count(), 1, "{logs}");
}

#[tokio::test]
async fn a_later_change_that_applies_ends_the_retries() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    break_routing(&database).await;
    let beta = bot_fields("beta", "Beta", "", "canonical");
    h.post(&session, "/bots", &beta).await;
    mend_routing(&database).await;

    let gamma = bot_fields("gamma", "Gamma", "", "canonical");
    h.post(&session, "/bots", &gamma).await;

    let page = h.get(&session, "/activity").await;
    assert!(!page.body.contains(UNAPPLIED), "{}", page.body);
    pass_the_retry_pause().await;
    timeout(BOUND, async {
        while !logged().contains(APPLIED) {
            h.get(&session, "/activity").await;
        }
    })
    .await
    .expect("timed out: the retries to end");
    break_routing(&database).await;
    let delta = bot_fields("delta", "Delta", "", "canonical");
    h.post(&session, "/bots", &delta).await;
    let logs = logged();
    assert_eq!(logs.matches(TRYING).count(), 2, "{logs}");
}

#[tokio::test]
async fn buttons_that_write_cannot_be_pressed_twice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let page = h.get(&session, "/bots/alpha").await;

    assert_writers_disable_themselves(&page, "/bots/alpha");
}

#[tokio::test]
async fn no_two_elements_share_an_id() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let token = bot_fields("token", "Token", "", "canonical");
    let signing = bot_fields("signing-secret", "Signing", "", "canonical");
    h.post(&session, "/bots", &token).await;

    let listed_with_secrets = h.post(&session, "/bots", &signing).await;

    assert_eq!(listed_with_secrets.status, StatusCode::OK);
    let mut ids: Vec<&str> = listed_with_secrets
        .body
        .split(" id=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    let all = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), all, "{}", listed_with_secrets.body);
}

#[tokio::test]
async fn a_rejected_bot_form_keeps_the_typed_values() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = "http://bot.example.invalid/typed";

    for (path, id) in [("/bots", "typed-id"), ("/bots/alpha", "")] {
        let fields = [
            ("id", id),
            ("name", ""),
            ("delivery_url", url),
            ("format", "raw:wuzapi"),
        ];

        let answer = h.post(&session, path, &fields).await;

        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert!(answer.body.contains(&format!(r#"value="{url}""#)), "{path}");
        assert!(
            answer
                .body
                .contains(r#"<option value="raw:wuzapi" selected>"#)
        );
        assert!(!answer.body.contains(r#"name="enabled" checked"#), "{path}");
        assert!(id.is_empty() || answer.body.contains(r#"value="typed-id""#));
    }
}

#[tokio::test]
async fn the_bot_list_names_the_format_with_the_words_of_the_form() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let list = h.get(&session, "/bots").await;

    assert!(
        list.body.contains("<dd>Canonical events</dd>"),
        "{}",
        list.body
    );
}

const UNKNOWN: &str = "The database did not answer, so the router does not know whether your \
                       change was saved. It keeps trying to load what the database holds.";

async fn start_through_a_relay() -> Option<(Harness, String, Relay)> {
    let db = TestDb::create().await?;
    let database = db.url();
    let relay = Relay::start(&database).await;
    let limits = StoreLimits {
        answer: Duration::from_secs(2),
        ..StoreLimits::default()
    };
    let store = Store::connect(&Secret::new(relay.url.clone()), secret_box(), limits)
        .await
        .unwrap();
    let now = Timestamp::now();
    let h = Harness::with_store(db, store, Arc::new(move || now), QueueSettings::default()).await;
    Some((h.seed().await, database, relay))
}

#[tokio::test]
async fn a_write_that_was_not_answered_says_the_router_does_not_know() {
    let Some((h, database, _relay)) = start_through_a_relay().await else {
        return;
    };
    let session = h.log_in().await;
    let holder = connect(&database).await;
    holder
        .batch_execute("BEGIN; LOCK TABLE bots IN SHARE MODE")
        .await
        .unwrap();
    let created = bot_fields("beta", "Beta", "", "canonical");
    let edited = bot_fields("", "Renamed", "", "canonical");

    let one =
        "If it was saved, the new secret was not shown. Rotate it again to get one you can copy.";
    let both = "If it was saved, the new token and signing secret were not shown. Rotate both to get ones you can copy.";

    for (path, fields, advice) in [
        ("/bots", &created[..], Some(both)),
        ("/bots/alpha/token", &[], Some(one)),
        ("/bots/alpha/signing-secret", &[], Some(one)),
        ("/bots/alpha", &edited[..], None),
        ("/bots/alpha/delete", &[], None),
    ] {
        let answer = h.post(&session, path, fields).await;

        assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert!(answer.body.contains(UNKNOWN), "{path}: {}", answer.body);
        let said = [one, both]
            .into_iter()
            .find(|text| answer.body.contains(text));
        assert_eq!(said, advice, "{path}: {}", answer.body);
    }
    holder.batch_execute("ROLLBACK").await.unwrap();
}

#[tokio::test]
async fn a_write_saved_without_an_answer_is_applied_once_the_database_answers() {
    let Some((h, _database, relay)) = start_through_a_relay().await else {
        return;
    };
    let session = h.log_in().await;
    let url = "http://bot.example.invalid/saved-without-an-answer";
    relay.change(|flow| flow.mute_after = Some(b"saved-without-an-answer".to_vec()));

    let answer = h
        .post(
            &session,
            "/bots/alpha",
            &bot_fields("", "Alpha", url, "canonical"),
        )
        .await;

    assert!(answer.body.contains(UNKNOWN), "{}", answer.body);
    relay.change(|flow| {
        flow.mute_after = None;
        flow.muted = false;
    });
    timeout(BOUND, async {
        loop {
            let page = h.get(&session, "/activity").await;
            let (_, card) = page
                .body
                .split_once(r#"aria-labelledby="queue-alpha""#)
                .expect("alpha has a card");
            let card = card.split("</section>").next().unwrap();
            if card.contains("<dt>Waiting</dt>") && !page.body.contains(UNAPPLIED) {
                return;
            }
        }
    })
    .await
    .expect("timed out: the saved URL to be applied");
}

#[tokio::test]
async fn a_change_that_commits_after_the_router_gave_up_is_applied_once_it_is_committed() {
    let Some((h, database, _relay)) = start_through_a_relay().await else {
        return;
    };
    let session = h.log_in().await;
    connect(&database)
        .await
        .batch_execute(
            "CREATE FUNCTION slow_commit() RETURNS trigger LANGUAGE plpgsql
                 AS $$ BEGIN PERFORM pg_sleep(12); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER slow_commit AFTER UPDATE ON bots
                 DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION slow_commit()",
        )
        .await
        .unwrap();

    let answer = h.post(&session, "/bots/alpha/token", &[]).await;

    assert!(answer.body.contains(UNKNOWN), "{}", answer.body);
    let waiting = h.get(&session, "/activity").await;
    assert!(waiting.body.contains(UNAPPLIED), "{}", waiting.body);
    timeout(3 * BOUND, async {
        while h.get(&session, "/activity").await.body.contains(UNAPPLIED) {}
    })
    .await
    .expect("timed out: the change to be applied");
    assert_eq!(h.send_as("alpha-token").await, StatusCode::UNAUTHORIZED);
}
