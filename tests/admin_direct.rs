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
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/unescape.rs"]
mod unescape;

use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;
use zaporteiro::direct::DirectPermission;
use zaporteiro::model::{AccountId, BotId, ChatId};
use zaporteiro::store::direct::{Opening, SessionRequest};

use admin_disabling::assert_writers_disable_themselves;
use admin_harness::{Answer, Harness};
use admin_rejections::assert_scrolls_to_the_rejection;
use admin_seed::{account, bot};
use fake_wuzapi_server::FakeWuzApiServer;
use log_capture::logged;
use unescape::unescaped;

const GROUP: &str = "120363000000000000@g.us";
const OTHER_GROUP: &str = "120363000000000001@g.us";
const PLAYER: &str = "5500000000000@s.whatsapp.net";
const EDIT: &str = "/accounts/main/grants/alpha";
const DIRECT: &str = "/accounts/main/grants/alpha/direct";
const REMOVE: &str = "/accounts/main/grants/alpha/direct/remove";
const END: &str = "/accounts/main/grants/alpha/direct/end";

impl Harness {
    async fn permit(&self, bot: &str, account: &str, group: &str, minutes: u16) {
        let permission = DirectPermission {
            bot: BotId(bot.to_owned()),
            account: AccountId(account.to_owned()),
            group: ChatId(group.to_owned()),
            minutes,
        };
        self.store.set_direct_permission(&permission).await.unwrap();
        self.reload().await;
    }

    async fn open(&self, name: &str, at: Timestamp) {
        let request = SessionRequest {
            bot: bot().id,
            account: AccountId("main".to_owned()),
            name: name.to_owned(),
            group: ChatId(GROUP.to_owned()),
            people: vec![ChatId(PLAYER.to_owned())],
            wanted: None,
        };
        let opened = self.store.open_direct_session(&request, at).await.unwrap();
        assert!(matches!(opened, Opening::Open { .. }), "{opened:?}");
        self.reload().await;
    }

    async fn permitted(&self) -> Vec<String> {
        let permissions = self.store.direct_permissions().await.unwrap();
        permissions
            .into_iter()
            .map(|permission| {
                let DirectPermission {
                    bot,
                    account,
                    group,
                    minutes,
                } = permission;
                format!("{} {} {} {minutes}", bot.0, account.0, group.0)
            })
            .collect()
    }

    async fn sends_to_the_player(&self) -> StatusCode {
        let command = json!({"sendText": {"chat": {"id": PLAYER}, "text": "ping"}});
        let request = Request::post("/v1/accounts/main/commands")
            .header(AUTHORIZATION, "Bearer alpha-token")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(command.to_string()))
            .unwrap();
        self.send(request).await.status
    }
}

async fn start_at(now: Timestamp) -> Option<Harness> {
    Harness::with_clock(Arc::new(move || now)).await
}

fn assert_says(answer: &Answer, text: &str) {
    let body = unescaped(&answer.body);
    assert!(body.contains(text), "{text}: {body}");
}

fn assert_silent(answer: &Answer, text: &str) {
    let body = unescaped(&answer.body);
    assert!(!body.contains(text), "{text}: {body}");
}

