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
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/unescape.rs"]
mod unescape;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE};
use axum::http::{Method, Request, StatusCode};
use jiff::Timestamp;
use serde_json::json;
use zaporteiro::crypto::hash_token;
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{AccountId, BotId, ChatId};
use zaporteiro::rules::{ChatMatcher, RawOperation, RawPermission, SendGrant};

use admin_disabling::assert_writers_disable_themselves;
use admin_harness::{Answer, Harness, Session, request};
use admin_rejections::assert_scrolls_to_the_rejection;
use admin_seed::{account, bot};
use fake_provider::Provider;
use log_capture::logged;
use unescape::unescaped;

const GROUP: &str = "120363000000000000@g.us";
const OTHER_GROUP: &str = "120363000000000001@g.us";
const PERSON: &str = "5500000000000@s.whatsapp.net";
const LID: &str = "100000000000000@lid";
const EDIT: &str = "/accounts/main/grants/alpha";
const REMOVE: &str = "/accounts/main/grants/alpha/remove";
const LIST: &str = "/accounts/main/grants/alpha/list";

type Fields<'a> = &'a [(&'a str, &'a str)];

impl Harness {
    async fn sends_to(&self, chat: &str) -> StatusCode {
        let command = json!({"sendText": {"chat": {"id": chat}, "text": "ping"}});
        let request = Request::post("/v1/accounts/main/commands")
            .header(AUTHORIZATION, "Bearer alpha-token")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(command.to_string()))
            .unwrap();
        self.send(request).await.status
    }

    async fn granted(&self) -> Vec<ChatMatcher> {
        let grants = self.store.grants().await.unwrap();
        let mut matchers: Vec<ChatMatcher> =
            grants.into_iter().map(|grant| grant.matcher).collect();
        matchers.sort_by_key(|matcher| format!("{matcher:?}"));
        matchers
    }

    async fn grant(&self, session: &Session, fields: &[(&str, &str)]) -> Answer {
        let answer = self.post(session, EDIT, fields).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer
    }
}

fn chat(id: &str) -> ChatMatcher {
    ChatMatcher::Chat(ChatId(id.to_owned()))
}

fn group(id: &str) -> [(&str, &str); 2] {
    [("matcher", "chat"), ("chat", id)]
}

fn typed(text: &str) -> [(&str, &str); 2] {
    [("matcher", "chat"), ("chat_typed", text)]
}

fn assert_says(answer: &Answer, text: &str) {
    assert!(
        unescaped(&answer.body).contains(text),
        "{text}: {}",
        answer.body
    );
}

