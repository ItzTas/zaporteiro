mod accounts;
mod auth;
mod bots;

use std::sync::Arc;

use askama::Template;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request};
use axum::handler::Handler;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{MethodRouter, get, post};
use reqwest::Url;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::{JoinError, spawn};

use crate::app::{AppState, Snapshot};
use crate::secret::Secret;
use crate::store::StoreError;

use self::auth::{Session, Sessions};

const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
     img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

const LOGIN_BODY_LIMIT: usize = 4 * 1024;
const LOGINS_AT_ONCE: usize = 4;

const HX_REDIRECT: HeaderName = HeaderName::from_static("hx-redirect");
const HX_RESWAP: HeaderName = HeaderName::from_static("hx-reswap");

#[derive(Clone)]
struct Admin(Arc<Inner>);

struct Inner {
    state: AppState,
    password_hash: Secret,
    sessions: Sessions,
    logins: Arc<Semaphore>,
    verifying: Arc<Semaphore>,
    writing: Arc<Mutex<()>>,
}

#[derive(Debug, thiserror::Error)]
enum AdminError {
    #[error("not found")]
    NotFound,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the change was saved but could not be applied")]
    NotApplied {
        #[source]
        error: StoreError,
        secret_lost: bool,
    },
    #[error("could not render the page")]
    Render(#[from] askama::Error),
    #[error("a background task did not finish")]
    Interrupted(#[from] JoinError),
}

#[derive(Default)]
struct Frame {
    csrf: Option<String>,
    fragment: bool,
    flash: Option<&'static str>,
}

trait SectionPage: Template {
    fn frame_mut(&mut self) -> &mut Frame;
    fn render_section(&self) -> Result<String, askama::Error>;
}

#[derive(Template)]
#[template(path = "error.html", blocks = ["message"])]
struct ErrorPage {
    frame: Frame,
    message: &'static str,
}

#[derive(Clone, Copy)]
struct Problem(&'static str);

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
    vec![
        page("/", home),
        page("/bots", bots::list),
        action("/bots", bots::create),
        page("/bots/{id}", bots::show),
        action("/bots/{id}", bots::update),
        action("/bots/{id}/delete", bots::delete),
        action("/bots/{id}/token", bots::rotate_token),
        action("/bots/{id}/signing-secret", bots::rotate_signing_secret),
        page("/accounts", accounts::list),
        action("/accounts", accounts::create),
        action("/accounts/{id}", accounts::update),
        action("/accounts/{id}/delete", accounts::delete),
        page("/accounts/{id}/status", accounts::status),
        action("/logout", auth::log_out),
    ]
}

pub(crate) fn router(state: AppState, password_hash: Secret) -> Router {
    let admin = Admin(Arc::new(Inner {
        state,
        password_hash,
        sessions: Sessions::default(),
        logins: Arc::new(Semaphore::new(LOGINS_AT_ONCE)),
        verifying: Arc::new(Semaphore::new(1)),
        writing: Arc::default(),
    }));
    let guarded = routes()
        .into_iter()
        .fold(Router::new(), |router, route| {
            router.route(route.path, route.handler)
        })
        .route_layer(from_fn(auth::require_csrf))
        .route_layer(from_fn(auth::whole_error_pages))
        .route_layer(from_fn_with_state(admin.clone(), auth::require_session));
    let login = Router::new()
        .route("/login", get(auth::login_page).post(auth::log_in))
        .layer(DefaultBodyLimit::max(LOGIN_BODY_LIMIT));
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

impl Admin {
    async fn exclusively(
        &self,
        work: impl Future<Output = Result<Response, AdminError>> + Send + 'static,
    ) -> Result<Response, AdminError> {
        let turn = self.0.writing.clone().lock_owned().await;
        let done = spawn(async move {
            let _turn = turn;
            work.await
        });
        done.await?
    }

    async fn apply(&self) -> Result<Arc<Snapshot>, AdminError> {
        self.0
            .state
            .reload()
            .await
            .map_err(|error| AdminError::NotApplied {
                error,
                secret_lost: false,
            })?;
        Ok(self.0.state.snapshot())
    }

    async fn apply_new_secret(&self) -> Result<Arc<Snapshot>, AdminError> {
        self.apply().await.map_err(AdminError::losing_a_secret)
    }
}

fn is_slug(id: &str) -> bool {
    let allowed = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    (1..=40).contains(&id.len()) && id.bytes().all(allowed)
}

fn http_url(typed: &str) -> Result<Url, &'static str> {
    let url = Url::parse(typed)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .ok_or("Enter an http or https URL, such as http://wuzapi:8080.")?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Remove the user name and password from the URL.");
    }
    Ok(url)
}

async fn home() -> Redirect {
    Redirect::to("/bots")
}

fn render(status: StatusCode, template: &impl Template) -> Result<Response, AdminError> {
    Ok((status, Html(template.render()?)).into_response())
}

fn full_page(mut page: impl SectionPage, session: &Session) -> Result<Response, AdminError> {
    page.frame_mut().csrf = Some(session.csrf().to_owned());
    render(StatusCode::OK, &page)
}

fn saved_section(mut page: impl SectionPage, flash: &'static str) -> Result<Response, AdminError> {
    let frame = page.frame_mut();
    frame.fragment = true;
    frame.flash = Some(flash);
    let reswap = [(HX_RESWAP, "outerHTML show:top")];
    Ok((reswap, Html(page.render_section()?)).into_response())
}

fn rejected_section(mut page: impl SectionPage, form: &str) -> Result<Response, AdminError> {
    page.frame_mut().fragment = true;
    let reswap = [(HX_RESWAP, format!("outerHTML show:#{form}-rejected:top"))];
    let section = Html(page.render_section()?);
    Ok((StatusCode::UNPROCESSABLE_ENTITY, reswap, section).into_response())
}

fn error_page(status: StatusCode, message: &'static str) -> Response {
    let page = ErrorPage {
        frame: Frame::default(),
        message,
    };
    let mut response =
        render(status, &page.as_message()).unwrap_or_else(|_| (status, message).into_response());
    response.extensions_mut().insert(Problem(message));
    response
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

impl AdminError {
    fn losing_a_secret(self) -> Self {
        let AdminError::NotApplied { error, .. } = self else {
            return self;
        };
        AdminError::NotApplied {
            error,
            secret_lost: true,
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let status = StatusCode::INTERNAL_SERVER_ERROR;
        match self {
            AdminError::NotFound => error_page(
                StatusCode::NOT_FOUND,
                "That no longer exists. Reload the page.",
            ),
            AdminError::NotApplied { error, secret_lost } => {
                log_not_applied(&error);
                let message = match secret_lost {
                    true => {
                        "Your change was saved, but it is not applied yet. Check the server log. \
                         The new secret was not shown. Rotate it again to get one you can copy."
                    }
                    false => {
                        "Your change was saved, but it is not applied yet. Check the server log."
                    }
                };
                error_page(status, message)
            }
            error => {
                tracing::error!(%error, "admin request failed");
                error_page(status, "Something went wrong. Check the server log.")
            }
        }
    }
}

fn log_not_applied(error: &StoreError) {
    if let StoreError::InvalidConditions { route, .. } = error {
        tracing::error!(
            route,
            "admin change not applied: a route has conditions that no longer validate"
        );
        return;
    }
    tracing::error!(%error, "admin change saved but not applied");
}
