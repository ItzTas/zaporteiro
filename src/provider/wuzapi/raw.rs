use std::fmt;

use axum::http::Method;
use reqwest::Url;
use serde::de::{Deserializer as _, IgnoredAny, MapAccess, Visitor};
use serde_json::{Map, Value, json};

use crate::model::ChatId;
use crate::provider::{ProviderError, RawAnswer, RawTarget};
use crate::rules::RawOperation;

const JID_PARAMETER: &str = "{jid}";
const NOT_CANONICAL: &str = "a chat id is not complete and canonical";
const NOT_AN_OBJECT: &str = "the body is not one JSON object";
const NOT_ONE_CHAT: &str =
    "the chat must be named exactly once, as a string, spelled as documented";

#[derive(Clone, Copy)]
enum ChatSource {
    Body(&'static str),
    Query(&'static str),
    LookedUp,
    Nowhere,
}

#[derive(Clone, Copy)]
enum AnswerRule {
    Unchanged,
    GrantedGroups,
    SessionState,
}

struct Operation {
    name: &'static str,
    chat: ChatSource,
    answer: AnswerRule,
    media: bool,
}

const fn operation(name: &'static str, chat: ChatSource) -> Operation {
    Operation {
        name,
        chat,
        answer: AnswerRule::Unchanged,
        media: false,
    }
}

impl Operation {
    const fn media(mut self) -> Self {
        self.media = true;
        self
    }

    const fn answering(mut self, answer: AnswerRule) -> Self {
        self.answer = answer;
        self
    }
}

const PHONE: ChatSource = ChatSource::Body("Phone");

const OPERATIONS: [Operation; 27] = [
    operation("POST /chat/send/raw", PHONE),
    operation("POST /chat/send/text", PHONE),
    operation("POST /chat/send/image", PHONE).media(),
    operation("POST /chat/send/audio", PHONE).media(),
    operation("POST /chat/send/video", PHONE).media(),
    operation("POST /chat/send/document", PHONE).media(),
    operation("POST /chat/send/sticker", PHONE).media(),
    operation("POST /chat/send/contact", PHONE),
    operation("POST /chat/send/edit", PHONE),
    operation("POST /chat/react", PHONE),
    operation("POST /chat/presence", PHONE),
    operation("POST /chat/delete", PHONE),
    operation("POST /chat/send/poll", ChatSource::Body("group")),
    operation("POST /chat/pin", ChatSource::Body("Chat")),
    operation(
        "POST /group/updateparticipants",
        ChatSource::Body("GroupJID"),
    ),
    operation("GET /group/info", ChatSource::Query("groupJID")),
    operation("GET /group/list", ChatSource::Nowhere).answering(AnswerRule::GrantedGroups),
    operation("POST /user/info", ChatSource::Nowhere),
    operation("POST /user/avatar", ChatSource::Nowhere),
    operation("POST /chat/downloadimage", ChatSource::Nowhere).media(),
    operation("POST /chat/downloadvideo", ChatSource::Nowhere).media(),
    operation("POST /chat/downloadaudio", ChatSource::Nowhere).media(),
    operation("POST /chat/downloaddocument", ChatSource::Nowhere).media(),
    operation("POST /chat/downloadsticker", ChatSource::Nowhere).media(),
    operation("GET /session/status", ChatSource::Nowhere).answering(AnswerRule::SessionState),
    operation("GET /user/lid/{jid}", ChatSource::LookedUp),
    operation("GET /user/contacts", ChatSource::Nowhere),
];

pub struct RawCall {
    operation: &'static Operation,
    method: Method,
    jid: Option<ChatId>,
}

impl RawCall {
    pub(super) fn find(method: &Method, path: &str) -> Option<Self> {
        OPERATIONS.iter().find_map(|operation| {
            let (verb, template) = operation.name.split_once(" /")?;
            if verb != method.as_str() {
                return None;
            }
            let jid = match template.strip_suffix(JID_PARAMETER) {
                Some(prefix) => {
                    let segment = path
                        .strip_prefix(prefix)
                        .filter(|segment| !segment.is_empty() && !segment.contains('/'))?;
                    percent_decoded(segment).map(ChatId)
                }
                None if path == template => None,
                None => return None,
            };
            Some(Self {
                operation,
                method: method.clone(),
                jid,
            })
        })
    }

    pub fn operation(&self) -> RawOperation {
        RawOperation(self.operation.name.to_owned())
    }

    pub fn target(&self, query: Option<&str>, body: &[u8]) -> Result<RawTarget, &'static str> {
        let chat = match self.operation.chat {
            ChatSource::Nowhere => return Ok(RawTarget::NoChat),
            ChatSource::LookedUp => {
                return self
                    .jid
                    .as_ref()
                    .filter(|jid| jid.is_canonical())
                    .map(|_| RawTarget::NoChat)
                    .ok_or(NOT_CANONICAL);
            }
            ChatSource::Body(field) => body_chat(field, body)?,
            ChatSource::Query(parameter) => query_chat(parameter, query)?,
        };
        if !chat.is_canonical() {
            return Err(NOT_CANONICAL);
        }
        Ok(RawTarget::Chat(chat))
    }

    pub fn restrict(
        &self,
        answer: RawAnswer,
        may_send: impl Fn(&ChatId) -> bool,
    ) -> Result<RawAnswer, ProviderError> {
        if !answer.status.is_success() {
            return Ok(answer);
        }
        match self.operation.answer {
            AnswerRule::Unchanged => Ok(answer),
            AnswerRule::GrantedGroups => {
                rewrite_data(answer, |data| granted_groups(data, may_send))
            }
            AnswerRule::SessionState => rewrite_data(answer, session_state),
        }
    }

    pub(super) fn method(&self) -> Method {
        self.method.clone()
    }

    pub(super) fn segments(&self) -> Vec<&str> {
        self.operation
            .name
            .split('/')
            .skip(1)
            .map(|segment| match &self.jid {
                Some(jid) if segment == JID_PARAMETER => jid.0.as_str(),
                _ => segment,
            })
            .collect()
    }

    pub(super) fn is_media(&self) -> bool {
        self.operation.media
    }
}

fn percent_decoded(segment: &str) -> Option<String> {
    let mut parts = segment.split('%');
    let mut decoded = parts.next()?.as_bytes().to_vec();
    for part in parts {
        let (code, rest) = part.split_at_checked(2)?;
        decoded.extend(hex::decode(code).ok()?);
        decoded.extend_from_slice(rest.as_bytes());
    }
    String::from_utf8(decoded).ok()
}

fn the_only<K: AsRef<str>, V>(name: &str, fields: impl IntoIterator<Item = (K, V)>) -> Option<V> {
    let mut matching = fields
        .into_iter()
        .filter(|(key, _)| key.as_ref().eq_ignore_ascii_case(name));
    let (key, value) = matching.next()?;
    (matching.next().is_none() && key.as_ref() == name).then_some(value)
}

struct FieldsNamed(&'static str);

impl<'de> Visitor<'de> for FieldsNamed {
    type Value = Vec<(String, Value)>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut found = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            if !key.eq_ignore_ascii_case(self.0) {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            found.push((key, map.next_value()?));
        }
        Ok(found)
    }
}

fn body_chat(field: &'static str, body: &[u8]) -> Result<ChatId, &'static str> {
    let mut json = serde_json::Deserializer::from_slice(body);
    let found = json
        .deserialize_map(FieldsNamed(field))
        .and_then(|found| json.end().map(|()| found))
        .map_err(|_| NOT_AN_OBJECT)?;
    match the_only(field, found) {
        Some(Value::String(chat)) => Ok(ChatId(chat)),
        _ => Err(NOT_ONE_CHAT),
    }
}

fn query_chat(parameter: &str, query: Option<&str>) -> Result<ChatId, &'static str> {
    let mut url: Url = "http://query.invalid"
        .parse()
        .expect("a constant URL parses");
    url.set_query(query);
    the_only(parameter, url.query_pairs())
        .map(|chat| ChatId(chat.into_owned()))
        .ok_or(NOT_ONE_CHAT)
}

fn rewrite_data(
    answer: RawAnswer,
    rewrite: impl FnOnce(Value) -> Option<Value>,
) -> Result<RawAnswer, ProviderError> {
    let body = serde_json::from_slice::<Map<String, Value>>(&answer.body)
        .ok()
        .and_then(|mut envelope| {
            let data = rewrite(envelope.remove("data")?)?;
            envelope.insert("data".to_owned(), data);
            serde_json::to_vec(&envelope).ok()
        })
        .ok_or(ProviderError::InvalidResponse)?;
    Ok(RawAnswer {
        body: body.into(),
        ..answer
    })
}

fn granted_groups(mut data: Value, may_send: impl Fn(&ChatId) -> bool) -> Option<Value> {
    let groups = match data.get_mut("Groups")?.take() {
        Value::Null => Value::Null,
        Value::Array(groups) => {
            let mut granted = Vec::new();
            for group in groups {
                let chat = ChatId(group.get("JID")?.as_str()?.to_owned());
                if may_send(&chat) {
                    granted.push(group);
                }
            }
            Value::Array(granted)
        }
        _ => return None,
    };
    Some(json!({ "Groups": groups }))
}

fn session_state(data: Value) -> Option<Value> {
    type Shape = fn(&Value) -> bool;
    let shown: [(&str, Shape); 4] = [
        ("connected", Value::is_boolean),
        ("loggedIn", Value::is_boolean),
        ("jid", Value::is_string),
        ("name", Value::is_string),
    ];
    shown
        .into_iter()
        .map(|(name, expected)| {
            let value = data.get(name).filter(|value| expected(value))?;
            Some((name.to_owned(), value.clone()))
        })
        .collect::<Option<Map<String, Value>>>()
        .map(Value::Object)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUP: &str = "120363000000000000@g.us";
    const PERSON: &str = "5500000000000@s.whatsapp.net";

    fn found(method: Method, path: &str) -> Option<String> {
        RawCall::find(&method, path).map(|call| call.operation().0)
    }

    #[test]
    fn an_operation_is_found_by_its_exact_method_and_path() {
        for operation in &OPERATIONS {
            let (verb, path) = operation.name.split_once(" /").unwrap();
            let method: Method = verb.parse().unwrap();
            let path = path.replace(JID_PARAMETER, PERSON);

            assert_eq!(found(method, &path).as_deref(), Some(operation.name));
        }
        for (method, path) in [
            (Method::HEAD, "group/list"),
            (Method::GET, "chat/send/text"),
            (Method::POST, "/chat/send/text"),
            (Method::POST, "chat/send/text/"),
            (Method::POST, "chat/send/%74ext"),
            (Method::GET, "user/lid/"),
            (Method::GET, "user/lid/a/b"),
        ] {
            assert_eq!(found(method.clone(), path), None, "{method} {path}");
        }
    }

    #[test]
    fn the_looked_up_id_is_decoded_once_and_sent_as_one_segment() {
        let segments = |path: &str| {
            let call = RawCall::find(&Method::GET, path).unwrap();
            let target = call.target(None, b"");
            (call.segments().join("|"), target)
        };

        assert_eq!(
            segments("user/lid/5500000000000%40s.whatsapp.net"),
            (format!("user|lid|{PERSON}"), Ok(RawTarget::NoChat))
        );
        assert_eq!(
            segments("user/lid/5500000000000%2540s.whatsapp.net").1,
            Err(NOT_CANONICAL)
        );
    }

    #[test]
    fn the_chat_is_read_where_the_operation_names_it() {
        let target = |method: Method, path: &str, query: Option<&str>, body: &str| {
            RawCall::find(&method, path)
                .unwrap()
                .target(query, body.as_bytes())
        };
        let chat = Ok(RawTarget::Chat(ChatId(GROUP.to_owned())));
        let escaped = format!("{{\"x\":{{\"group\":1}},\"gr\\u006fup\":\"{GROUP}\"}}");

        assert_eq!(target(Method::POST, "chat/send/poll", None, &escaped), chat);
        assert_eq!(
            target(
                Method::GET,
                "group/info",
                Some("group%4AID=120363000000000000%40g.us"),
                ""
            ),
            chat
        );
        assert_eq!(
            target(
                Method::POST,
                "chat/pin",
                None,
                &format!("{{\"Chat\":\"{GROUP}\",\"chat\":\"{GROUP}\"}}")
            ),
            Err(NOT_ONE_CHAT)
        );
        assert_eq!(
            target(Method::POST, "chat/pin", None, "{} {}"),
            Err(NOT_AN_OBJECT)
        );
    }
}