fn assert_ids_are_unambiguous(page: &Answer, path: &str) {
    let quoted = |part: &str| part.split('"').next().unwrap().to_owned();
    let ids: Vec<String> = page.body.split(r#" id=""#).skip(1).map(quoted).collect();
    let unique: BTreeSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "{path}: {ids:?}");
    let targets: Vec<&str> = page.body.split(r##"hx-target="#"##).skip(1).collect();
    assert!(!targets.is_empty(), "{path}");
    for target in targets.into_iter().map(quoted) {
        assert!(ids.contains(&target), "{path}: {target}: {ids:?}");
    }
}

fn assert_error(answer: &Answer, field: &str, message: &str) {
    let error = format!("grant-{field}-error");
    let id = format!(r#" id="grant-{field}""#);
    let tag = answer
        .body
        .split('<')
        .find(|tag| tag.contains(&id))
        .unwrap_or_else(|| panic!("there is a {field} field: {}", answer.body));
    assert!(
        tag.contains(&format!(r#"aria-describedby="{error}""#)),
        "{field}: {tag}"
    );
    assert_says(
        answer,
        &format!(r#"<p class="error" id="{error}">{message}"#),
    );
}

#[tokio::test]
async fn granting_a_chat_applies_immediately() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    assert_eq!(h.sends_to(GROUP).await, StatusCode::FORBIDDEN);

    let added = h.grant(&session, &group(GROUP)).await;

    assert_says(&added, "Grant added.");
    assert_eq!(added.header("hx-reswap"), "outerHTML show:top");
    assert!(
        added.body.contains(r#"<code id="grant-1-id">"#),
        "{}",
        added.body
    );
    assert!(!added.body.contains("selected"), "{}", added.body);
    assert!(!added.body.contains("<!DOCTYPE html>"));
    assert_eq!(h.sends_to(GROUP).await, StatusCode::OK);
    assert_eq!(h.sends_to(OTHER_GROUP).await, StatusCode::FORBIDDEN);

    let fields = [("matcher", "chat"), ("chat_id", GROUP)];
    let removed = h.post(&session, REMOVE, &fields).await;

    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    assert_says(&removed, "Grant removed.");
    assert_eq!(h.sends_to(GROUP).await, StatusCode::FORBIDDEN);
    let logs = logged();
    for action in ["send grant added", "send grant removed"] {
        assert!(logs.contains(action), "{logs}");
    }
    assert!(!logs.contains("120363"), "{logs}");
}

#[tokio::test]
async fn granting_a_typed_number_uses_the_id_whatsapp_uses() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let users = [("+5500900000000", true, "550000000000:3@s.whatsapp.net")];
    let mut calls = h.provider(Provider::with_users(&users)).await;

    let added = h.grant(&session, &typed("+55 (00) 90000-0000")).await;

    assert_eq!(calls.to("/api/user/check").len(), 1);
    assert_eq!(h.granted().await, [chat("550000000000@s.whatsapp.net")]);
    assert!(
        !added.body.contains("could not be checked"),
        "{}",
        added.body
    );
    assert!(!logged().contains("5500"), "{}", logged());
}

#[tokio::test]
async fn a_number_that_could_not_be_checked_says_what_to_do() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let _calls = h.provider(Provider::down()).await;

    let added = h.grant(&session, &typed("+55 00 00000-0000")).await;

    assert_says(
        &added,
        "+5500000000000 could not be checked with WhatsApp, so this grant may not match that \
         person. Remove the grant and add the number again later.",
    );
    assert_eq!(h.granted().await, [chat(PERSON)]);
    assert!(!logged().contains("5500"), "{}", logged());
}

#[tokio::test]
async fn invalid_grant_forms_are_422_and_change_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let _calls = h
        .provider(Provider::with_users(&[("+5500000000001", false, "")]))
        .await;
    let before = h.stored().await;
    let both = [("matcher", "chat"), ("chat", GROUP), ("chat_typed", PERSON)];
    let cases: [(Fields, &str, &str); 6] = [
        (&[], "matcher", "Choose which chats from the list."),
        (
            &[("matcher", "everything")],
            "matcher",
            "Choose which chats from the list.",
        ),
        (
            &[("matcher", "chat")],
            "chat_typed",
            "Choose a group, or type",
        ),
        (
            &both,
            "chat_typed",
            "Choose a group or type a chat, not both.",
        ),
        (
            &[("matcher", "chat"), ("chat", "status@broadcast")],
            "chat",
            "Choose a group from the list.",
        ),
        (
            &[("matcher", "chat"), ("chat_typed", "+55 00 00000-0001")],
            "chat_typed",
            "+5500000000001 is not on WhatsApp.",
        ),
    ];

    for (fields, field, message) in cases {
        let answer = h.post(&session, EDIT, fields).await;

        assert_scrolls_to_the_rejection(&answer, EDIT, "grant");
        assert_error(&answer, field, message);
    }
    assert!(h.granted().await.is_empty());
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn a_grant_for_account_events_is_refused() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let page = h.get(&session, EDIT).await;
    assert!(!page.body.contains(r#"value="account""#), "{}", page.body);

    let fields = [("matcher", "account"), ("chat_id", "")];

    let added = h.post(&session, EDIT, &fields).await;
    let removed = h.post(&session, REMOVE, &fields).await;

    assert_scrolls_to_the_rejection(&added, EDIT, "grant");
    assert_error(&added, "matcher", "Choose which chats from the list.");
    assert_eq!(removed.status, StatusCode::BAD_REQUEST, "{}", removed.body);
    assert_says(&removed, "Unknown grant. Reload the page.");
    assert_eq!(removed.header("hx-reswap"), "");
    assert!(!removed.body.contains("<section"), "{}", removed.body);
    assert!(h.granted().await.is_empty());
}

#[tokio::test]
async fn granting_twice_changes_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.grant(&session, &group(GROUP)).await;

    let again = h.grant(&session, &group(GROUP)).await;

    assert_says(&again, "That grant already exists.");
    assert!(!again.body.contains("Grant added."), "{}", again.body);
    assert_eq!(h.granted().await, [chat(GROUP)]);
    assert_eq!(logged().matches("send grant added").count(), 1);
}

#[tokio::test]
async fn adding_a_stored_grant_again_puts_it_in_force() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.store
        .insert_grant(&SendGrant {
            bot: bot().id,
            account: AccountId("main".to_owned()),
            matcher: chat(GROUP),
        })
        .await
        .unwrap();
    assert_eq!(h.sends_to(GROUP).await, StatusCode::FORBIDDEN);

    let again = h.grant(&session, &group(GROUP)).await;

    assert_says(&again, "That grant already exists.");
    assert_eq!(h.sends_to(GROUP).await, StatusCode::OK);
}

#[tokio::test]
async fn removing_a_grant_that_is_gone_succeeds() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.grant(&session, &typed(PERSON)).await;
    h.grant(&session, &typed(LID)).await;
    let fields = [("matcher", "chat"), ("chat_id", PERSON)];

    for _ in 0..2 {
        let answer = h.post(&session, REMOVE, &fields).await;

        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_says(&answer, "Grant removed.");
        assert_eq!(h.granted().await, [chat(LID)]);
    }
}

#[tokio::test]
async fn all_groups_grant_shows_warning() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let groups = "This bot may send to every group of this account, including groups it joins \
                  later.";
    let direct = "This bot may send to any person on WhatsApp, including people this account \
                  has never talked to.";
    assert!(!h.get(&session, "/grants").await.body.contains("may send"));

    h.grant(&session, &[("matcher", "all_groups")]).await;
    let added = h.grant(&session, &[("matcher", "all_direct")]).await;
    let list = h.get(&session, "/grants").await;
    let page = h.get(&session, EDIT).await;

    for answer in [&added, &list, &page] {
        assert_says(answer, groups);
        assert_says(answer, direct);
    }
    assert_eq!(h.sends_to(OTHER_GROUP).await, StatusCode::OK);
}

