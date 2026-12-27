use std::sync::Arc;

use axum::http::StatusCode;
use jiff::Timestamp;
use reqwest::Url;
use serde_json::json;
use zaporteiro::crypto::hash_token;
use zaporteiro::delivery::queue::QueueSettings;
use zaporteiro::model::{Account, AccountId, Bot, BotId, Format, ProviderKind};
use zaporteiro::secret::Secret;
use zaporteiro::timestamp::Clock;

use crate::admin_harness::Harness;
use crate::db::TestDb;
use crate::fake_wuzapi_server::FakeWuzApiServer;

pub fn account(base_url: Url) -> Account {
    Account {
        id: AccountId("main".to_owned()),
        provider: ProviderKind::WuzApi,
        base_url,
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled: true,
    }
}

pub fn bot() -> Bot {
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

pub fn wuzapi(path: &str) -> (StatusCode, String) {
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

impl Harness {
    pub async fn start() -> Option<Self> {
        let now = Timestamp::now();
        Self::with_clock(Arc::new(move || now)).await
    }

    pub async fn with_clock(clock: Clock) -> Option<Self> {
        let db = TestDb::create().await?;
        Some(Self::on(db, clock).await)
    }

    pub async fn on(db: TestDb, clock: Clock) -> Self {
        Self::seeded(db, clock, QueueSettings::default()).await
    }

    pub async fn seeded(db: TestDb, clock: Clock, queue: QueueSettings) -> Self {
        let harness = Self::empty(db, clock, queue).await;
        let (base_url, _) =
            FakeWuzApiServer::start(|path, _| std::future::ready(wuzapi(path))).await;
        harness
            .store
            .upsert_account(&account(base_url))
            .await
            .unwrap();
        harness.store.upsert_bot(&bot()).await.unwrap();
        harness.reload().await;
        harness
    }
}
