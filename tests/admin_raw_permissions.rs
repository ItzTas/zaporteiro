#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/admin_seed.rs"]
mod admin_seed;
#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/unescape.rs"]
mod unescape;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use serde_json::json;
use zaporteiro::model::{AccountId, BotId, ChatId, ProviderKind};
use zaporteiro::rules::{ChatMatcher, RawOperation, RawPermission, SendGrant};

use admin_harness::{Answer, Harness};
use admin_seed::{account, bot};
use log_capture::logged;
use unescape::unescaped;

const PERSON: &str = "5500000000000@s.whatsapp.net";
const EDIT: &str = "/accounts/main/grants/alpha";
const RAW: &str = "/accounts/main/grants/alpha/raw";
const SEND_TEXT: &str = "POST /chat/send/text";
const CONTACTS: &str = "GET /user/contacts";
const GROUP_LIST: &str = "GET /group/list";
const WARNING: &str = "This bot may read the whole address book of this account with \
                       GET /user/contacts.";

impl Harness {
    async fn calls_send_text(&self) -> StatusCode {
        let body = json!({"Phone": PERSON, "Body": "ping"});
        let request = Request::post("/v1/accounts/main/raw/chat/send/text")
            .header(AUTHORIZATION, "Bearer alpha-token")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.send(request).await.status
    }

    async fn permitted(&self) -> Vec<String> {
        let mut permitted: Vec<String> = self
            .store
            .raw_permissions()
            .await
            .unwrap()
            .into_iter()
            .flat_map(|permission| {
                let owner = format!("{} {}", permission.bot.0, permission.account.0);
                permission
                    .operations
                    .into_iter()
                    .map(move |operation| format!("{owner} {}", operation.0))
            })
            .collect();
        permitted.sort();
        permitted
    }

    async fn permit(&self, bot: &str, account: &str, operations: &[&str]) {
        let permission = RawPermission {
            bot: BotId(bot.to_owned()),
            account: AccountId(account.to_owned()),
            operations: operations
                .iter()
                .map(|name| RawOperation((*name).to_owned()))
                .collect(),
        };
        self.store.set_raw_permission(&permission).await.unwrap();
        self.reload().await;
    }
}

fn operations<'a>(names: &[&'a str]) -> Vec<(&'a str, &'a str)> {
    names.iter().map(|name| ("operation", *name)).collect()
}