#[tokio::test]
async fn the_pages_say_what_a_granted_group_allows() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let allowed = "read the group's details and add, remove, promote or demote members.";

    let outside = "look up any person, get the picture of any person or group and download media";

    for path in ["/grants", EDIT] {
        let page = h.get(&session, path).await;
        assert_says(&page, allowed);
        assert_says(&page, outside);
    }
}

#[tokio::test]
async fn a_grant_for_a_person_without_a_known_lid_shows_a_notice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let notice = "The router does not know the LID of +5500000000000 yet, so it refuses what \
                  the bot sends to that person under the LID.";

    let added = h.grant(&session, &typed(PERSON)).await;
    let list = h.get(&session, "/grants").await;

    for answer in [&added, &list] {
        assert_says(answer, notice);
    }
    assert_eq!(h.sends_to(LID).await, StatusCode::FORBIDDEN);

    h.grant(&session, &[("matcher", "all_direct")]).await;

    assert_eq!(h.sends_to(LID).await, StatusCode::OK);
    for path in ["/grants", EDIT] {
        let page = h.get(&session, path).await;
        assert!(!page.body.contains("does not know"), "{}", page.body);
    }

    let fields = [("matcher", "all_direct"), ("chat_id", "")];
    h.post(&session, REMOVE, &fields).await;
    let pair = LidPhone::new(LID, PERSON).unwrap();
    h.store
        .save_lid_phone(&AccountId("main".to_owned()), &pair)
        .await
        .unwrap();
    h.reload().await;
    let known = h.get(&session, EDIT).await;

    assert!(!known.body.contains("does not know"), "{}", known.body);
    assert_says(&known, "+5500000000000");
}

#[tokio::test]
async fn a_grant_for_a_lid_without_a_known_number_shows_a_notice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let added = h.grant(&session, &typed(LID)).await;

    assert_says(
        &added,
        &format!(
            "The router does not know the phone number of {LID} yet, so it refuses what the bot \
             sends to that person under the number."
        ),
    );
}

