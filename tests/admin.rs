#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi.rs"]
mod fake_wuzapi;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use jiff::{SignedDuration, Timestamp};
use reqwest::Url;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tower::ServiceExt;
use zaporteiro::admin::routes;
use zaporteiro::app::{AppState, router};
use zaporteiro::crypto::hash_token;
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::model::{Account, AccountId, Bot, BotId, Format, ProviderKind};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Timeouts;
use zaporteiro::secret::Secret;
use zaporteiro::store::Store;
use zaporteiro::timestamp::Clock;

use db::TestDb;
use fake_wuzapi::{fixture_body, signed_webhook};
use fake_wuzapi_server::FakeWuzApiServer;
use log_capture::{capture_logs, logged};

const BOUND: Duration = Duration::from_secs(10);
const TIMEOUTS: Timeouts = Timeouts {
    command: BOUND,
    media: BOUND,
};
const PASSWORD: &str = "example-admin-password";
const PASSWORD_HASH: &str =
    "$argon2id$v=19$m=8,t=1,p=1$ZXhhbXBsZS1zYWx0$+tOXfsF0tzzRzjDW3JYfudYP45pR7HDK273+GuaAjWs";
const SESSION_COOKIE: &str = "zaporteiro_session=";
const CSRF_MARKER: &str = r#"hx-headers='{"X-CSRF-Token":""#;
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     connect-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; \
     frame-ancestors 'none'";

struct Harness {
    db: TestDb,
    store: Arc<Store>,
    state: AppState,
    app: Router,
    now: Arc<Mutex<Timestamp>>,
    wuzapi: Url,
    requests: UnboundedReceiver<Request<String>>,
}

struct Session {
    cookie: String,
    csrf: String,
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }
}

fn account(base_url: Url) -> Account {
    Account {
        id: AccountId("main".to_owned()),
        provider: ProviderKind::WuzApi,
        base_url,
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled: true,
    }
}

fn bot() -> Bot {
    Bot {
        id: BotId("alpha".to_owned()),
        name: "Alpha bot".to_owned(),
        delivery: None,
        format: Format::Canonical,
        token_hash: hash_token("alpha-token"),
        signing_secret: Secret::new("alpha-signing".to_owned()),
        enabled: true,
    }
}

fn wuzapi(path: &str) -> (StatusCode, String) {
    if path != "/api/session/status" {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "provider-token".to_owned(),
        );
    }
    let data = json!({
        "connected": true,
        "loggedIn": false,
        "token": "provider-token",
        "qrcode": "pairing-data"
    });
    let body = json!({"code": 200, "success": true, "data": data});
    (StatusCode::OK, body.to_string())
}

async fn closed_port() -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{address}/").parse().unwrap()
}

fn form(fields: &[(&str, &str)]) -> String {
    let mut url: Url = "http://form.invalid/".parse().unwrap();
    url.query_pairs_mut().extend_pairs(fields);
    url.query().unwrap_or_default().to_owned()
}

fn every_route() -> Vec<(Method, String)> {
    let routes: Vec<(Method, String)> = routes()
        .into_iter()
        .map(|route| {
            let id = if route.path.starts_with("/bots") {
                "alpha"
            } else {
                "main"
            };
            (route.method, route.path.replace("{id}", id))
        })
        .collect();
    assert!(routes.iter().any(|(method, _)| method == Method::GET));
    assert!(routes.iter().any(|(method, _)| method == Method::POST));
    routes
}

fn request(method: Method, path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::empty()).unwrap()
}

