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
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/log_capture.rs"]
mod log_capture;

use axum::http::{Method, StatusCode};
use reqwest::Url;
use tokio::net::TcpSocket;
use zaporteiro::model::{Account, ProviderKind};

use admin_disabling::assert_writers_disable_themselves;
use admin_fields::assert_field_error;
use admin_harness::Harness;
use admin_rejections::assert_scrolls_to_the_rejection;
use admin_seed::{account, wuzapi};
use admin_writes::{
    assert_no_secret, assert_scrolls_errors_to_the_top, assert_scrolls_to_the_flash, break_routing,
    connect, lock_waited_for, post_while_the_table_vanishes, start_with_database,
};
use fake_wuzapi_server::FakeWuzApiServer;
use log_capture::logged;

impl Harness {
    async fn account(&self, id: &str) -> Account {
        let accounts = self.store.accounts().await.unwrap();
        accounts
            .into_iter()
            .find(|account| account.id.0 == id)
            .expect("the account is stored")
    }
}

fn refusing_port() -> (TcpSocket, Url) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    (socket, format!("http://{address}/").parse().unwrap())
}

async fn wuzapi_url(h: &Harness) -> String {
    h.account("main").await.base_url.to_string()
}

fn account_fields<'a>(
    id: &'a str,
    base_url: &'a str,
    token: &'a str,
    webhook_secret: &'a str,
) -> [(&'a str, &'a str); 6] {
    [
        ("id", id),
        ("provider", "wuzapi"),
        ("base_url", base_url),
        ("token", token),
        ("webhook_secret", webhook_secret),
        ("enabled", "on"),
    ]
}

fn on_gateway<'a>(
    gateway: &'a str,
    mut fields: [(&'a str, &'a str); 6],
) -> [(&'a str, &'a str); 6] {
    fields[1] = ("provider", gateway);
    fields
}

