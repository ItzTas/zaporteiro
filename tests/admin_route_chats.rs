#[path = "support/admin_disabling.rs"]
mod admin_disabling;
#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/admin_rejections.rs"]
mod admin_rejections;
#[path = "support/admin_seed.rs"]
mod admin_seed;
#[path = "support/db.rs"]
mod db;
#[path = "support/fake_provider.rs"]
mod fake_provider;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/form_reader.rs"]
mod form_reader;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/movable_clock.rs"]
mod movable_clock;
#[path = "support/route_harness.rs"]
mod route_harness;
#[path = "support/route_submission.rs"]
mod route_submission;
#[path = "support/unescape.rs"]
mod unescape;

use axum::http::StatusCode;
use jiff::SignedDuration;
use serde_json::{Value, json};
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{AccountId, ChatId};

use admin_disabling::assert_writers_disable_themselves;
use admin_harness::Harness;
use admin_rejections::assert_scrolls_to_the_rejection;
use admin_seed::bot;
use fake_provider::Provider;
use log_capture::logged;
use movable_clock::movable_clock;
use route_harness::{CREATE, Fields, GROUP, assert_error, chat, group_route, route_of};
use route_submission::{borrowed, submitted, values};
use unescape::unescaped;

const OTHER_GROUP: &str = "120363000000000000@g.us";
const PERSON: &str = "5500000000000@s.whatsapp.net";
const LID: &str = "100000000000000@lid";
const NEW: &str = "/accounts/main/routes/new";

fn chat_route<'a>(more: &[(&'a str, &'a str)]) -> Fields<'a> {
    let mut fields = route_of("chat", &[("kind", "message")]);
    fields.extend_from_slice(more);
    fields
}