fn value(operation: &str) -> String {
    format!(r#"value="{operation}""#)
}

fn checkbox(answer: &Answer, operation: &str) -> String {
    let value = value(operation);
    answer
        .body
        .split('<')
        .find(|tag| tag.starts_with("input ") && tag.contains(&value))
        .unwrap_or_else(|| panic!("{operation} has a checkbox: {}", answer.body))
        .to_owned()
}

#[tokio::test]
async fn raw_permissions_are_edited_per_bot() {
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
    h.store
        .insert_grant(&SendGrant {
            bot: bot().id,
            account: AccountId("main".to_owned()),
            matcher: ChatMatcher::Chat(ChatId(PERSON.to_owned())),
        })
        .await
        .unwrap();
    h.permit("alpha", "second", &[CONTACTS]).await;
    h.permit("beta", "main", &[GROUP_LIST]).await;
    let others = h.permitted().await;
    let kept = h.stored().await;
    assert_eq!(h.calls_send_text().await, StatusCode::FORBIDDEN);

    let saved = h
        .post(&session, RAW, &operations(&[SEND_TEXT, GROUP_LIST]))
        .await;

    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert_eq!(saved.header("hx-reswap"), "outerHTML show:top");
    assert!(
        saved.body.contains("Raw operations saved."),
        "{}",
        saved.body
    );
    assert!(!saved.body.contains(r#"id="grant-form""#), "{}", saved.body);
    for operation in [SEND_TEXT, GROUP_LIST] {
        assert!(checkbox(&saved, operation).contains("checked"));
    }
    assert!(!checkbox(&saved, CONTACTS).contains("checked"));
    assert_eq!(h.calls_send_text().await, StatusCode::OK);
    let mine = [
        format!("alpha main {GROUP_LIST}"),
        format!("alpha main {SEND_TEXT}"),
    ];
    let mut all = [&others[..], &mine[..]].concat();
    all.sort();
    assert_eq!(h.permitted().await, all);
    let list = h.get(&session, "/grants").await;
    assert!(list.body.contains("Raw operations: 2"), "{}", list.body);

    let cleared = h.post(&session, RAW, &[]).await;

    assert_eq!(cleared.status, StatusCode::OK, "{}", cleared.body);
    assert_eq!(h.calls_send_text().await, StatusCode::FORBIDDEN);
    assert_eq!(h.permitted().await, others);
    assert_eq!(h.stored().await, kept);
    let logs = logged();
    for part in ["raw permissions saved", "operations=2", "operations=0"] {
        assert!(logs.contains(part), "{part}: {logs}");
    }
}

#[tokio::test]
async fn operations_are_grouped_by_what_limits_them() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let page = h.get(&session, EDIT).await;

    let (_, groups) = page
        .body
        .split_once("Only for chats granted above")
        .expect("the operations limited by grants have their group");
    let (limited, open) = groups
        .split_once("Whole account, no grant needed")
        .expect("the operations open to the whole account have their group");
    for operation in [SEND_TEXT, "GET /group/info", GROUP_LIST] {
        assert!(limited.contains(&value(operation)), "{operation}");
    }
    for operation in [
        "POST /user/info",
        "GET /session/status",
        "GET /user/lid/{jid}",
        CONTACTS,
    ] {
        assert!(open.contains(&value(operation)), "{operation}");
    }
    assert!(limited.find(&value(SEND_TEXT)) < limited.find(&value(GROUP_LIST)));
    assert!(!page.body.contains(WARNING), "{}", page.body);
}

#[tokio::test]
async fn contacts_permission_shows_a_warning() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let saved = h.post(&session, RAW, &operations(&[CONTACTS])).await;
    let page = h.get(&session, EDIT).await;
    let list = h.get(&session, "/grants").await;

    for answer in [&saved, &page, &list] {
        assert!(unescaped(&answer.body).contains(WARNING), "{}", answer.body);
    }
}

#[tokio::test]
async fn unknown_raw_operation_is_422() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.permit("alpha", "main", &[GROUP_LIST]).await;
    let before = h.permitted().await;

    let answer = h
        .post(
            &session,
            RAW,
            &operations(&[SEND_TEXT, "POST /admin/users"]),
        )
        .await;

    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        answer.header("hx-reswap"),
        "outerHTML show:#raw-rejected:top"
    );
    assert!(
        answer.body.contains(r#"id="raw-rejected""#),
        "{}",
        answer.body
    );
    assert!(checkbox(&answer, SEND_TEXT).contains("checked"));
    let fieldset = answer
        .body
        .split('<')
        .find(|tag| tag.starts_with(r#"fieldset id="raw-operation""#))
        .expect("the operations are one group");
    assert!(
        fieldset.contains(r#"aria-describedby="raw-operation-error""#),
        "{fieldset}"
    );
    let message = r#"<p class="error" id="raw-operation-error">One of the operations is no longer available and was taken off the form. Check the list and save again."#;
    let body = unescaped(&answer.body);
    assert!(body.contains(message), "{body}");
    assert!(!answer.body.contains("/admin/users"), "{}", answer.body);
    assert_eq!(h.permitted().await, before);
}

#[tokio::test]
async fn an_operation_the_provider_no_longer_has_is_dropped() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.permit("alpha", "main", &[GROUP_LIST, "POST /gone"]).await;

    let list = h.get(&session, "/grants").await;
    let page = h.get(&session, EDIT).await;

    assert!(list.body.contains("Raw operations: 1"), "{}", list.body);
    assert!(!page.body.contains("/gone"), "{}", page.body);

    h.post(&session, RAW, &operations(&[GROUP_LIST])).await;

    assert_eq!(h.permitted().await, [format!("alpha main {GROUP_LIST}")]);
}

#[tokio::test]
async fn a_rejected_save_warns_of_what_is_stored() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let typed = operations(&[CONTACTS, "POST /admin/users"]);

    let nothing_stored = h.post(&session, RAW, &typed).await;
    h.permit("alpha", "main", &[CONTACTS]).await;
    let unchecked = h
        .post(&session, RAW, &operations(&["POST /admin/users"]))
        .await;

    assert!(checkbox(&nothing_stored, CONTACTS).contains("checked"));
    let body = unescaped(&nothing_stored.body);
    assert!(!body.contains(WARNING), "{body}");
    assert!(!checkbox(&unchecked, CONTACTS).contains("checked"));
    let body = unescaped(&unchecked.body);
    assert!(body.contains(WARNING), "{body}");
}

#[tokio::test]
async fn an_account_whose_gateway_has_no_raw_operations_says_so() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let mut gowa = account("http://example.invalid/".parse().unwrap());
    gowa.provider = ProviderKind::Gowa;
    h.store.upsert_account(&gowa).await.unwrap();
    h.reload().await;

    let page = h.get(&session, "/accounts/main/grants/alpha").await;

    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let said = "The gateway of this account has no raw operations.";
    assert!(page.body.contains(said), "{}", page.body);
    assert!(!page.body.contains(r#"id="raw-form""#), "{}", page.body);
}