#[tokio::test]
async fn account_secrets_are_never_rendered() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;

    let list = h.get(&session, "/accounts").await;
    let saved = h
        .post(
            &session,
            "/accounts/main",
            &account_fields("", &url, "typed-token", "typed-secret"),
        )
        .await;
    let rejected_edit = h
        .post(
            &session,
            "/accounts/main",
            &account_fields("", "nope", "typed-token", "typed-secret"),
        )
        .await;
    let rejected_create = h
        .post(
            &session,
            "/accounts",
            &account_fields("second", "nope", "typed-token", "typed-secret"),
        )
        .await;

    for (answer, status) in [
        (&list, StatusCode::OK),
        (&saved, StatusCode::OK),
        (&rejected_edit, StatusCode::UNPROCESSABLE_ENTITY),
        (&rejected_create, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        assert_eq!(answer.status, status, "{}", answer.body);
        assert_no_secret(&answer.body);
        assert_no_secret(&format!("{:?}", answer.headers));
    }
    assert!(list.body.contains("/webhooks/main"));
    assert!(list.body.contains(r#"hx-get="/accounts/main/status""#));
    assert!(list.body.contains("groups, reactions, polls"));
    assert!(rejected_create.body.contains(r#"value="second""#));
    assert!(rejected_create.body.contains(r#"value="nope""#));
    assert_no_secret(&logged());
}

#[tokio::test]
async fn editing_an_account_without_secrets_keeps_them() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;

    let answer = h
        .post(
            &session,
            "/accounts/main",
            &[("provider", "wuzapi"), ("base_url", &url)],
        )
        .await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let kept = h.account("main").await;
    assert_eq!(kept.token.expose(), "provider-token");
    assert_eq!(kept.webhook_secret.expose(), "fixture-secret");
    assert!(!kept.enabled);
    assert_eq!(
        h.webhook("main", "fixture-secret").await,
        StatusCode::NOT_FOUND
    );

    let fields = account_fields("", &url, "typed-token", "typed-secret");
    h.post(&session, "/accounts/main", &fields).await;

    let replaced = h.account("main").await;
    assert_eq!(replaced.token.expose(), "typed-token");
    assert_eq!(replaced.webhook_secret.expose(), "typed-secret");
    assert!(replaced.enabled);
    assert_eq!(h.webhook("main", "typed-secret").await, StatusCode::OK);
    assert!(logged().contains("account updated account=main"));
}

#[tokio::test]
async fn a_new_base_url_needs_the_token_again() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.stored().await;
    let moved = "http://elsewhere.example.invalid:8080/";

    let refused = h
        .post(
            &session,
            "/accounts/main",
            &account_fields("", moved, "", ""),
        )
        .await;

    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.body.contains("Type the token again"));
    assert_eq!(h.stored().await, before);

    let fields = account_fields("", moved, "typed-token", "");
    let saved = h.post(&session, "/accounts/main", &fields).await;

    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    assert_eq!(h.account("main").await.base_url.as_str(), moved);
}

#[tokio::test]
async fn a_new_gateway_needs_a_token_that_fits_it() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.stored().await;
    let url = wuzapi_url(&h).await;
    let to_gowa = |token| on_gateway("gowa", account_fields("", &url, token, ""));

    for (token, message) in [
        ("", "Type the token again"),
        ("typed-token", "as user:password"),
    ] {
        let refused = h.post(&session, "/accounts/main", &to_gowa(token)).await;

        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(refused.body.contains(message), "{}", refused.body);
        assert!(refused.body.contains(r#"value="gowa" selected"#));
        assert_eq!(h.stored().await, before);
    }

    let saved = h
        .post(&session, "/accounts/main", &to_gowa("user:typed-token"))
        .await;

    assert_eq!(saved.status, StatusCode::OK, "{}", saved.body);
    let row = "<dt>Gateway</dt>\n      <dd>GOWA</dd>";
    assert!(saved.body.contains(row), "{}", saved.body);
    let account = h.account("main").await;
    assert_eq!(account.provider, ProviderKind::Gowa);
    assert_eq!(account.token.expose(), "user:typed-token");
}

#[tokio::test]
async fn a_created_account_applies_immediately() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;

    let fields = account_fields("second", &url, "typed-token", "typed-secret");
    let answer = h.post(&session, "/accounts", &fields).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let main = answer.body.find("/webhooks/main").unwrap();
    assert!(main < answer.body.find("/webhooks/second").unwrap());
    assert_eq!(h.account("second").await.token.expose(), "typed-token");
    assert_eq!(h.webhook("second", "typed-secret").await, StatusCode::OK);
    assert!(logged().contains("account created account=second"));
}

#[tokio::test]
async fn deleting_an_account_applies_immediately() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    assert_eq!(h.webhook("main", "fixture-secret").await, StatusCode::OK);
    let list = h.get(&session, "/accounts").await;
    assert!(
        list.body
            .contains("Its routes and grants are deleted with it.")
    );

    let answer = h.post(&session, "/accounts/main/delete", &[]).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(!answer.body.contains("/webhooks/main"));
    assert!(h.store.accounts().await.unwrap().is_empty());
    assert_eq!(
        h.webhook("main", "fixture-secret").await,
        StatusCode::NOT_FOUND
    );
    assert!(logged().contains("account deleted account=main"));
}

#[tokio::test]
async fn an_unknown_account_is_404() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.stored().await;
    let url = wuzapi_url(&h).await;
    let fields = account_fields("ghost", &url, "typed-token", "typed-secret");

    for answer in [
        h.post(&session, "/accounts/ghost", &fields).await,
        h.post(&session, "/accounts/ghost/delete", &[]).await,
        h.get(&session, "/accounts/ghost/status").await,
    ] {
        assert_eq!(answer.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn account_status_shows_the_provider_answer() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let (url, mut requests) =
        FakeWuzApiServer::start(|path, _| std::future::ready(wuzapi(path))).await;
    h.store.upsert_account(&account(url)).await.unwrap();
    h.reload().await;
    let session = h.log_in().await;

    let answer = h.get(&session, "/accounts/main/status").await;

    assert_eq!(answer.status, StatusCode::OK);
    assert!(answer.body.contains("Connected, not logged in"));
    assert_no_secret(&answer.body);
    let request = requests.try_recv().expect("WuzAPI received a request");
    assert_eq!(request.method(), Method::GET);
    assert_eq!(request.uri().path(), "/api/session/status");
    assert_eq!(request.headers()["token"], "provider-token");
}

#[tokio::test]
async fn account_status_shows_why_the_provider_cannot_be_reached() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let (_socket, unreachable) = refusing_port();
    let working = h.account("main").await.base_url;

    for (base_url, class) in [
        (unreachable, "connect"),
        (working.join("failing/").unwrap(), "status 500"),
    ] {
        h.store.upsert_account(&account(base_url)).await.unwrap();
        h.reload().await;

        let answer = h.get(&session, "/accounts/main/status").await;

        assert_eq!(answer.status, StatusCode::OK);
        assert!(
            answer
                .body
                .contains(&format!(r#"role="alert">Could not check: {class}"#)),
            "{}",
            answer.body
        );
        assert_no_secret(&answer.body);
    }
}

#[tokio::test]
async fn invalid_forms_are_422_and_change_nothing() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.stored().await;
    let url = wuzapi_url(&h).await;
    let url = url.as_str();
    let long = "a".repeat(41);
    let token = "typed-token";
    let secret = "typed-secret";
    let slug = "Use 1 to 40 lowercase letters, digits or hyphens.";
    let address = "Enter an http or https URL, such as http://my-service:8080.";
    let credentials = "Remove the user name and password from the URL.";
    let spaces = "Remove the spaces at the start or end.";

    let cases = [
        (
            "/accounts",
            account_fields("", url, token, secret),
            "id",
            slug,
        ),
        (
            "/accounts",
            account_fields("Second", url, token, secret),
            "id",
            slug,
        ),
        (
            "/accounts",
            account_fields("a b", url, token, secret),
            "id",
            slug,
        ),
        (
            "/accounts",
            account_fields(&long, url, token, secret),
            "id",
            slug,
        ),
        (
            "/accounts",
            account_fields("main", url, token, secret),
            "id",
            "An account with this id already exists. Choose another id.",
        ),
        (
            "/accounts",
            on_gateway("other", account_fields("second", url, token, secret)),
            "provider",
            "Choose a gateway from the list.",
        ),
        (
            "/accounts",
            on_gateway("gowa", account_fields("second", url, token, secret)),
            "token",
            "Enter the user name and password of GOWA as user:password.",
        ),
        (
            "/accounts",
            account_fields("second", "", token, secret),
            "base_url",
            address,
        ),
        (
            "/accounts",
            account_fields("second", "ftp://example.invalid/", token, secret),
            "base_url",
            address,
        ),
        (
            "/accounts",
            account_fields("second", "http://user@example.invalid/", token, secret),
            "base_url",
            credentials,
        ),
        (
            "/accounts/main",
            account_fields("", "http://:pass@example.invalid/", token, secret),
            "base_url",
            credentials,
        ),
        (
            "/accounts",
            account_fields("second", url, "", secret),
            "token",
            "Enter the token.",
        ),
        (
            "/accounts",
            account_fields("second", url, token, ""),
            "webhook_secret",
            "Enter the webhook secret.",
        ),
        (
            "/accounts",
            account_fields("second", url, " x", secret),
            "token",
            spaces,
        ),
        (
            "/accounts/main",
            account_fields("", url, "x ", ""),
            "token",
            spaces,
        ),
        (
            "/accounts/main",
            account_fields("", url, "", " "),
            "webhook_secret",
            spaces,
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
    }
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn a_write_that_cannot_be_applied_says_it_was_saved() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;
    break_routing(&database).await;

    let fields = account_fields("second", &url, "typed-token", "typed-secret");
    let answer = h.post(&session, "/accounts", &fields).await;

    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(answer.body.contains("saved, but it is not applied yet"));
    assert!(!answer.body.contains("otate"), "{}", answer.body);
    assert_eq!(h.account("second").await.token.expose(), "typed-token");
    let logs = logged();
    assert!(logs.contains("ERROR"), "{logs}");
    assert_no_secret(&logs);
}

#[tokio::test]
async fn answers_scroll_their_message_into_view() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;
    assert_scrolls_errors_to_the_top(&h.get(&session, "/accounts").await);

    let new_account = account_fields("second", &url, "typed-token", "typed-secret");
    let account = account_fields("", &url, "", "");
    for (path, fields) in [
        ("/accounts", &new_account[..]),
        ("/accounts/second", &account[..]),
        ("/accounts/second/delete", &[]),
    ] {
        let answer = h.post(&session, path, fields).await;

        assert_scrolls_to_the_flash(&answer, path);
    }

    for (path, form) in [("/accounts", "new"), ("/accounts/main", "edit-main_form")] {
        let answer = h.post(&session, path, &[]).await;

        assert_scrolls_to_the_rejection(&answer, path, form);
    }
}

#[tokio::test]
async fn the_account_list_says_which_accounts_are_disabled() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;

    let enabled = h.get(&session, "/accounts").await;
    let rejected = h
        .post(&session, "/accounts/main", &[("base_url", "nope")])
        .await;
    let disabled = h
        .post(
            &session,
            "/accounts/main",
            &[("provider", "wuzapi"), ("base_url", &url)],
        )
        .await;

    for (answer, state) in [
        (enabled, "Enabled"),
        (rejected, "Enabled"),
        (disabled, "Disabled"),
    ] {
        let row = format!("<dt>State</dt>\n      <dd>{state}</dd>");
        assert!(answer.body.contains(&row), "{state}: {}", answer.body);
    }
}

#[tokio::test]
async fn a_write_answers_from_what_it_applied() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;
    let fields = account_fields("second", &url, "typed-token", "typed-secret");

    let answer =
        post_while_the_table_vanishes(&h, &database, &session, "accounts", "/accounts", &fields)
            .await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.body.contains("second"), "{}", answer.body);
    assert!(!answer.body.contains("bot-token"));
}

