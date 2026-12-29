#[path = "support/admin_harness.rs"]
mod admin_harness;
#[path = "support/admin_seed.rs"]
mod admin_seed;
#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/form_reader.rs"]
mod form_reader;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/movable_clock.rs"]
mod movable_clock;
#[path = "support/unescape.rs"]
mod unescape;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE};
use axum::http::{Method, Request, StatusCode};
use jiff::{SignedDuration, Timestamp};
use zaporteiro::admin::routes;
use zaporteiro::direct::DirectPermission;
use zaporteiro::envelope::EventKind;
use zaporteiro::model::{AccountId, BotId, ChatId};
use zaporteiro::rules::{ChatMatcher, Conditions, RawOperation, RawPermission, SendGrant};
use zaporteiro::store::NewRoute;
use zaporteiro::store::direct::SessionRequest;

use admin_harness::{Answer, Harness, PASSWORD, request};
use form_reader::{attribute, forms};
use log_capture::logged;
use movable_clock::movable_clock;

const SESSION_COOKIE: &str = "zaporteiro_session=";
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     connect-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; \
     frame-ancestors 'none'";

fn every_route() -> Vec<(Method, String)> {
    let routes: Vec<(Method, String)> = routes()
        .into_iter()
        .map(|route| {
            let id = match route.path.split('/').nth(1) {
                Some("bots") => "alpha",
                Some("routes") => "1",
                _ => "main",
            };
            let path = route.path.replace("{id}", id).replace("{bot}", "alpha");
            (route.method, path)
        })
        .collect();
    assert!(routes.iter().any(|(method, _)| method == Method::GET));
    assert!(routes.iter().any(|(method, _)| method == Method::POST));
    for path in [
        "/grants",
        "/accounts/main/grants/alpha/raw",
        "/activity",
        "/activity/alpha/list",
        "/accounts/main/unmatched",
    ] {
        assert!(routes.iter().any(|(_, listed)| listed == path), "{path}");
    }
    routes
}

fn assert_sent_to_login(answer: &Answer, context: &str) {
    assert_eq!(answer.status, StatusCode::SEE_OTHER, "{context}");
    assert_eq!(answer.header(LOCATION.as_str()), "/login", "{context}");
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
        let request = Request::get("/bots")
            .header(COOKIE, cookie.as_bytes())
            .body(Body::empty())
            .unwrap();

        assert_eq!(h.send(request).await.status, StatusCode::OK, "{cookie}");
    }
    for cookie in ["", "=", ";", "zaporteiro_session", SESSION_COOKIE] {
        assert_sent_to_login(&h.page("/bots", cookie).await, cookie);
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
    assert_sent_to_login(&h.get(&session, "/bots").await, "after logout");
    assert_eq!(h.get(&other, "/bots").await.status, StatusCode::OK);
}