impl Harness {
    async fn start() -> Option<Self> {
        capture_logs();
        let db = TestDb::create().await?;
        let store = Arc::new(db.store().await);
        let (base_url, requests) =
            FakeWuzApiServer::start(|path, _| std::future::ready(wuzapi(path))).await;
        store
            .upsert_account(&account(base_url.clone()))
            .await
            .unwrap();
        store.upsert_bot(&bot()).await.unwrap();
        let now = Arc::new(Mutex::new(Timestamp::now()));
        let shared = now.clone();
        let clock: Clock = Arc::new(move || *shared.lock().unwrap());
        let dispatcher = Dispatcher::new(
            store.clone(),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
            clock.clone(),
            QueueSettings::default(),
        );
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), TIMEOUTS),
            clock,
        );
        let app = router(state.clone(), Secret::new(PASSWORD_HASH.to_owned()));
        let harness = Self {
            db,
            store,
            app,
            now,
            wuzapi: base_url,
            requests,
            state,
        };
        harness.reload().await;
        Some(harness)
    }

    async fn webhook(&self, account: &str, secret: &str) -> StatusCode {
        let secret = Secret::new(secret.to_owned());
        let body = fixture_body("message-conversation-group-from-other");
        self.send(signed_webhook(account, &secret, &body))
            .await
            .status
    }

    async fn account(&self, id: &str) -> Account {
        let accounts = self.store.accounts().await.unwrap();
        accounts
            .into_iter()
            .find(|account| account.id.0 == id)
            .expect("the account is stored")
    }

    async fn break_routing(&self) {
        let (client, connection) = tokio_postgres::connect(&self.db.url(), NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        client
            .batch_execute(
                "INSERT INTO routes (account, matcher, conditions, enabled)
                 VALUES ('main', 'account', '{\"version\": 99}', true)",
            )
            .await
            .unwrap();
    }

    fn advance(&self, by: SignedDuration) {
        let mut now = self.now.lock().unwrap();
        *now = now.checked_add(by).unwrap();
    }

    async fn reload(&self) {
        timeout(BOUND, self.state.reload())
            .await
            .expect("timed out: the reload")
            .unwrap();
    }

    async fn send(&self, request: Request<Body>) -> Answer {
        let response = timeout(BOUND, self.app.clone().oneshot(request))
            .await
            .expect("timed out: the answer")
            .unwrap();
        let (head, body) = response.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        Answer {
            status: head.status,
            headers: head.headers,
            body: String::from_utf8(body.to_vec()).unwrap(),
        }
    }

    async fn log_in_with(&self, password: &str) -> Answer {
        let request = Request::post("/login")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form(&[("password", password)])))
            .unwrap();
        self.send(request).await
    }

    async fn log_in(&self) -> Session {
        let answer = self.log_in_with(PASSWORD).await;
        assert_eq!(answer.status, StatusCode::SEE_OTHER);
        let cookie = answer
            .header(SET_COOKIE.as_str())
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let page = self.page("/", &cookie).await;
        let (_, rest) = page
            .body
            .split_once(CSRF_MARKER)
            .expect("the page carries the CSRF token");
        let csrf = rest.split('"').next().unwrap().to_owned();
        Session { cookie, csrf }
    }

    async fn page(&self, path: &str, cookie: &str) -> Answer {
        self.send(request(Method::GET, path, &[(COOKIE.as_str(), cookie)]))
            .await
    }

    async fn get(&self, session: &Session, path: &str) -> Answer {
        self.page(path, &session.cookie).await
    }

    async fn post_with(
        &self,
        cookie: &str,
        csrf: Option<&str>,
        path: &str,
        fields: &[(&str, &str)],
    ) -> Answer {
        let mut request = Request::post(path)
            .header(COOKIE, cookie)
            .header("hx-request", "true")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(csrf) = csrf {
            request = request.header("x-csrf-token", csrf);
        }
        self.send(request.body(Body::from(form(fields))).unwrap())
            .await
    }

    async fn post(&self, session: &Session, path: &str, fields: &[(&str, &str)]) -> Answer {
        self.post_with(&session.cookie, Some(&session.csrf), path, fields)
            .await
    }

    async fn stored(&self) -> Vec<String> {
        let accounts = self.store.accounts().await.unwrap();
        let bots = self.store.bots().await.unwrap();
        let accounts = accounts.iter().map(|account| {
            format!(
                "{} {} {} {} {}",
                account.id.0,
                account.base_url,
                account.token.expose(),
                account.webhook_secret.expose(),
                account.enabled
            )
        });
        let bots = bots.iter().map(|bot| {
            format!(
                "{} {} {:?} {} {}",
                bot.id.0,
                bot.name,
                bot.token_hash,
                bot.signing_secret.expose(),
                bot.enabled
            )
        });
        accounts.chain(bots).collect()
    }
}