#[tokio::test]
async fn buttons_that_write_cannot_be_pressed_twice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let page = h.get(&session, "/accounts").await;

    assert_writers_disable_themselves(&page, "/accounts");
}

#[tokio::test]
async fn a_rejected_account_edit_stays_open() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.get(&session, "/accounts").await;

    let answer = h
        .post(&session, "/accounts/main", &[("base_url", "nope")])
        .await;

    assert!(!before.body.contains("<details open>"));
    assert_eq!(answer.body.matches("<details open>").count(), 1);
}

#[tokio::test]
async fn a_write_is_finished_when_its_client_goes_away() {
    let Some((h, database)) = start_with_database().await else {
        return;
    };
    let session = h.log_in().await;
    let url = wuzapi_url(&h).await;
    let fields = account_fields("second", &url, "typed-token", "typed-secret");
    let holder = connect(&database).await;
    let watcher = connect(&database).await;
    holder
        .batch_execute("BEGIN; LOCK TABLE lid_phones IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();

    tokio::select! {
        answer = h.post(&session, "/accounts", &fields) => panic!("answered {}", answer.status),
        () = lock_waited_for(&watcher, "lid_phones") => {}
    }
    holder.batch_execute("COMMIT").await.unwrap();
    let next = h.post(&session, "/accounts", &[]).await;

    assert_eq!(next.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(h.account("second").await.token.expose(), "typed-token");
    assert_eq!(h.webhook("second", "typed-secret").await, StatusCode::OK);
}
