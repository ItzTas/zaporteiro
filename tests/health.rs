#[path = "support/db.rs"]
mod db;

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use zaporteiro::app::{AppState, DownloadSettings, router};
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::journal::Journal;
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::secret::Secret;
use zaporteiro::timestamp::system_clock;

use db::TestDb;

const LIMITS: Limits = Limits {
    command: Duration::from_secs(10),
    media: Duration::from_secs(30),
    answer_bytes: 64 * 1024 * 1024,
};

#[tokio::test]
async fn healthz_answers_ok() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let store = Arc::new(db.store().await);
    let clock = system_clock();
    let dispatcher = Dispatcher::new(
        Journal::start(store.clone()),
        Deliveries::new(HttpDelivery::new(
            reqwest::Client::new(),
            Duration::from_secs(5),
        )),
        clock.clone(),
        QueueSettings::default(),
    );
    let state = AppState::new(
        store,
        dispatcher,
        Providers::new(reqwest::Client::new(), LIMITS),
        clock,
        DownloadSettings::default(),
    );
    let request = Request::get("/healthz").body(Body::empty()).unwrap();

    let response = router(state, Secret::new(String::new()))
        .oneshot(request)
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], b"ok");
}
