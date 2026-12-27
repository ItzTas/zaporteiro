use axum::http::StatusCode;
use zaporteiro::model::ChatId;
use zaporteiro::rules::{ChatMatcher, Route};

use crate::admin_harness::{Answer, Harness, Session};
use crate::form_reader::unescaped;

pub const GROUP: &str = "120363000000000006@g.us";
pub const CREATE: &str = "/accounts/main/routes";

pub type Fields<'a> = Vec<(&'a str, &'a str)>;

impl Harness {
    pub async fn routes(&self) -> Vec<Route> {
        self.store.routes().await.unwrap()
    }

    pub async fn only_route(&self) -> Route {
        let mut routes = self.routes().await;
        assert_eq!(routes.len(), 1);
        routes.remove(0)
    }

    pub async fn stored_with_routes(&self) -> Vec<String> {
        let routes = self.routes().await;
        let routes = routes.iter().map(|route| {
            format!(
                "{} {} {:?} {:?} {:?} {}",
                route.id.0,
                route.account.0,
                route.matcher,
                route.conditions.source(),
                route.bots,
                route.enabled
            )
        });
        self.stored().await.into_iter().chain(routes).collect()
    }

    pub async fn create(&self, session: &Session, fields: &[(&str, &str)]) -> String {
        let answer = self.post(session, CREATE, fields).await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        answer.header("hx-push-url").to_owned()
    }
}

pub fn route_of<'a>(matcher: &'a str, more: &[(&'a str, &'a str)]) -> Fields<'a> {
    let mut fields = vec![("matcher", matcher), ("bot", "alpha"), ("enabled", "on")];
    fields.extend_from_slice(more);
    fields
}

pub fn group_route<'a>(more: &[(&'a str, &'a str)]) -> Fields<'a> {
    let mut fields = route_of("chat", &[("kind", "message"), ("chat", GROUP)]);
    fields.extend_from_slice(more);
    fields
}

pub fn assert_error(answer: &Answer, field: &str, message: &str) {
    let error = format!("route-{field}-error");
    let id = format!(r#" id="route-{field}""#);
    let tag = answer
        .body
        .split('<')
        .find(|tag| tag.contains(&id))
        .unwrap_or_else(|| panic!("there is a {field} field: {}", answer.body));
    assert!(tag.contains(&error), "{field}: {tag}");
    let shown = answer
        .body
        .split('<')
        .find(|tag| tag.contains(&format!(r#"id="{error}""#)))
        .unwrap_or_else(|| panic!("{field} shows its error: {}", answer.body));
    assert!(unescaped(shown).contains(message), "{field}: {shown}");
}

pub fn chat(id: &str) -> ChatMatcher {
    ChatMatcher::Chat(ChatId(id.to_owned()))
}