fn assert_sent_to_login(answer: &Answer, context: &str) {
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{context}");
    assert_eq!(answer.header(LOCATION.as_str()), "/login", "{context}");
}

#[tokio::test]
async fn pages_require_login() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let before = h.stored().await;
    let forged = format!("{SESSION_COOKIE}forged");

    for (method, path) in every_route() {
        for headers in [vec![], vec![(COOKIE.as_str(), forged.as_str())]] {
            let answer = h.send(request(method.clone(), &path, &headers)).await;

            assert_sent_to_login(&answer, &format!("{method} {path}"));
        }
    }
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn htmx_request_without_session_is_sent_to_login() {
    let Some(h) = Harness::start().await else {
        return;
    };

    for (method, path) in every_route() {
        let answer = h
            .send(request(method.clone(), &path, &[("hx-request", "true")]))
            .await;

        assert_eq!(answer.header("hx-redirect"), "/login", "{method} {path}");
        assert_eq!(answer.header(LOCATION.as_str()), "", "{method} {path}");
        assert_eq!(answer.body, "", "{method} {path}");
    }
}

#[tokio::test]
async fn wrong_password_is_rejected() {
    let Some(h) = Harness::start().await else {
        return;
    };

    let answer = h.log_in_with("wrong-password-guess").await;

    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(answer.header(SET_COOKIE.as_str()), "");
    assert!(answer.body.contains("Wrong password"));
    assert!(!answer.body.contains("wrong-password-guess"));
    let logs = logged();
    assert_eq!(logs.matches("WARN").count(), 1, "{logs}");
    assert!(!logs.contains("wrong-password-guess"), "{logs}");
}

#[tokio::test]
async fn login_sets_strict_httponly_cookie() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let form_page = h.send(request(Method::GET, "/login", &[])).await;
    assert_eq!(form_page.status, StatusCode::OK);
    assert!(form_page.body.contains(r#"name="password""#));
    assert!(!form_page.body.contains("X-CSRF-Token"));

    let answer = h.log_in_with(PASSWORD).await;

    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(answer.header(LOCATION.as_str()), "/");
    let cookie = answer.header(SET_COOKIE.as_str());
    let (value, attributes) = cookie.split_once("; ").unwrap();
    let id = value.strip_prefix(SESSION_COOKIE).unwrap();
    assert_eq!(id.len(), 43);
    assert_eq!(
        attributes,
        "HttpOnly; SameSite=Strict; Path=/; Max-Age=43200"
    );

    let first = h.log_in().await;
    let second = h.log_in().await;

    assert_ne!(first.cookie, second.cookie);
    assert_ne!(first.csrf, second.csrf);
    let logs = logged();
    for secret in [id, &first.csrf, &first.cookie[SESSION_COOKIE.len()..]] {
        assert!(!logs.contains(secret), "{logs}");
    }
}

#[tokio::test]
async fn the_session_is_found_among_other_and_malformed_cookies() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let mixed = [
        format!("theme=dark; {}; other=1", session.cookie),
        format!(";;=; broken; {SESSION_COOKIE}; {}", session.cookie),
        format!("{SESSION_COOKIE}stale; {}", session.cookie),
        format!("name=café; {}", session.cookie),
    ];
    for cookie in &mixed {
        let request = Request::get("/")
            .header(COOKIE, cookie.as_bytes())
            .body(Body::empty())
            .unwrap();

        assert_eq!(h.send(request).await.status, StatusCode::OK, "{cookie}");
    }
    for cookie in ["", "=", ";", "zaporteiro_session", SESSION_COOKIE] {
        assert_sent_to_login(&h.page("/", cookie).await, cookie);
    }
}

