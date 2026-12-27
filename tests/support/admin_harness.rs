use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use reqwest::Url;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, DownloadSettings, router};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::journal::Journal;
use zaporteiro::model::DeliveryTarget;
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::secret::Secret;
use zaporteiro::store::Store;
use zaporteiro::timestamp::Clock;

use crate::db::TestDb;
use crate::log_capture::capture_logs;

pub const BOUND: Duration = Duration::from_secs(10);
const LIMITS: Limits = Limits {
    command: BOUND,
    media: BOUND,
    answer_bytes: 64 * 1024 * 1024,
};
pub const PASSWORD: &str = "example-admin-password";
const PASSWORD_HASH: &str =
    "$argon2id$v=19$m=8,t=1,p=1$ZXhhbXBsZS1zYWx0$+tOXfsF0tzzRzjDW3JYfudYP45pR7HDK273+GuaAjWs";
pub const CSRF_MARKER: &str = r#"hx-headers='{"X-CSRF-Token":""#;

pub struct Harness {
    _db: TestDb,
    pub store: Arc<Store>,
    state: AppState,
    app: Router,
}

pub struct Session {
    pub cookie: String,
    pub csrf: String,
}

pub struct Answer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Answer {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map_or("", |value| value.to_str().unwrap())
    }
}

fn form(fields: &[(&str, &str)]) -> String {
    let mut url: Url = "http://form.invalid/".parse().unwrap();
    url.query_pairs_mut().extend_pairs(fields);
    url.query().unwrap_or_default().to_owned()
}

pub fn request(method: Method, path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::empty()).unwrap()
}

impl Harness {
    pub async fn empty(db: TestDb, clock: Clock, queue: QueueSettings) -> Self {
        let store = db.store().await;
        Self::with_store(db, store, clock, queue).await
    }

    pub async fn with_store(db: TestDb, store: Store, clock: Clock, queue: QueueSettings) -> Self {
        capture_logs();
        let store = Arc::new(store);
        let dispatcher = Dispatcher::new(
            Journal::start(store.clone()),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
            clock.clone(),
            queue,
        );
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), LIMITS),
            clock,
            DownloadSettings::default(),
        );
        let app = router(state.clone(), Secret::new(PASSWORD_HASH.to_owned()));
        let harness = Self {
            _db: db,
            store,
            state,
            app,
        };
        harness.reload().await;
        harness
    }

    pub async fn reload(&self) {
        timeout(BOUND, self.state.reload())
            .await
            .expect("timed out: the reload")
            .unwrap();
    }

    pub async fn send(&self, request: Request<Body>) -> Answer {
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

    pub async fn log_in_with(&self, password: &str) -> Answer {
        let request = Request::post("/login")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form(&[("password", password)])))
            .unwrap();
        self.send(request).await
    }

    pub async fn log_in(&self) -> Session {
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

    pub async fn page(&self, path: &str, cookie: &str) -> Answer {
        self.send(request(Method::GET, path, &[(COOKIE.as_str(), cookie)]))
            .await
    }

    pub async fn get(&self, session: &Session, path: &str) -> Answer {
        self.page(path, &session.cookie).await
    }

    pub async fn post_with(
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

    pub async fn post(&self, session: &Session, path: &str, fields: &[(&str, &str)]) -> Answer {
        self.post_with(&session.cookie, Some(&session.csrf), path, fields)
            .await
    }

    pub async fn stored(&self) -> Vec<String> {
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