#[tokio::test]
async fn grants_page_lists_every_bot_of_every_account() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut second = account("http://example.invalid/api/".parse().unwrap());
    second.id = AccountId("second".to_owned());
    second.enabled = false;
    h.store.upsert_account(&second).await.unwrap();
    let mut beta = bot();
    beta.id.0 = "beta".to_owned();
    beta.name = "Beta bot".to_owned();
    beta.token_hash = [1; 32];
    beta.enabled = false;
    h.store.upsert_bot(&beta).await.unwrap();
    h.reload().await;

    let page = h.get(&session, "/grants").await;

    assert_eq!(page.status, StatusCode::OK);
    for name in ["main", "second"] {
        assert!(
            page.body.contains(&format!(r#"id="grants-{name}""#)),
            "{}",
            page.body
        );
        for id in ["alpha", "beta"] {
            let link = format!(r#"href="/accounts/{name}/grants/{id}""#);
            assert!(page.body.contains(&link), "{link}: {}", page.body);
        }
    }
    let body = unescaped(&page.body);
    for (text, times) in [
        ("Alpha bot", 2),
        ("Beta bot (disabled)", 2),
        (
            "No grants, so this bot can send nowhere on this account.",
            4,
        ),
        (
            "This bot is disabled, so it can't send or call anything.",
            2,
        ),
        (
            "This account is disabled, so no bot can send or call anything on it.",
            1,
        ),
    ] {
        assert_eq!(body.matches(text).count(), times, "{text}: {body}");
    }
    assert!(body.contains(r#"<a href="/grants">Grants</a>"#), "{body}");
}

#[tokio::test]
async fn grants_page_shows_group_names() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.grant(&session, &group(GROUP)).await;
    let mut calls = h
        .provider(Provider::with_groups(&[(GROUP, "Family <b>")]))
        .await;
    let section = r#"hx-get="/accounts/main/grants""#;
    let list = format!(r#"hx-get="{LIST}""#);

    let page = h.get(&session, "/grants").await;
    let edit = h.get(&session, EDIT).await;

    assert!(page.body.contains(section), "{}", page.body);
    assert!(edit.body.contains(&list), "{}", edit.body);
    for body in [&page.body, &edit.body] {
        assert!(body.contains(GROUP), "{body}");
        assert!(!body.contains("Family"), "{body}");
    }
    assert!(calls.to("/api/group/list").is_empty());

    let loaded = h.get(&session, "/accounts/main/grants").await;
    let listed = h.get(&session, LIST).await;
    let cached = h.get(&session, EDIT).await;

    for answer in [&loaded, &listed, &cached] {
        assert!(
            answer.body.contains("Family &#60;b&#62;"),
            "{}",
            answer.body
        );
        assert!(answer.body.contains(GROUP));
        assert!(!answer.body.contains("<!DOCTYPE html>") || answer.body.contains(EDIT));
    }
    assert!(!loaded.body.contains(section), "{}", loaded.body);
    assert!(!listed.body.contains(&list), "{}", listed.body);
    assert!(
        !listed.body.contains(r#"id="grant-form""#),
        "{}",
        listed.body
    );
    assert_eq!(calls.to("/api/group/list").len(), 1);
    assert_writers_disable_themselves(&cached, EDIT);
    let picker = edit
        .body
        .split('<')
        .find(|tag| tag.contains(r#"id="grant-chat-names""#))
        .expect("the group picker loads the names");
    assert!(picker.contains(r#"hx-sync="this""#), "{picker}");
}

#[tokio::test]
async fn grants_of_a_missing_bot_or_account_are_404() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let fields = group(GROUP);

    for path in ["/accounts/ghost/grants", "/accounts/ghost/grants/alpha"] {
        assert_eq!(h.get(&session, path).await.status, StatusCode::NOT_FOUND);
    }
    for base in [
        "/accounts/ghost/grants/alpha",
        "/accounts/main/grants/ghost",
    ] {
        for path in [base.to_owned(), format!("{base}/list")] {
            let answer = h.get(&session, &path).await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        }
        for path in [
            base.to_owned(),
            format!("{base}/remove"),
            format!("{base}/raw"),
        ] {
            let answer = h.post(&session, &path, &fields).await;
            assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        }
    }
    assert!(h.granted().await.is_empty());
}

#[tokio::test]
async fn a_bot_or_account_deleted_while_the_provider_is_asked_is_404() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let fields = typed("+55 00 00000-0000");

    for delete in ["/bots/alpha/delete", "/accounts/main/delete"] {
        let (provider, release) =
            Provider::with_users(&[("+5500000000000", true, PERSON)]).holding("/api/user/check");
        let mut calls = h.provider(provider).await;

        let (answer, ()) = tokio::join!(h.post(&session, EDIT, &fields), async {
            calls.next().await;
            h.post(&session, delete, &[]).await;
            release.add_permits(1);
        });

        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{delete}");
        assert!(h.granted().await.is_empty());
        h.store.upsert_bot(&bot()).await.unwrap();
    }
}

#[tokio::test]
async fn slugs_do_not_share_element_ids() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    for name in ["main-alpha", "main-list", "main-title"] {
        let mut other = account("http://example.invalid/api/".parse().unwrap());
        other.id = AccountId(name.to_owned());
        h.store.upsert_account(&other).await.unwrap();
    }
    let mut titled = bot();
    titled.id = BotId("title".to_owned());
    titled.token_hash = hash_token("title-token");
    h.store.upsert_bot(&titled).await.unwrap();
    h.reload().await;

    for account in ["main", "main-alpha", "main-list", "main-title"] {
        let account = AccountId(account.to_owned());
        let chat = ChatId("120363000000000000@g.us".to_owned());
        h.store
            .record_unmatched(&account, &chat, Timestamp::UNIX_EPOCH)
            .await
            .unwrap();
    }

    for path in ["/", "/grants", "/accounts", "/activity"] {
        assert_ids_are_unambiguous(&h.get(&session, path).await, path);
    }
    let activity = h.get(&session, "/activity").await;
    let loading = activity.body.matches(r#" class="hint loading"#).count();
    assert!(loading >= 4, "{}", activity.body);
}

#[tokio::test]
async fn what_one_bot_may_do_on_an_account_stays_apart_from_the_others() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut second = account("http://example.invalid/api/".parse().unwrap());
    second.id = AccountId("second".to_owned());
    h.store.upsert_account(&second).await.unwrap();
    let mut beta = bot();
    beta.id.0 = "beta".to_owned();
    beta.token_hash = [1; 32];
    h.store.upsert_bot(&beta).await.unwrap();
    let pairs: [(&str, &str, &[&str]); 3] = [
        ("main", "alpha", &["GET /user/contacts"]),
        ("main", "beta", &["GET /group/list", "POST /chat/send/text"]),
        (
            "second",
            "alpha",
            &[
                "GET /group/list",
                "GET /user/contacts",
                "POST /chat/send/text",
            ],
        ),
    ];
    for (account, bot, operations) in pairs {
        h.store
            .set_raw_permission(&RawPermission {
                bot: BotId(bot.to_owned()),
                account: AccountId(account.to_owned()),
                operations: operations
                    .iter()
                    .map(|name| RawOperation((*name).to_owned()))
                    .collect(),
            })
            .await
            .unwrap();
    }
    h.reload().await;
    for (account, bot, _) in pairs {
        let edit = format!("/accounts/{account}/grants/{bot}");
        let added = h.post(&session, &edit, &group(GROUP)).await;
        assert_says(&added, "Grant added.");
    }

    let fields = [("matcher", "chat"), ("chat_id", GROUP)];
    let removed = h.post(&session, REMOVE, &fields).await;

    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    let mut stored: Vec<String> = h
        .store
        .grants()
        .await
        .unwrap()
        .into_iter()
        .map(|grant| format!("{} {} {:?}", grant.account.0, grant.bot.0, grant.matcher))
        .collect();
    stored.sort();
    let kept = chat(GROUP);
    assert_eq!(
        stored,
        [
            format!("main beta {kept:?}"),
            format!("second alpha {kept:?}")
        ]
    );
    let list = h.get(&session, "/grants").await;
    for (account, bot, operations) in pairs {
        let granted = (account, bot) != ("main", "alpha");
        let id = format!(r#"aria-labelledby="grants-{account}_bot_{bot}""#);
        let article = list
            .body
            .split("<article ")
            .find(|article| article.contains(&id))
            .unwrap_or_else(|| panic!("there is an entry for {id}: {}", list.body));
        let article = article.split("</article>").next().unwrap();
        assert_eq!(article.contains(GROUP), granted, "{article}");
        let count = format!("Raw operations: {}</p>", operations.len());
        assert!(article.contains(&count), "{article}");

        let edit = format!("/accounts/{account}/grants/{bot}");
        let page = h.get(&session, &edit).await;
        let listed = format!(r#"name="chat_id" value="{GROUP}""#);
        assert_eq!(page.body.contains(&listed), granted, "{edit}");
        let mut checked: Vec<&str> = page
            .body
            .split('<')
            .filter(|tag| tag.contains(r#"name="operation""#) && tag.contains(" checked"))
            .map(|tag| tag.split(r#"value=""#).nth(1).unwrap())
            .map(|value| value.split('"').next().unwrap())
            .collect();
        checked.sort_unstable();
        assert_eq!(checked, operations, "{edit}");
    }
}

#[tokio::test]
async fn a_load_that_fails_answers_in_its_own_place() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let headers = [(COOKIE.as_str(), &*session.cookie), ("hx-request", "true")];

    for path in [
        "/accounts/ghost/grants",
        "/accounts/main/grants/ghost/list",
        "/accounts/ghost/routes",
        "/accounts/ghost/chats?prefix=grant",
        "/accounts/ghost/status",
    ] {
        let answer = h.send(request(Method::GET, path, &headers)).await;

        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(answer.header("hx-retarget"), "this", "{path}");
        assert_eq!(answer.header("hx-reswap"), "outerHTML", "{path}");
        assert!(answer.body.contains(r#" role="alert">"#), "{path}");
    }
    let page = h.get(&session, "/accounts/ghost/grants/alpha").await;
    let written = h
        .post(&session, "/accounts/ghost/grants/alpha", &group(GROUP))
        .await;
    for answer in [page, written] {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
        assert_eq!(answer.header("hx-retarget"), "");
    }
}

#[tokio::test]
async fn grants_keep_their_order_when_the_names_load() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    for fields in [typed(PERSON), typed(LID), group(GROUP), group(OTHER_GROUP)] {
        h.grant(&session, &fields).await;
    }
    h.grant(&session, &[("matcher", "all_direct")]).await;
    h.grant(&session, &[("matcher", "all_groups")]).await;
    let _calls = h
        .provider(Provider::with_groups(&[
            (GROUP, "Zulu"),
            (OTHER_GROUP, "Alpha"),
        ]))
        .await;
    let order = [
        ("all_groups", ""),
        ("all_direct", ""),
        ("chat", GROUP),
        ("chat", OTHER_GROUP),
        ("chat", LID),
        ("chat", PERSON),
    ]
    .map(|(matcher, chat)| {
        format!(
            r#"name="matcher" value="{matcher}">
      <input type="hidden" name="chat_id" value="{chat}">"#
        )
    });

    for path in [EDIT, LIST] {
        let page = h.get(&session, path).await;

        let found = order.each_ref().map(|item| {
            page.body
                .find(item)
                .unwrap_or_else(|| panic!("{item}: {}", page.body))
        });
        assert!(found.is_sorted(), "{path}: {found:?}");
    }
}

#[tokio::test]
async fn removing_a_grant_leaves_the_add_form_alone() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.grant(&session, &group(GROUP)).await;
    let page = h.get(&session, EDIT).await;

    let fields = [("matcher", "chat"), ("chat_id", GROUP)];
    let removed = h.post(&session, REMOVE, &fields).await;

    assert!(
        page.body.contains(r##"hx-target="#grant-shown""##),
        "{}",
        page.body
    );
    assert!(page.body.contains(r#"<div id="grant-shown">"#));
    assert_eq!(removed.header("hx-reswap"), "outerHTML show:top");
    let body = removed.body.trim_start();
    assert!(body.starts_with(r#"<div id="grant-shown">"#), "{body}");
    assert_says(&removed, "Grant removed.");
    assert_says(&removed, "No grants, so this bot can send nowhere");
    assert!(body.contains(&format!(r#"hx-get="{LIST}""#)), "{body}");
    assert!(!body.contains(r#"id="grant-form""#), "{body}");
}

#[tokio::test]
async fn a_loading_line_shows_only_while_it_loads() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    for path in [
        "/",
        "/accounts",
        "/accounts/main/routes/new",
        "/grants",
        EDIT,
    ] {
        let page = h.get(&session, path).await;

        let loading: Vec<&str> = page
            .body
            .split('<')
            .filter(|tag| tag.contains(r#"hx-trigger="load""#))
            .collect();
        assert!(!loading.is_empty(), "{path}: {}", page.body);
        for tag in loading {
            let classes = tag.split(r#"class=""#).nth(1).unwrap_or_default();
            let classes = classes.split('"').next().unwrap();
            let named = classes.split(' ').any(|class| class == "loading");
            assert!(named, "{path}: {tag}");
        }
        let failures = page
            .body
            .split_once(r#""code":"[45]..""#)
            .expect("the page says what htmx does with an error")
            .1
            .split('}')
            .next()
            .unwrap();
        assert!(
            failures.contains(r#""select":"unset""#),
            "{path}: {failures}"
        );
    }
    let css = h.get(&session, "/static/admin.css").await;
    assert!(
        css.body.contains(".loading:not(.htmx-request)"),
        "{}",
        css.body
    );
}