#[tokio::test]
async fn logout_ends_the_session() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let other = h.log_in().await;

    let answer = h.post(&session, "/logout", &[]).await;

    assert_eq!(answer.header("hx-redirect"), "/login");
    assert_eq!(
        answer.header(SET_COOKIE.as_str()),
        "zaporteiro_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0"
    );
    assert_sent_to_login(&h.get(&session, "/").await, "after logout");
    assert_eq!(h.get(&other, "/").await.status, StatusCode::OK);
}

#[tokio::test]
async fn session_expires_after_12_hours() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    h.advance(SignedDuration::from_hours(12) - SignedDuration::from_secs(1));
    assert_eq!(h.get(&session, "/").await.status, StatusCode::OK);

    h.advance(SignedDuration::from_secs(1));
    assert_sent_to_login(&h.get(&session, "/").await, "after 12 hours");
}

#[tokio::test]
async fn post_without_csrf_is_403() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let before = h.stored().await;

    for (method, path) in every_route() {
        if method == Method::GET {
            continue;
        }
        for csrf in [None, Some(""), Some("forged")] {
            let answer = h.post_with(&session.cookie, csrf, &path, &[]).await;

            assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }
    assert_eq!(h.stored().await, before);
    assert_eq!(h.get(&session, "/").await.status, StatusCode::OK);
}

#[tokio::test]
async fn csrf_token_of_another_session_is_403() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let other = h.log_in().await;

    let answer = h
        .post_with(&session.cookie, Some(&other.csrf), "/logout", &[])
        .await;

    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(h.get(&session, "/").await.status, StatusCode::OK);
}

fn assert_security_headers(answer: &Answer, context: &str) {
    for (name, value) in [
        ("cache-control", "no-store"),
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("content-security-policy", CONTENT_SECURITY_POLICY),
    ] {
        assert_eq!(answer.header(name), value, "{context}: {name}");
    }
}

#[tokio::test]
async fn admin_answers_carry_the_security_headers() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    for (method, path) in every_route() {
        let answer = h.send(request(method.clone(), &path, &[])).await;
        assert_security_headers(&answer, &format!("signed out {method} {path}"));
        if method == Method::GET {
            assert_security_headers(&h.get(&session, &path).await, &path);
        }
    }
    let login = h.send(request(Method::GET, "/login", &[])).await;
    assert_security_headers(&login, "login page");
    assert_security_headers(&h.log_in_with("nope").await, "wrong password");
    let forbidden = h.post_with(&session.cookie, None, "/logout", &[]).await;
    assert_security_headers(&forbidden, "missing CSRF token");
    assert_security_headers(&h.post(&session, "/logout", &[]).await, "logout");
}

#[tokio::test]
async fn static_files_need_no_session_and_are_never_served_stale() {
    let Some(h) = Harness::start().await else {
        return;
    };

    for (path, content_type) in [
        ("/static/htmx.min.js", "text/javascript; charset=utf-8"),
        ("/static/admin.css", "text/css; charset=utf-8"),
    ] {
        let answer = h.send(request(Method::GET, path, &[])).await;

        assert_eq!(answer.status, StatusCode::OK, "{path}");
        assert_eq!(answer.header(CONTENT_TYPE.as_str()), content_type);
        assert_eq!(answer.header(CACHE_CONTROL.as_str()), "no-cache");
        assert_eq!(answer.header("x-content-type-options"), "nosniff");
        assert!(!answer.body.is_empty());
    }
}

const SECRETS: [&str; 6] = [
    "provider-token",
    "fixture-secret",
    "typed-token",
    "typed-secret",
    "pairing-data",
    "alpha-signing",
];

fn assert_no_secret(text: &str) {
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
}

fn account_fields<'a>(
    id: &'a str,
    base_url: &'a str,
    token: &'a str,
    webhook_secret: &'a str,
) -> [(&'a str, &'a str); 5] {
    [
        ("id", id),
        ("base_url", base_url),
        ("token", token),
        ("webhook_secret", webhook_secret),
        ("enabled", "on"),
    ]
}