fn ids(raw: &[&str]) -> Vec<ChatId> {
    raw.iter().map(|id| ChatId((*id).to_owned())).collect()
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
async fn the_person_of_a_chat_who_is_also_allowed_shows_one_notice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let fields = chat_route(&[("chat_typed", PERSON), ("sender_allow", PERSON)]);
    let path = h.create(&session, &fields).await;
    let page = h.get(&session, &path).await;
    let list = h.get(&session, "/").await;

    for body in [&page.body, &list.body] {
        let body = unescaped(body);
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
    let (clock, advance) = movable_clock();
    let Some(h) = Harness::with_clock(clock).await else {
        return;
    };
    let session = h.log_in().await;
    let groups = [(GROUP, "Family <b>&</b>"), (OTHER_GROUP, "Family <b>&</b>")];
    let mut calls = h.provider(Provider::with_groups(&groups)).await;
    let picker = "/accounts/main/chats?prefix=route";
    let empty = h.get(&session, NEW).await;
    assert!(empty.body.contains(&format!(r#"hx-get="{picker}""#)));
    assert!(empty.body.contains(r#"hx-swap="beforeend""#));
    assert!(calls.to("/api/group/list").is_empty());
    for unknown in ["", "?prefix=%22%3E%3Cb%3E"] {
        let path = format!("/accounts/main/chats{unknown}");
        let refused = h.get(&session, &path).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(!refused.body.contains("<b>"), "{}", refused.body);
    }
    assert!(calls.to("/api/group/list").is_empty());

    let first = h.get(&session, picker).await;

    for id in [GROUP, OTHER_GROUP] {
        let option = format!(r#"<option value="{id}">Family &#60;b&#62;&#38;&#60;/b&#62; ({id})"#);
        assert!(first.body.contains(&option), "{}", first.body);
    }
    assert_eq!(calls.to("/api/group/list").len(), 1);
    let chosen = h.get(&session, &format!("{picker}&chat={GROUP}")).await;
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

    advance(SignedDuration::from_secs(299));
    h.get(&session, picker).await;
    assert!(calls.to("/api/group/list").is_empty());
    advance(SignedDuration::from_secs(1));
    h.get(&session, picker).await;
    assert_eq!(calls.to("/api/group/list").len(), 1);

    let base_url = h.store.accounts().await.unwrap()[0].base_url.to_string();
    let account = [
        ("provider", "wuzapi"),
        ("base_url", base_url.as_str()),
        ("enabled", "on"),
    ];
    h.post(&session, "/accounts/main", &account).await;
    h.get(&session, picker).await;
    assert_eq!(calls.to("/api/group/list").len(), 1);
}

#[tokio::test]
async fn group_names_lose_control_and_direction_characters_and_repeats_are_marked() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.create(&session, &group_route(&[])).await;
    let [copy, emoji, unnamed] = [
        OTHER_GROUP,
        "120363000000000002@g.us",
        "120363000000000003@g.us",
    ];
    let kept = "Caf\u{e9} \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    let marks = "\u{61c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}";
    let isolates = "\u{2066}\u{2067}\u{2068}\u{2069}";
    let dressed = format!("Fam{marks}ily");
    let controlled = format!("\u{0}\n\u{7f}\u{85}{isolates}Family");
    let groups = [
        (GROUP, dressed.as_str()),
        (copy, controlled.as_str()),
        (emoji, kept),
        (unnamed, "\u{202e}\n"),
    ];
    let _calls = h.provider(Provider::with_groups(&groups)).await;

    let picker = h.get(&session, "/accounts/main/chats?prefix=route").await;
    let list = h.get(&session, "/accounts/main/routes").await;

    let labels = [
        (
            GROUP,
            format!("Family ({GROUP}), another group has this name"),
        ),
        (
            copy,
            format!("Family ({copy}), another group has this name"),
        ),
        (emoji, format!("{kept} ({emoji})")),
        (unnamed, unnamed.to_owned()),
    ];
    for (id, label) in labels {
        let option = format!(r#"<option value="{id}">{label}</option>"#);
        assert!(picker.body.contains(&option), "{option}: {}", picker.body);
    }
    assert!(list.body.contains("Family"), "{}", list.body);
    assert!(!list.body.contains(&dressed), "{}", list.body);
}

#[tokio::test]
async fn chat_picker_survives_a_provider_failure() {
    let (clock, advance) = movable_clock();
    let Some(h) = Harness::with_clock(clock).await else {
        return;
    };
    let session = h.log_in().await;
    let path = h.create(&session, &group_route(&[])).await;
    let mut calls = h.provider(Provider::down()).await;
    let selected = format!(r#"value="{GROUP}" selected>{GROUP}"#);

    let loading = h.get(&session, &path).await;
    let picker = h
        .get(
            &session,
            &format!("/accounts/main/chats?prefix=route&chat={GROUP}"),
        )
        .await;

    assert!(loading.body.contains(&selected), "{}", loading.body);
    assert_eq!(picker.status, StatusCode::OK);
    assert!(!picker.body.contains("selected"), "{}", picker.body);
    assert!(
        picker
            .body
            .contains(r#"role="alert">The group names could not be loaded"#)
    );
    assert!(!picker.body.contains("hx-get"), "{}", picker.body);
    let failed = h.get(&session, &path).await;
    assert!(failed.body.contains(&selected), "{}", failed.body);
    assert!(
        failed
            .body
            .contains(r#"role="alert">The group names could not be loaded"#)
    );
    assert!(!failed.body.contains("/accounts/main/chats"));
    let answer = h
        .post(&session, &path, &borrowed(&submitted(&failed.body)))
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(h.only_route().await.matcher, chat(GROUP));
    assert_eq!(calls.to("/api/group/list").len(), 1);

    advance(SignedDuration::from_secs(29));
    h.get(&session, "/accounts/main/chats?prefix=route").await;
    assert!(calls.to("/api/group/list").is_empty());
    advance(SignedDuration::from_secs(1));
    h.get(&session, "/accounts/main/chats?prefix=route").await;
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
        r##"hx-select="#routes-main_list""##,
        r##"hx-target="#routes-main_list""##,
        r#"<div id="routes-main_list">"#,
        r#"hx-sync="closest section:abort""#,
        r#"hx-sync="closest section:drop""#,
        r##"hx-disabled-elt="#routes-main button""##,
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
    assert!(
        loaded
            .body
            .contains(r#"role="alert">The group names could not be loaded"#)
    );
    assert!(!loaded.body.contains("hx-get"), "{}", loaded.body);
}
