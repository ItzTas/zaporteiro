mod auth;

use std::sync::Arc;

use askama::Template;
use axum::extract::Request;
use axum::handler::Handler;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use axum::{Extension, Router};
use tokio::sync::Semaphore;
use tokio::task::JoinError;

use crate::app::AppState;
use crate::secret::Secret;

use self::auth::{Session, Sessions};

const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
     img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

#[derive(Clone)]
struct Admin(Arc<Inner>);

struct Inner {
    state: AppState,
    password_hash: Secret,
    sessions: Sessions,
    verifying: Arc<Semaphore>,
}

#[derive(Debug, thiserror::Error)]
enum AdminError {
    #[error("could not render the page")]
    Render(#[from] askama::Error),
    #[error("a background task did not finish")]
    Interrupted(#[from] JoinError),
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage {
    message: &'static str,
}

#[derive(Template)]
#[template(path = "layout.html")]
struct HomePage {
    csrf: Option<String>,
}

pub struct AdminRoute {
    pub method: Method,
    pub path: &'static str,
    handler: MethodRouter<Admin>,
}

fn page<T: 'static>(path: &'static str, handler: impl Handler<T, Admin>) -> AdminRoute {
    AdminRoute {
        method: Method::GET,
        path,
        handler: get(handler),
    }
}

fn action<T: 'static>(path: &'static str, handler: impl Handler<T, Admin>) -> AdminRoute {
    AdminRoute {
        method: Method::POST,
        path,
        handler: post(handler),
    }
}

pub fn routes() -> Vec<AdminRoute> {
    vec![page("/", home), action("/logout", auth::log_out)]
}

pub(crate) fn router(state: AppState, password_hash: Secret) -> Router {
    let admin = Admin(Arc::new(Inner {
        state,
        password_hash,
        sessions: Sessions::default(),
        verifying: Arc::new(Semaphore::new(1)),
    }));
    let guarded = routes()
        .into_iter()
        .fold(Router::new(), |router, route| {
            router.route(route.path, route.handler)
        })
        .route_layer(from_fn(auth::require_csrf))
        .route_layer(from_fn_with_state(admin.clone(), auth::require_session));
    let login = Router::new().route("/login", get(auth::login_page).post(auth::log_in));
    let pages = guarded.merge(login).route_layer(from_fn(security_headers));
    Router::new()
        .route("/static/htmx.min.js", get(htmx))
        .route("/static/admin.css", get(stylesheet))
        .merge(pages)
        .with_state(admin)
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in [
        (CACHE_CONTROL, "no-store"),
        (X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (REFERRER_POLICY, "no-referrer"),
        (CONTENT_SECURITY_POLICY, POLICY),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn home(Extension(session): Extension<Session>) -> Result<Response, AdminError> {
    let csrf = Some(session.csrf().to_owned());
    render(StatusCode::OK, &HomePage { csrf })
}

fn render(status: StatusCode, template: &impl Template) -> Result<Response, AdminError> {
    Ok((status, Html(template.render()?)).into_response())
}

fn error_page(status: StatusCode, message: &'static str) -> Response {
    let page = ErrorPage { message };
    render(status, &page).unwrap_or_else(|_| (status, message).into_response())
}

async fn htmx() -> Response {
    static_file(
        "text/javascript; charset=utf-8",
        include_bytes!("../static/htmx.min.js"),
    )
}

async fn stylesheet() -> Response {
    static_file(
        "text/css; charset=utf-8",
        include_bytes!("../static/admin.css"),
    )
}

fn static_file(content_type: &'static str, body: &'static [u8]) -> Response {
    let headers = [
        (CONTENT_TYPE, HeaderValue::from_static(content_type)),
        (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
    ];
    (headers, body).into_response()
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        tracing::error!(error = %self, "admin request failed");
        error_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong. Check the server log.",
        )
    }
}