#[tokio::test]
async fn account_secrets_are_never_rendered() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = h.wuzapi.to_string();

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
    let url = h.wuzapi.to_string();

    let answer = h
        .post(&session, "/accounts/main", &[("base_url", &url)])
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
async fn a_created_account_applies_immediately() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = h.wuzapi.to_string();

    let fields = account_fields("second", &url, "typed-token", "typed-secret");
    let answer = h.post(&session, "/accounts", &fields).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert!(answer.body.contains("/webhooks/second"));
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
    let url = h.wuzapi.to_string();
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
    let Some(mut h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let answer = h.get(&session, "/accounts/main/status").await;

    assert_eq!(answer.status, StatusCode::OK);
    assert!(answer.body.contains("Connected, not logged in"));
    assert_no_secret(&answer.body);
    let request = h.requests.try_recv().expect("WuzAPI received a request");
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

    for (base_url, class) in [
        (closed_port().await, "connect"),
        (h.wuzapi.join("failing/").unwrap(), "status 500"),
    ] {
        h.store.upsert_account(&account(base_url)).await.unwrap();
        h.reload().await;

        let answer = h.get(&session, "/accounts/main/status").await;

        assert_eq!(answer.status, StatusCode::OK);
        assert!(
            answer.body.contains(&format!("Could not check: {class}")),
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
    let url = h.wuzapi.to_string();
    let url = url.as_str();
    let long = "a".repeat(41);
    let token = "typed-token";
    let secret = "typed-secret";
    let slug = "Use 1 to 40 lowercase letters, digits or hyphens.";
    let address = "Enter an http or https URL, such as http://wuzapi:8080.";
    let credentials = "Remove the user name and password from the URL.";
    let spaces = "Remove the spaces at the start or end.";

    let cases = [
        ("/accounts", account_fields("", url, token, secret), slug),
        (
            "/accounts",
            account_fields("Second", url, token, secret),
            slug,
        ),
        ("/accounts", account_fields("a b", url, token, secret), slug),
        ("/accounts", account_fields(&long, url, token, secret), slug),
        (
            "/accounts",
            account_fields("main", url, token, secret),
            "An account with this id already exists. Choose another id.",
        ),
        (
            "/accounts",
            account_fields("second", "", token, secret),
            address,
        ),
        (
            "/accounts",
            account_fields("second", "ftp://example.invalid/", token, secret),
            address,
        ),
        (
            "/accounts",
            account_fields("second", "http://user@example.invalid/", token, secret),
            credentials,
        ),
        (
            "/accounts/main",
            account_fields("", "http://:pass@example.invalid/", token, secret),
            credentials,
        ),
        (
            "/accounts",
            account_fields("second", url, "", secret),
            "Enter the WuzAPI token.",
        ),
        (
            "/accounts",
            account_fields("second", url, token, ""),
            "Enter the webhook secret.",
        ),
        (
            "/accounts",
            account_fields("second", url, " x", secret),
            spaces,
        ),
        ("/accounts/main", account_fields("", url, "x ", ""), spaces),
        ("/accounts/main", account_fields("", url, "", " "), spaces),
    ];
    for (path, fields, message) in cases {
        let answer = h.post(&session, path, &fields).await;

        assert_eq!(
            answer.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{fields:?}"
        );
        assert!(answer.body.contains(message), "{fields:?}: {}", answer.body);
    }
    assert_eq!(h.stored().await, before);
}

#[tokio::test]
async fn a_write_that_cannot_be_applied_says_it_was_saved() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = h.wuzapi.to_string();
    h.break_routing().await;

    let fields = account_fields("second", &url, "typed-token", "typed-secret");
    let answer = h.post(&session, "/accounts", &fields).await;

    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(answer.body.contains("saved, but it is not applied yet"));
    assert_eq!(h.account("second").await.token.expose(), "typed-token");
    let logs = logged();
    assert!(logs.contains("ERROR"), "{logs}");
    assert_no_secret(&logs);
}