#[tokio::test]
async fn session_expires_after_12_hours() {
    let (clock, advance) = movable_clock();
    let Some(h) = Harness::with_clock(clock).await else {
        return;
    };
    let session = h.log_in().await;

    advance(SignedDuration::from_hours(12) - SignedDuration::from_secs(1));
    assert_eq!(h.get(&session, "/bots").await.status, StatusCode::OK);

    advance(SignedDuration::from_secs(1));
    assert_sent_to_login(&h.get(&session, "/bots").await, "after 12 hours");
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
    assert_eq!(h.get(&session, "/bots").await.status, StatusCode::OK);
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
    assert_eq!(h.get(&session, "/bots").await.status, StatusCode::OK);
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

#[tokio::test]
async fn a_login_body_over_4_kib_is_refused() {
    let Some(h) = Harness::start().await else {
        return;
    };

    let within = h.log_in_with(&"a".repeat(4000)).await;
    let over = h.log_in_with(&"a".repeat(4096)).await;

    assert_eq!(within.status, StatusCode::UNAUTHORIZED);
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn only_four_logins_wait_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let Some(h) = Harness::start().await else {
            return;
        };
        let (release, held) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || held.recv());
        let mut waiting: Vec<_> = (0..4)
            .map(|_| Box::pin(h.log_in_with("wrong-password-guess")))
            .collect();
        for attempt in &mut waiting {
            tokio::select! {
                biased;
                _ = attempt => panic!("answered while no thread could verify"),
                () = std::future::ready(()) => {}
            }
        }

        let refused = h.log_in_with(PASSWORD).await;

        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            refused
                .body
                .contains("Too many attempts at once. Try again in a moment.")
        );
        assert!(refused.body.contains(r#"name="password""#));
        assert_eq!(refused.header(SET_COOKIE.as_str()), "");

        release.send(()).unwrap();
        for attempt in waiting {
            assert_eq!(attempt.await.status, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(h.log_in_with(PASSWORD).await.status, StatusCode::SEE_OTHER);
    });
}

#[tokio::test]
async fn an_unrouted_method_needs_a_session_too() {
    let Some(h) = Harness::start().await else {
        return;
    };

    for (method, path) in [(Method::PUT, "/bots"), (Method::DELETE, "/bots/alpha")] {
        let answer = h.send(request(method.clone(), path, &[])).await;

        assert_sent_to_login(&answer, &format!("{method} {path}"));
    }
}

fn posted_to(page: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for form in forms(page) {
        let opening = form.split('>').next().unwrap();
        if attribute(opening, "method").as_deref() != Some("post") {
            continue;
        }
        let action = attribute(opening, "action")
            .unwrap_or_else(|| panic!("the form has an action: {opening}"));
        if let Some(sent_to) = attribute(opening, "hx-post") {
            assert_eq!(action, sent_to, "{opening}");
        }
        targets.push(action);
    }
    let tags = page.split('<').map(|tag| tag.split('>').next().unwrap());
    targets.extend(tags.filter_map(|tag| attribute(tag, "hx-post")));
    targets
}

#[tokio::test]
async fn every_form_posts_to_an_admin_route() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let account = AccountId("main".to_owned());
    let bot = BotId("alpha".to_owned());
    let chat = ChatMatcher::Chat(ChatId("120363000000000000@g.us".to_owned()));
    let conditions = Conditions {
        kinds: Some([EventKind::Message].into()),
        ..Conditions::default()
    };
    let route = NewRoute {
        account: account.clone(),
        matcher: chat.clone(),
        conditions: conditions.validate().unwrap(),
        bots: [bot.clone()].into(),
        enabled: true,
    };
    h.store.insert_route(route).await.unwrap();
    let grant = SendGrant {
        bot: bot.clone(),
        account: account.clone(),
        matcher: chat,
    };
    h.store.insert_grant(&grant).await.unwrap();
    let permission = RawPermission {
        bot: bot.clone(),
        account: account.clone(),
        operations: [RawOperation("GET /user/contacts".to_owned())].into(),
    };
    h.store.set_raw_permission(&permission).await.unwrap();
    let group = ChatId("120363000000000000@g.us".to_owned());
    let permission = DirectPermission {
        bot: bot.clone(),
        account: account.clone(),
        group: group.clone(),
        minutes: 60,
    };
    h.store.set_direct_permission(&permission).await.unwrap();
    let game = SessionRequest {
        bot,
        account,
        name: "game".to_owned(),
        group,
        people: vec![ChatId("5500000000000@s.whatsapp.net".to_owned())],
        wanted: None,
    };
    h.store
        .open_direct_session(&game, Timestamp::now())
        .await
        .unwrap();
    h.reload().await;
    let session = h.log_in().await;
    let posts: BTreeSet<String> = every_route()
        .into_iter()
        .filter(|(method, _)| *method == Method::POST)
        .map(|(_, path)| path)
        .collect();

    let mut reached = BTreeSet::new();
    for (method, path) in every_route() {
        if method != Method::GET {
            continue;
        }
        let query = match path.ends_with("/chats") {
            true => "?prefix=grant",
            false => "",
        };
        let page = h.get(&session, &format!("{path}{query}")).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
        for target in posted_to(&page.body) {
            assert!(posts.contains(&target), "{path} posts to {target}");
            reached.insert(target);
        }
    }
    assert_eq!(reached, posts);
}
