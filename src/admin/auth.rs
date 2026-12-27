use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use askama::Template;
use axum::extract::{Request, State};
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use tokio::sync::OwnedSemaphorePermit;
use tokio::task::spawn_blocking;

use crate::crypto;
use crate::secret::Secret;

use super::{Admin, AdminError, ErrorPage, Frame, HX_REDIRECT, Problem, error_page, render};

const COOKIE_PREFIX: &[u8] = b"zaporteiro_session=";
const SESSION_LIFETIME: SignedDuration = SignedDuration::from_hours(12);
const HX_REQUEST: HeaderName = HeaderName::from_static("hx-request");
const CSRF_HEADER: HeaderName = HeaderName::from_static("x-csrf-token");

#[derive(Clone)]
pub(super) struct Session {
    key: [u8; 32],
    csrf: Secret,
}

impl Session {
    pub(super) fn csrf(&self) -> &str {
        self.csrf.expose()
    }
}

struct Open {
    csrf: Secret,
    expires: Timestamp,
}

#[derive(Default)]
pub(super) struct Sessions(Mutex<HashMap<[u8; 32], Open>>);

impl Sessions {
    fn open(&self, now: Timestamp) -> Secret {
        let id = crypto::new_token();
        let session = Open {
            csrf: crypto::new_token(),
            expires: now + SESSION_LIFETIME,
        };
        let mut sessions = self.locked();
        sessions.retain(|_, open| now < open.expires);
        sessions.insert(crypto::hash_token(id.expose()), session);
        id
    }

    fn find(&self, id: &str, now: Timestamp) -> Option<Session> {
        let key = crypto::hash_token(id);
        let sessions = self.locked();
        let open = sessions.get(&key).filter(|open| now < open.expires)?;
        Some(Session {
            key,
            csrf: open.csrf.clone(),
        })
    }

    fn close(&self, session: &Session) {
        self.locked().remove(&session.key);
    }

    fn locked(&self) -> MutexGuard<'_, HashMap<[u8; 32], Open>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    frame: Frame,
    problem: Option<&'static str>,
}

#[derive(Deserialize)]
pub(super) struct Login {
    #[serde(default)]
    password: String,
}

pub(super) async fn login_page() -> Result<Response, AdminError> {
    login_form(StatusCode::OK, None)
}

pub(super) async fn log_in(
    State(admin): State<Admin>,
    Form(login): Form<Login>,
) -> Result<Response, AdminError> {
    let Ok(place) = admin.0.logins.clone().try_acquire_owned() else {
        let problem = "Too many attempts at once. Try again in a moment.";
        return login_form(StatusCode::SERVICE_UNAVAILABLE, Some(problem));
    };
    if !verify(&admin, login.password, place).await? {
        tracing::warn!("admin login failed");
        let problem = "Wrong password. Try again.";
        return login_form(StatusCode::UNAUTHORIZED, Some(problem));
    }
    let id = admin.0.sessions.open(admin.gate().now());
    let cookie = session_cookie(id.expose(), SESSION_LIFETIME);
    Ok(([(SET_COOKIE, cookie)], Redirect::to("/")).into_response())
}

fn login_form(status: StatusCode, problem: Option<&'static str>) -> Result<Response, AdminError> {
    let page = LoginPage {
        frame: Frame::default(),
        problem,
    };
    render(status, &page)
}

async fn verify(
    admin: &Admin,
    password: String,
    place: OwnedSemaphorePermit,
) -> Result<bool, AdminError> {
    let turn = admin.0.verifying.clone().acquire_owned().await;
    let hash = admin.0.password_hash.clone();
    let verified = spawn_blocking(move || {
        let _held = (place, turn);
        crypto::verify_password(&hash, &password)
    });
    Ok(verified.await?)
}

pub(super) async fn log_out(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
) -> Response {
    admin.0.sessions.close(&session);
    let headers = [
        (HX_REDIRECT, HeaderValue::from_static("/login")),
        (SET_COOKIE, session_cookie("", SignedDuration::ZERO)),
    ];
    (StatusCode::NO_CONTENT, headers).into_response()
}

fn session_cookie(id: &str, lifetime: SignedDuration) -> HeaderValue {
    let cookie = format!(
        "zaporteiro_session={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        lifetime.as_secs()
    );
    HeaderValue::try_from(cookie).expect("a base64url id makes a valid header")
}

fn session_of(admin: &Admin, headers: &HeaderMap) -> Option<Session> {
    let now = admin.gate().now();
    headers
        .get_all(COOKIE)
        .iter()
        .flat_map(|header| header.as_bytes().split(|byte| *byte == b';'))
        .filter_map(|pair| pair.trim_ascii().strip_prefix(COOKIE_PREFIX))
        .filter_map(|id| str::from_utf8(id).ok())
        .find_map(|id| admin.0.sessions.find(id, now))
}

pub(super) async fn require_session(
    State(admin): State<Admin>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(session) = session_of(&admin, request.headers()) else {
        return signed_out(request.headers());
    };
    request.extensions_mut().insert(session);
    next.run(request).await
}

fn signed_out(headers: &HeaderMap) -> Response {
    if headers.contains_key(HX_REQUEST) {
        return (StatusCode::UNAUTHORIZED, [(HX_REDIRECT, "/login")]).into_response();
    }
    Redirect::to("/login").into_response()
}

pub(super) async fn whole_error_pages(
    Extension(session): Extension<Session>,
    request: Request,
    next: Next,
) -> Response {
    if request.headers().contains_key(HX_REQUEST) {
        return next.run(request).await;
    }
    let response = next.run(request).await;
    let Some(&Problem(message)) = response.extensions().get() else {
        return response;
    };
    let frame = Frame {
        csrf: Some(session.csrf().to_owned()),
        ..Frame::default()
    };
    let message = message.strip_suffix(" Reload the page.").map_or(
        message,
        |_| "That does not exist. It may have been deleted.",
    );
    let page = ErrorPage { frame, message };
    match render(response.status(), &page) {
        Ok(whole) => whole,
        Err(error) => error.into_response(),
    }
}

pub(super) async fn require_csrf(
    Extension(session): Extension<Session>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }
    let expected = crypto::hash_token(session.csrf());
    let matches = request
        .headers()
        .get(CSRF_HEADER)
        .and_then(|sent| sent.to_str().ok())
        .is_some_and(|sent| crypto::same_hash(&crypto::hash_token(sent), &expected));
    if !matches {
        return error_page(
            StatusCode::FORBIDDEN,
            "This page is out of date. Reload it and try again.",
        );
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_a_session_drops_the_expired_ones() {
        let sessions = Sessions::default();
        let start = Timestamp::UNIX_EPOCH;
        sessions.open(start);
        sessions.open(start + SignedDuration::from_hours(1));

        sessions.open(start + SESSION_LIFETIME);

        assert_eq!(sessions.locked().len(), 2);
    }
}
