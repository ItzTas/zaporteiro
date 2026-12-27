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

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use jiff::{SignedDuration, Timestamp};
use reqwest::Url;
use serde_json::json;
use tokio::net::TcpSocket;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tokio_postgres::{Client, NoTls};
use tower::ServiceExt;
use zaporteiro::admin::routes;
use zaporteiro::app::{AppState, router};
use zaporteiro::crypto::{hash_token, verify};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ProviderKind,
};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Timeouts;
use zaporteiro::rules::{ChatMatcher, Conditions, SendGrant};
use zaporteiro::secret::Secret;
use zaporteiro::store::{NewRoute, Store};
use zaporteiro::timestamp::Clock;

use db::TestDb;
use fake_bot::{FakeBot, ReceivedDelivery};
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
const GROUP: &str = "120363000000000000@g.us";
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
    if path == "/api/chat/send/text" {
        let data = json!({"Details": "Sent", "Timestamp": 1700000000, "Id": "3EB0SENT"});
        let body = json!({"code": 200, "success": true, "data": data});
        return (StatusCode::OK, body.to_string());
    }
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

fn refusing_port() -> (TcpSocket, Url) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    (socket, format!("http://{address}/").parse().unwrap())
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

    async fn connection(&self) -> Client {
        let (client, connection) = tokio_postgres::connect(&self.db.url(), NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);
        client
    }

    async fn break_routing(&self) {
        self.connection()
            .await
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
        let page = self.page("/bots", &cookie).await;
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
            let delivery = match &bot.delivery {
                Some(DeliveryTarget::Http { url }) => url.as_str(),
                None => "",
            };
            format!(
                "{} {} {delivery} {} {:?} {} {}",
                bot.id.0,
                bot.name,
                bot.format,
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
async fn the_root_leads_to_the_bots() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    let answer = h.get(&session, "/").await;

    assert_eq!(answer.status, StatusCode::SEE_OTHER);
    assert_eq!(answer.header(LOCATION.as_str()), "/bots");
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
        let request = Request::get("/bots")
            .header(COOKIE, cookie.as_bytes())
            .body(Body::empty())
            .unwrap();

        assert_eq!(h.send(request).await.status, StatusCode::OK, "{cookie}");
    }
    for cookie in ["", "=", ";", "zaporteiro_session", SESSION_COOKIE] {
        assert_sent_to_login(&h.page("/bots", cookie).await, cookie);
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
    assert_sent_to_login(&h.get(&session, "/bots").await, "after logout");
    assert_eq!(h.get(&other, "/bots").await.status, StatusCode::OK);
}

#[tokio::test]
async fn session_expires_after_12_hours() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    h.advance(SignedDuration::from_hours(12) - SignedDuration::from_secs(1));
    assert_eq!(h.get(&session, "/bots").await.status, StatusCode::OK);

    h.advance(SignedDuration::from_secs(1));
    assert_sent_to_login(&h.get(&session, "/bots").await, "after 12 hours");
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
    assert_eq!(h.get(&session, "/bots").await.status, StatusCode::OK);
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
    assert_eq!(h.get(&session, "/bots").await.status, StatusCode::OK);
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

fn assert_field_error(answer: &Answer, path: &str, field: &str, message: &str) {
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

    let (_socket, unreachable) = refusing_port();

    for (base_url, class) in [
        (unreachable, "connect"),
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
            "Enter the WuzAPI token.",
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
    assert!(!answer.body.contains("otate"), "{}", answer.body);
    assert_eq!(h.account("second").await.token.expose(), "typed-token");
    let logs = logged();
    assert!(logs.contains("ERROR"), "{logs}");
    assert_no_secret(&logs);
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
async fn answers_scroll_their_message_into_view() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = h.wuzapi.to_string();
    let page = h.get(&session, "/bots").await;
    assert!(
        page.body
            .contains(r#""swapOverride":"innerHTML show:window:top""#)
    );

    let new_account = account_fields("second", &url, "typed-token", "typed-secret");
    let account = account_fields("", &url, "", "");
    let new_bot = bot_fields("beta", "Beta", "", "canonical");
    let bot = bot_fields("", "Beta", "", "canonical");
    for (path, fields) in [
        ("/accounts", &new_account[..]),
        ("/accounts/second", &account[..]),
        ("/accounts/second/delete", &[]),
        ("/bots", &new_bot[..]),
        ("/bots/beta", &bot[..]),
        ("/bots/beta/token", &[]),
        ("/bots/beta/signing-secret", &[]),
    ] {
        let answer = h.post(&session, path, fields).await;

        assert_eq!(answer.status, StatusCode::OK, "{path}");
        assert_eq!(answer.header("hx-reswap"), "outerHTML show:top", "{path}");
        assert!(answer.body.contains(r#"class="flash""#), "{path}");
    }

    for (path, form) in [
        ("/accounts", "new"),
        ("/accounts/main", "edit-main"),
        ("/bots", "new"),
        ("/bots/alpha", "edit"),
    ] {
        let answer = h.post(&session, path, &[]).await;

        assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert_eq!(
            answer.header("hx-reswap"),
            format!("outerHTML show:#{form}-rejected:top"),
            "{path}"
        );
        let message = format!(r#"id="{form}-rejected""#);
        assert_eq!(answer.body.matches(&message).count(), 1, "{path}");
    }
}

#[tokio::test]
async fn the_account_list_says_which_accounts_are_disabled() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = h.wuzapi.to_string();

    let enabled = h.get(&session, "/accounts").await;
    let rejected = h
        .post(&session, "/accounts/main", &[("base_url", "nope")])
        .await;
    let disabled = h
        .post(&session, "/accounts/main", &[("base_url", &url)])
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
async fn a_login_body_over_4_kib_is_refused() {
    let Some(h) = Harness::start().await else {
        return;
    };

    let within = h.log_in_with(&"a".repeat(4000)).await;
    let over = h.log_in_with(&"a".repeat(4096)).await;

    assert_eq!(within.status, StatusCode::UNAUTHORIZED);
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn only_four_logins_wait_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let Some(h) = Harness::start().await else {
            return;
        };
        let (release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv());
        let mut waiting: Vec<_> = (0..4)
            .map(|_| Box::pin(h.log_in_with("wrong-password-guess")))
            .collect();
        for attempt in &mut waiting {
            tokio::select! {
                biased;
                _ = attempt => panic!("answered while no thread could verify"),
                () = std::future::ready(()) => {}
            }
        }

        let refused = h.log_in_with(PASSWORD).await;

        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            refused
                .body
                .contains("Too many attempts at once. Try again in a moment.")
        );
        assert!(refused.body.contains(r#"name="password""#));
        assert_eq!(refused.header(SET_COOKIE.as_str()), "");

        release.send(()).unwrap();
        for attempt in waiting {
            assert_eq!(attempt.await.status, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(h.log_in_with(PASSWORD).await.status, StatusCode::SEE_OTHER);
    });
}

async fn lock_waited_for(watcher: &Client, table: &str) {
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

#[tokio::test]
async fn a_write_answers_from_what_it_applied() {
    for (table, path) in [("bots", "/bots"), ("accounts", "/accounts")] {
        let Some(h) = Harness::start().await else {
            return;
        };
        let session = h.log_in().await;
        let url = h.wuzapi.to_string();
        let fields = match table {
            "bots" => bot_fields("second", "Second bot", "", "canonical"),
            _ => account_fields("second", &url, "typed-token", "typed-secret"),
        };
        let holder = h.connection().await;
        let renamer = h.connection().await;
        let watcher = h.connection().await;
        holder
            .batch_execute("BEGIN; LOCK TABLE lid_phones IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let rename = format!("ALTER TABLE {table} RENAME TO {table}_gone");

        let (answer, ()) = tokio::join!(h.post(&session, path, &fields), async {
            lock_waited_for(&watcher, "lid_phones").await;
            let (renamed, ()) = tokio::join!(renamer.batch_execute(&rename), async {
                lock_waited_for(&watcher, table).await;
                holder.batch_execute("COMMIT").await.unwrap();
            });
            renamed.unwrap();
        });

        assert_eq!(answer.status, StatusCode::OK, "{table}: {}", answer.body);
        assert!(answer.body.contains("second"), "{table}: {}", answer.body);
        assert_eq!(answer.body.contains("bot-token"), table == "bots");
    }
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
        "That no longer exists. Reload the page.",
    ] {
        assert!(visited.body.contains(part), "{part}: {}", visited.body);
    }
    assert_eq!(swapped.status, StatusCode::NOT_FOUND);
    assert_eq!(
        swapped.body,
        r#"<p class="error card">That no longer exists. Reload the page.</p>"#
    );
}

#[tokio::test]
async fn an_unapplied_write_that_lost_a_secret_says_to_rotate_it() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    h.break_routing().await;
    let created = bot_fields("beta", "Beta", "", "canonical");
    let edited = bot_fields("", "Renamed", "", "canonical");

    for (path, fields, lost) in [
        ("/bots", &created[..], true),
        ("/bots/alpha/token", &[], true),
        ("/bots/alpha/signing-secret", &[], true),
        ("/bots/alpha", &edited[..], false),
        ("/bots/alpha/delete", &[], false),
    ] {
        let answer = h.post(&session, path, fields).await;

        assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert!(answer.body.contains("saved, but it is not applied yet"));
        assert_eq!(
            answer.body.contains("Rotate it again"),
            lost,
            "{path}: {}",
            answer.body
        );
    }
}

#[tokio::test]
async fn buttons_that_write_cannot_be_pressed_twice() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;

    for path in ["/accounts", "/bots/alpha"] {
        let page = h.get(&session, path).await;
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
async fn an_unrouted_method_needs_a_session_too() {
    let Some(h) = Harness::start().await else {
        return;
    };

    for (method, path) in [(Method::PUT, "/bots"), (Method::DELETE, "/bots/alpha")] {
        let answer = h.send(request(method.clone(), path, &[])).await;

        assert_sent_to_login(&answer, &format!("{method} {path}"));
    }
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
    let Some(h) = Harness::start().await else {
        return;
    };
    let session = h.log_in().await;
    let url = h.wuzapi.to_string();
    let fields = account_fields("second", &url, "typed-token", "typed-secret");
    let holder = h.connection().await;
    let watcher = h.connection().await;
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
