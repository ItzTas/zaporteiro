#[path = "support/db.rs"]
mod db;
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
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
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
    _db: TestDb,
    store: Arc<Store>,
    app: Router,
    now: Arc<Mutex<Timestamp>>,
    _requests: UnboundedReceiver<Request<String>>,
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
            FakeWuzApiServer::start(|_, _| std::future::ready((StatusCode::OK, String::new())))
                .await;
        store.upsert_account(&account(base_url)).await.unwrap();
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
        timeout(BOUND, state.reload())
            .await
            .expect("timed out: the reload")
            .unwrap();
        let app = router(state, Secret::new(PASSWORD_HASH.to_owned()));
        Some(Self {
            _db: db,
            store,
            app,
            now,
            _requests: requests,
        })
    }

    fn advance(&self, by: SignedDuration) {
        let mut now = self.now.lock().unwrap();
        *now = now.checked_add(by).unwrap();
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
