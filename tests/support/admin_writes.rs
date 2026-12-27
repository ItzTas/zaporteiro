use std::sync::Arc;

use axum::http::StatusCode;
use jiff::Timestamp;
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls};
use zaporteiro::secret::Secret;

use crate::admin_harness::{Answer, BOUND, Harness, Session};
use crate::db::TestDb;
use crate::fake_wuzapi::{fixture_body, signed_webhook};

const SECRETS: [&str; 6] = [
    "provider-token",
    "fixture-secret",
    "typed-token",
    "typed-secret",
    "pairing-data",
    "alpha-signing",
];

impl Harness {
    pub async fn webhook(&self, account: &str, secret: &str) -> StatusCode {
        let secret = Secret::new(secret.to_owned());
        let body = fixture_body("message-conversation-group-from-other");
        self.send(signed_webhook(account, &secret, &body))
            .await
            .status
    }
}

pub async fn connect(database: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(database, NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

pub async fn start_with_database() -> Option<(Harness, String)> {
    let db = TestDb::create().await?;
    let url = db.url();
    let now = Timestamp::now();
    Some((Harness::on(db, Arc::new(move || now)).await, url))
}

pub async fn break_routing(database: &str) {
    connect(database)
        .await
        .batch_execute(
            "INSERT INTO routes (account, matcher, conditions, enabled)
                 VALUES ('main', 'account', '{\"version\": 99}', true)",
        )
        .await
        .unwrap();
}

pub async fn lock_waited_for(watcher: &Client, table: &str) {
    let waiting =
        "SELECT count(*) FROM pg_locks WHERE NOT granted AND relation = $1::text::regclass";
    timeout(BOUND, async {
        while watcher
            .query_one(waiting, &[&table])
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 0
        {}
    })
    .await
    .expect("timed out: a session waiting for the lock");
}

pub async fn post_while_the_table_vanishes(
    h: &Harness,
    database: &str,
    session: &Session,
    table: &str,
    path: &str,
    fields: &[(&str, &str)],
) -> Answer {
    let holder = connect(database).await;
    let renamer = connect(database).await;
    let watcher = connect(database).await;
    holder
        .batch_execute("BEGIN; LOCK TABLE lid_phones IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let rename = format!("ALTER TABLE {table} RENAME TO {table}_gone");

    let (answer, ()) = tokio::join!(h.post(session, path, fields), async {
        lock_waited_for(&watcher, "lid_phones").await;
        let (renamed, ()) = tokio::join!(renamer.batch_execute(&rename), async {
            lock_waited_for(&watcher, table).await;
            holder.batch_execute("COMMIT").await.unwrap();
        });
        renamed.unwrap();
    });
    answer
}

pub fn assert_no_secret(text: &str) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

pub fn assert_field_error(answer: &Answer, path: &str, field: &str, message: &str) {
    let prefix = match path {
        "/accounts" | "/bots" => "new",
        "/accounts/main" => "edit-main",
        _ => "edit",
    };
    let error = format!("{prefix}-{field}-error");
    let control = format!(r#"id="{prefix}-{field}" name="{field}""#);
    let tag = answer
        .body
        .split('<')
        .find(|tag| tag.contains(&control))
        .unwrap_or_else(|| panic!("{path} has a {field} field: {}", answer.body));
    assert!(
        tag.contains(&format!(r#"aria-describedby="{error}""#)),
        "{path} {field}: {tag}"
    );
    assert!(
        answer
            .body
            .contains(&format!(r#"<p class="error" id="{error}">{message}</p>"#)),
        "{path} {field}: {message}: {}",
        answer.body
    );
}

pub fn assert_scrolls_to_the_flash(answer: &Answer, path: &str) {
    assert_eq!(answer.status, StatusCode::OK, "{path}");
    assert_eq!(answer.header("hx-reswap"), "outerHTML show:top", "{path}");
    assert!(answer.body.contains(r#"class="flash""#), "{path}");
}

pub fn assert_scrolls_to_the_rejection(answer: &Answer, path: &str, form: &str) {
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
    assert_eq!(
        answer.header("hx-reswap"),
        format!("outerHTML show:#{form}-rejected:top"),
        "{path}"
    );
    let message = format!(r#"id="{form}-rejected""#);
    assert_eq!(answer.body.matches(&message).count(), 1, "{path}");
}

pub fn assert_scrolls_errors_to_the_top(page: &Answer) {
    assert!(
        page.body
            .contains(r#""swapOverride":"innerHTML show:window:top""#)
    );
}

pub fn assert_writers_disable_themselves(page: &Answer, path: &str) {
    let writers = page
        .body
        .split('<')
        .filter(|tag| tag.starts_with("form ") || tag.starts_with("button "))
        .filter(|tag| tag.contains("hx-post=") && !tag.contains(r#"hx-post="/logout""#));
    let mut found = 0;
    for tag in writers {
        found += 1;
        assert!(tag.contains("hx-disabled-elt="), "{path}: {tag}");
    }
    assert!(found > 0, "{path}");
}
