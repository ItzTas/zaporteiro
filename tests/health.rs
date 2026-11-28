use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use zaporteiro::app::{AppState, router};

#[tokio::test]
async fn healthz_answers_ok() {
    let request = Request::get("/healthz").body(Body::empty()).unwrap();

    let response = router(AppState).oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], b"ok");
}
