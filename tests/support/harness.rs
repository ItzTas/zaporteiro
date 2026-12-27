use std::future::{Future, Ready, ready};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use reqwest::Url;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use zaporteiro::app::{AppState, DownloadSettings, router};
use zaporteiro::crypto::hash_token;
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::journal::Journal;
use zaporteiro::model::{Account, AccountId, Bot, BotId, ChatId, Format, ProviderKind};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::rules::{ChatMatcher, SendGrant};
use zaporteiro::secret::Secret;
use zaporteiro::store::Store;
use zaporteiro::timestamp::system_clock;

use crate::db::TestDb;
use crate::fake_wuzapi_server::FakeWuzApiServer;

pub const BOUND: Duration = Duration::from_secs(10);
pub const LIMITS: Limits = Limits {
    command: BOUND,
    media: BOUND,
    answer_bytes: 64 * 1024 * 1024,
};

pub type Answer = fn(&str, &str) -> (StatusCode, String);

pub fn account(id: &str, base_url: Url) -> Account {
    Account {
        id: AccountId(id.to_owned()),
        provider: ProviderKind::WuzApi,
        base_url,
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled: true,
    }
}

pub fn bot(id: &str, enabled: bool) -> Bot {
    Bot {
        id: BotId(id.to_owned()),
        name: format!("{id} bot"),
        delivery: None,
        format: Format::Canonical,
        token_hash: hash_token(&format!("{id}-token")),
        signing_secret: Secret::new(format!("{id}-signing")),
        enabled,
    }
}

pub struct Harness {
    _db: TestDb,
    pub store: Arc<Store>,
    state: AppState,
    pub app: Router,
    requests: UnboundedReceiver<Request<String>>,
}

impl Harness {
    pub async fn answering(answer: Answer) -> Option<Self> {
        let respond = move |path: &str, body: &str| -> Ready<(StatusCode, String)> {
            ready(answer(path, body))
        };
        Self::serving(respond, LIMITS).await
    }

    pub async fn serving<A>(
        respond: impl Fn(&str, &str) -> A + Send + Sync + 'static,
        limits: Limits,
    ) -> Option<Self>
    where
        A: Future<Output = (StatusCode, String)> + Send + 'static,
    {
        Self::serving_with(respond, limits, DownloadSettings::default()).await
    }

    pub async fn serving_with<A>(
        respond: impl Fn(&str, &str) -> A + Send + Sync + 'static,
        limits: Limits,
        downloads: DownloadSettings,
    ) -> Option<Self>
    where
        A: Future<Output = (StatusCode, String)> + Send + 'static,
    {
        let db = TestDb::create().await?;
        let store = Arc::new(db.store().await);
        let (base_url, requests) = FakeWuzApiServer::start(respond).await;
        store
            .upsert_account(&account("main", base_url.clone()))
            .await
            .unwrap();
        store.upsert_bot(&bot("alpha", true)).await.unwrap();
        let clock = system_clock();
        let dispatcher = Dispatcher::new(
            Journal::start(store.clone()),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
            clock.clone(),
            QueueSettings::default(),
        );
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), limits),
            clock,
            downloads,
        );
        let app = router(state.clone(), Secret::new(String::new()));
        Some(Self {
            _db: db,
            store,
            state,
            app,
            requests,
        })
    }

    pub async fn grant(&self, chat: &str) {
        self.grant_matching(ChatMatcher::Chat(ChatId(chat.to_owned())))
            .await;
    }

    pub async fn grant_matching(&self, matcher: ChatMatcher) {
        self.store
            .insert_grant(&SendGrant {
                bot: BotId("alpha".to_owned()),
                account: AccountId("main".to_owned()),
                matcher,
            })
            .await
            .unwrap();
    }

    pub async fn reload(&self) {
        timeout(BOUND, self.state.reload())
            .await
            .expect("timed out: the reload")
            .unwrap();
    }

    pub fn saw_nothing(&mut self) {
        assert!(
            self.requests.try_recv().is_err(),
            "WuzAPI received an unexpected request"
        );
    }

    pub fn received(&mut self, method: Method, path: &str) -> Request<String> {
        let request = self.requests.try_recv().expect("WuzAPI received a request");
        assert_eq!(request.method(), method);
        assert_eq!(request.uri().path(), format!("/api{path}"));
        assert_eq!(request.headers()["token"], "provider-token");
        self.saw_nothing();
        request
    }

    pub fn posted(&mut self, path: &str) -> Value {
        let request = self.received(Method::POST, path);
        assert_eq!(request.headers()["content-type"], "application/json");
        serde_json::from_str(request.body()).unwrap()
    }
}