fn assert_error(answer: &Answer, field: &str, message: &str) {
    assert_scrolls_to_the_rejection(answer, DIRECT, "direct");
    assert_says(
        answer,
        &format!(r#"<p class="error" id="direct-{field}-error">{message}</p>"#),
    );
}

#[tokio::test]
async fn a_group_is_allowed_and_its_limit_changed() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let empty = h.get(&session, EDIT).await;
    assert_says(&empty, "No groups, so this bot can't open private chats");
    assert_says(&empty, r#"name="minutes" value="120""#);

    let chosen = h
        .post(&session, DIRECT, &[("chat", GROUP), ("minutes", "90")])
        .await;
    let typed = [
        ("chat", ""),
        ("chat_typed", OTHER_GROUP),
        ("minutes", " 1440 "),
    ];
    let typed = h.post(&session, DIRECT, &typed).await;

    for answer in [&chosen, &typed] {
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_eq!(answer.header("hx-reswap"), "outerHTML show:top");
        assert_says(answer, "Group saved.");
        assert_says(answer, "Sessions of up to 90 min");
    }
    let saved = [
        format!("alpha main {GROUP} 90"),
        format!("alpha main {OTHER_GROUP} 1440"),
    ];
    assert_eq!(h.permitted().await, saved);

    h.post(&session, DIRECT, &[("chat", GROUP), ("minutes", "1")])
        .await;

    let changed = [format!("alpha main {GROUP} 1"), saved[1].clone()];
    assert_eq!(h.permitted().await, changed);
    let logs = logged();
    assert!(logs.contains("direct permission saved"), "{logs}");
}

#[tokio::test]
async fn invalid_forms_are_422_and_change_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let limit = "Enter a whole number of minutes, from 1 to 1440.";

    for minutes in ["", "0", "1441", "-5", "1.5", "70000", "two hours"] {
        let fields = [("chat", GROUP), ("minutes", minutes)];
        let answer = h.post(&session, DIRECT, &fields).await;
        assert_error(&answer, "minutes", limit);
        assert_silent(&answer, r#"id="direct-chat-error""#);
    }
    for (chosen, typed, field, message) in [
        ("", "", "chat", "Choose a group, or type its id."),
        (PLAYER, "", "chat", "Choose a group from the list."),
        (
            "",
            PLAYER,
            "chat_typed",
            "Type a complete group id, such as 120363000000000000@g.us.",
        ),
        (
            GROUP,
            OTHER_GROUP,
            "chat_typed",
            "Choose a group or type an id, not both.",
        ),
    ] {
        let fields = [("chat", chosen), ("chat_typed", typed), ("minutes", "0")];
        let answer = h.post(&session, DIRECT, &fields).await;
        assert_error(&answer, field, message);
        assert_error(&answer, "minutes", limit);
    }

    assert_eq!(h.permitted().await, [""; 0]);
}

#[tokio::test]
async fn an_open_session_is_shown_until_its_end() {
    let now = Timestamp::now();
    let Some(h) = start_at(now).await else {
        return;
    };
    let session = h.log_in().await;
    h.permit("alpha", "main", GROUP, 60).await;
    h.open("running", now - SignedDuration::from_mins(15)).await;
    h.open("over", now - SignedDuration::from_mins(60)).await;

    let page = h.get(&session, EDIT).await;

    assert_says(&page, ">running</h4>");
    assert_says(&page, "+5500000000000");
    assert_says(&page, "in 45 min, ");
    assert_silent(&page, "over</h4>");
    assert_writers_disable_themselves(&page, EDIT);
}

#[tokio::test]
async fn ending_a_session_closes_the_private_chat() {
    let now = Timestamp::now();
    let Some(h) = start_at(now).await else {
        return;
    };
    let session = h.log_in().await;
    h.permit("alpha", "main", GROUP, 60).await;
    h.open("game", now).await;
    assert_eq!(h.sends_to_the_player().await, StatusCode::OK);

    let ended = h.post(&session, END, &[("session", "game")]).await;

    assert_eq!(ended.status, StatusCode::OK, "{}", ended.body);
    assert_says(&ended, "Session ended.");
    assert_silent(&ended, "game</h4>");
    assert_silent(&ended, r#"id="direct-form""#);
    assert_eq!(h.sends_to_the_player().await, StatusCode::FORBIDDEN);
    assert_eq!(h.permitted().await, [format!("alpha main {GROUP} 60")]);
}

#[tokio::test]
async fn removing_a_group_ends_its_sessions() {
    let now = Timestamp::now();
    let Some(h) = start_at(now).await else {
        return;
    };
    let session = h.log_in().await;
    h.permit("alpha", "main", GROUP, 60).await;
    h.permit("alpha", "main", OTHER_GROUP, 60).await;
    h.open("game", now).await;
    let kept = h.stored().await;

    let removed = h.post(&session, REMOVE, &[("group", GROUP)]).await;

    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    assert_says(&removed, "Group removed.");
    assert_silent(&removed, "game</h4>");
    assert_eq!(h.sends_to_the_player().await, StatusCode::FORBIDDEN);
    assert_eq!(
        h.permitted().await,
        [format!("alpha main {OTHER_GROUP} 60")]
    );
    assert_eq!(h.stored().await, kept);
}

#[tokio::test]
async fn the_groups_of_one_bot_on_one_account_stay_apart() {
    let now = Timestamp::now();
    let Some(h) = start_at(now).await else {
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
    h.permit("alpha", "main", GROUP, 60).await;
    h.permit("alpha", "main", OTHER_GROUP, 60).await;
    h.permit("beta", "main", GROUP, 60).await;
    h.open("game", now).await;

    let beta = h.get(&session, "/accounts/main/grants/beta").await;
    let second = h.get(&session, "/accounts/second/grants/alpha").await;
    let list = h.get(&session, "/grants").await;

    assert_silent(&beta, OTHER_GROUP);
    assert_silent(&beta, "game</h4>");
    assert_silent(&second, GROUP);
    assert_silent(&second, "game</h4>");
    let count = |text: &str| list.body.matches(text).count();
    assert_eq!(
        count("Private chats during a game: players of 2 groups<"),
        1
    );
    assert_eq!(count("Private chats during a game: players of 1 group<"), 1);
    assert_eq!(count("Private chats during a game: none<"), 2);
}

#[tokio::test]
async fn the_list_names_the_groups_once_they_load() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let groups = json!({"Groups": [{"JID": GROUP, "Name": "Game night"}]});
    let body = json!({"code": 200, "success": true, "data": groups}).to_string();
    let answer = move |_: &str, _: &_| std::future::ready((StatusCode::OK, body.clone()));
    let (base_url, _) = FakeWuzApiServer::start(answer).await;
    h.store.upsert_account(&account(base_url)).await.unwrap();
    h.permit("alpha", "main", GROUP, 60).await;

    let first = h.get(&session, EDIT).await;
    let loaded = h.get(&session, DIRECT).await;
    let options = "/accounts/main/chats?prefix=direct";
    let options = h.get(&session, options).await;

    assert_silent(&first, "Game night");
    assert_says(&first, &format!(r##"hx-get="{DIRECT}""##));
    assert_eq!(loaded.status, StatusCode::OK, "{}", loaded.body);
    assert_says(&loaded, "Game night</h3>");
    assert_eq!(options.status, StatusCode::OK, "{}", options.body);
    assert_says(&options, "Game night");
}
