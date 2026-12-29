mod accounts;
mod activity;
mod auth;
mod bots;
mod chat_choice;
mod chats;
mod direct;
mod gate;
mod grant_list;
mod grants;
mod input;
mod moment;
mod people;
mod picker;
mod raw_permissions;
mod route_form;
mod route_list;
mod routes;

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
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use tokio::sync::Semaphore;
use tokio::task::JoinError;

use crate::app::AppState;
use crate::model::Account;
use crate::secret::Secret;
use crate::store::StoreError;

use self::auth::{Session, Sessions};
use self::chats::{Chats, Groups, cached_names};
use self::gate::Gate;

const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
     img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

const LOGIN_BODY_LIMIT: usize = 4 * 1024;
const LOGINS_AT_ONCE: usize = 4;

const HX_REDIRECT: HeaderName = HeaderName::from_static("hx-redirect");
const HX_REQUEST: HeaderName = HeaderName::from_static("hx-request");
const HX_RESWAP: HeaderName = HeaderName::from_static("hx-reswap");
const HX_RETARGET: HeaderName = HeaderName::from_static("hx-retarget");

#[derive(Clone)]
struct Admin(Arc<Inner>);

struct Inner {
    gate: Gate,
    chats: Chats,
    password_hash: Secret,
    sessions: Sessions,
    logins: Arc<Semaphore>,
    verifying: Arc<Semaphore>,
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
        lost: Lost,
    },
    #[error("the database did not answer a change")]
    Unanswered {
        #[source]
        error: StoreError,
        lost: Lost,
    },
    #[error("could not render the page")]
    Render(#[from] askama::Error),
    #[error("a background task did not finish")]
    Interrupted(#[from] JoinError),
}

#[derive(Clone, Copy, Debug)]
enum Lost {
    Nothing,
    OneSecret,
    BothSecrets,
}

impl Lost {
    fn unanswered_message(self) -> &'static str {
        match self {
            Lost::Nothing => {
                "The database did not answer, so the router does not know whether your change was \
                 saved. It keeps trying to load what the database holds."
            }
            Lost::OneSecret => {
                "The database did not answer, so the router does not know whether your change was \
                 saved. It keeps trying to load what the database holds. If it was saved, the new \
                 secret was not shown. Rotate it again to get one you can copy."
            }
            Lost::BothSecrets => {
                "The database did not answer, so the router does not know whether your change was \
                 saved. It keeps trying to load what the database holds. If it was saved, the new \
                 token and signing secret were not shown. Rotate both to get ones you can copy."
            }
        }
    }

    fn message(self) -> &'static str {
        match self {
            Lost::Nothing => {
                "Your change was saved, but it is not applied yet. The router keeps trying to \
                 apply it."
            }
            Lost::OneSecret => {
                "Your change was saved, but it is not applied yet. The router keeps trying to \
                 apply it. The new secret was not shown. Rotate it again to get one you can copy."
            }
            Lost::BothSecrets => {
                "Your change was saved, but it is not applied yet. The router keeps trying to \
                 apply it. The new token and signing secret were not shown. Rotate both to get \
                 ones you can copy."
            }
        }
    }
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
        page("/", routes::list),
        page("/accounts/{id}/routes", routes::of_account),
        action("/accounts/{id}/routes", routes::create),
        page("/accounts/{id}/routes/new", routes::new),
        page("/accounts/{id}/chats", picker::options),
        page("/routes/{id}", routes::show),
        action("/routes/{id}", routes::update),
        action("/routes/{id}/enabled", routes::enable),
        action("/routes/{id}/delete", routes::delete),
        page("/grants", grants::list),
        page("/accounts/{id}/grants", grants::of_account),
        page("/accounts/{id}/grants/{bot}", grants::show),
        action("/accounts/{id}/grants/{bot}", grants::add),
        page("/accounts/{id}/grants/{bot}/list", grants::names),
        action("/accounts/{id}/grants/{bot}/remove", grants::remove),
        action("/accounts/{id}/grants/{bot}/raw", raw_permissions::save),
        page("/accounts/{id}/grants/{bot}/direct", direct::names),
        action("/accounts/{id}/grants/{bot}/direct", direct::save),
        action("/accounts/{id}/grants/{bot}/direct/remove", direct::remove),
        action("/accounts/{id}/grants/{bot}/direct/end", direct::end),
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
        page("/accounts/{id}/unmatched", activity::unmatched),
        page("/activity", activity::overview),
        page("/activity/{bot}", activity::deliveries),
        page("/activity/{bot}/list", activity::delivery_list),
        action("/logout", auth::log_out),
    ]
}

pub(crate) fn router(state: AppState, password_hash: Secret) -> Router {
    let admin = Admin(Arc::new(Inner {
        gate: Gate::new(state),
        chats: Chats::default(),
        password_hash,
        sessions: Sessions::default(),
        logins: Arc::new(Semaphore::new(LOGINS_AT_ONCE)),
        verifying: Arc::new(Semaphore::new(1)),
    }));
    let guarded = routes()
        .into_iter()
        .fold(Router::new(), |router, route| {
            router.route(route.path, route.handler)
        })
        .route_layer(from_fn(auth::require_csrf))
        .route_layer(from_fn(errors_of_a_load_stay_in_place))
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

async fn errors_of_a_load_stay_in_place(request: Request, next: Next) -> Response {
    let load = request.method() == Method::GET && request.headers().contains_key(HX_REQUEST);
    let mut response = next.run(request).await;
    let status = response.status();
    if load && (status.is_client_error() || status.is_server_error()) {
        let headers = response.headers_mut();
        headers.insert(HX_RETARGET, HeaderValue::from_static("this"));
        headers.insert(HX_RESWAP, HeaderValue::from_static("outerHTML"));
    }
    response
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
    fn gate(&self) -> &Gate {
        &self.0.gate
    }

    fn chats(&self) -> &Chats {
        &self.0.chats
    }
}

fn render(status: StatusCode, template: &impl Template) -> Result<Response, AdminError> {
    Ok((status, Html(template.render()?)).into_response())
}

fn section_per_account<S>(
    admin: &Admin,
    session: &Session,
    mut accounts: Vec<Account>,
    section: impl Fn(&Account, Option<Groups>) -> S,
) -> (Frame, Vec<S>) {
    accounts.sort_by(|one, other| one.id.cmp(&other.id));
    let sections = accounts
        .iter()
        .map(|account| section(account, cached_names(admin, &account.id)))
        .collect();
    let frame = Frame {
        csrf: Some(session.csrf().to_owned()),
        ..Frame::default()
    };
    (frame, sections)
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
    fn losing(self, lost: Lost) -> Self {
        match self {
            AdminError::NotApplied { error, .. } => AdminError::NotApplied { error, lost },
            AdminError::Unanswered { error, .. } => AdminError::Unanswered { error, lost },
            other => other,
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let status = StatusCode::INTERNAL_SERVER_ERROR;
        match self {
            AdminError::NotFound => {
                let mut response = error_page(
                    StatusCode::NOT_FOUND,
                    "That no longer exists. Reload the page.",
                );
                let direct = Problem("That does not exist. It may have been deleted.");
                response.extensions_mut().insert(direct);
                response
            }
            AdminError::NotApplied { error, lost } => {
                log_not_applied(&error);
                error_page(status, lost.message())
            }
            AdminError::Unanswered { error, lost } => {
                tracing::error!(%error, "the database did not answer an admin change");
                error_page(status, lost.unanswered_message())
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
