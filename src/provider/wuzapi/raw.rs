use std::fmt;

use axum::http::Method;
use reqwest::Url;
use serde::de::{Deserialize, Deserializer, Error, IgnoredAny, MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::model::ChatId;
use crate::provider::{ListedRawOperation, ProviderError, RawAnswer, RawReach, RawTarget};
use crate::rules::RawOperation;

use super::{MEDIA_LIMIT, MEDIA_TOO_LARGE};

const JID_PARAMETER: &str = "{jid}";
const NOT_CANONICAL: &str = "a chat id is not complete and canonical";
const NOT_ONE_CHAT: &str =
    "the request must name the chat exactly once, as a string, spelled as documented";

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
    AddressBook,
}

struct Operation {
    name: &'static str,
    chat: ChatSource,
    answer: AnswerRule,
    slow: bool,
    download: bool,
}

const fn operation(name: &'static str, chat: ChatSource) -> Operation {
    Operation {
        name,
        chat,
        answer: AnswerRule::Unchanged,
        slow: false,
        download: false,
    }
}

impl Operation {
    const fn slow(mut self) -> Self {
        self.slow = true;
        self
    }

    const fn download(mut self) -> Self {
        self.download = true;
        self.slow()
    }

    const fn answering(mut self, answer: AnswerRule) -> Self {
        self.answer = answer;
        self
    }

    fn reach(&self) -> RawReach {
        match (self.chat, self.answer) {
            (ChatSource::Body(_) | ChatSource::Query(_), _) | (_, AnswerRule::GrantedGroups) => {
                RawReach::GrantedChats
            }
            (_, AnswerRule::AddressBook) => RawReach::AddressBook,
            (ChatSource::LookedUp | ChatSource::Nowhere, _) => RawReach::Account,
        }
    }
}

const PHONE: ChatSource = ChatSource::Body("Phone");

const OPERATIONS: [Operation; 27] = [
    operation("POST /chat/send/raw", PHONE),
    operation("POST /chat/send/text", PHONE),
    operation("POST /chat/send/image", PHONE).slow(),
    operation("POST /chat/send/audio", PHONE).slow(),
    operation("POST /chat/send/video", PHONE).slow(),
    operation("POST /chat/send/document", PHONE).slow(),
    operation("POST /chat/send/sticker", PHONE).slow(),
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
    operation("GET /group/list", ChatSource::Nowhere)
        .slow()
        .answering(AnswerRule::GrantedGroups),
    operation("POST /user/info", ChatSource::Nowhere),
    operation("POST /user/avatar", ChatSource::Nowhere),
    operation("POST /chat/downloadimage", ChatSource::Nowhere).download(),
    operation("POST /chat/downloadvideo", ChatSource::Nowhere).download(),
    operation("POST /chat/downloadaudio", ChatSource::Nowhere).download(),
    operation("POST /chat/downloaddocument", ChatSource::Nowhere).download(),
    operation("POST /chat/downloadsticker", ChatSource::Nowhere).download(),
    operation("GET /session/status", ChatSource::Nowhere).answering(AnswerRule::SessionState),
    operation("GET /user/lid/{jid}", ChatSource::LookedUp),
    operation("GET /user/contacts", ChatSource::Nowhere).answering(AnswerRule::AddressBook),
];

pub(super) fn listed() -> Vec<ListedRawOperation> {
    OPERATIONS
        .iter()
        .map(|operation| ListedRawOperation {
            operation: RawOperation(operation.name.to_owned()),
            reach: operation.reach(),
        })
        .collect()
}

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
        retain_granted: impl FnOnce(&mut Vec<(ChatId, Value)>),
    ) -> Result<RawAnswer, ProviderError> {
        if !answer.status.is_success() {
            return Ok(answer);
        }
        match self.operation.answer {
            AnswerRule::Unchanged | AnswerRule::AddressBook => Ok(answer),
            AnswerRule::GrantedGroups => {
                rewrite_data(answer, |data| granted_groups(data, retain_granted))
            }
            AnswerRule::SessionState => rewrite_data(answer, session_state),
        }
    }

    pub fn is_download(&self) -> bool {
        self.operation.download
    }

    pub fn check_size(&self, body: &[u8]) -> Result<(), &'static str> {
        match self.operation.download && declares_too_much(body) {
            true => Err(MEDIA_TOO_LARGE),
            false => Ok(()),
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

    pub(super) fn is_slow(&self) -> bool {
        self.operation.slow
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

struct ChatField(&'static str);

impl<'de> Visitor<'de> for ChatField {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<String, M::Error> {
        let mut chat = None;
        while let Some(key) = map.next_key::<String>()? {
            if !key.eq_ignore_ascii_case(self.0) {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            if chat.is_some() || key != self.0 {
                return Err(M::Error::custom(NOT_ONE_CHAT));
            }
            chat = Some(map.next_value()?);
        }
        chat.ok_or_else(|| M::Error::custom(NOT_ONE_CHAT))
    }
}

fn body_chat(field: &'static str, body: &[u8]) -> Result<ChatId, &'static str> {
    let mut json = serde_json::Deserializer::from_slice(body);
    json.deserialize_map(ChatField(field))
        .and_then(|chat| json.end().map(|()| ChatId(chat)))
        .map_err(|_| NOT_ONE_CHAT)
}

fn query_chat(parameter: &str, query: Option<&str>) -> Result<ChatId, &'static str> {
    let mut url: Url = "http://query.invalid"
        .parse()
        .expect("a constant URL parses");
    url.set_query(query);
    let mut matching = url
        .query_pairs()
        .filter(|(key, _)| key.eq_ignore_ascii_case(parameter));
    let (key, chat) = matching.next().ok_or(NOT_ONE_CHAT)?;
    if matching.next().is_some() || key != parameter {
        return Err(NOT_ONE_CHAT);
    }
    Ok(ChatId(chat.into_owned()))
}

struct FileLengthKey(bool);

impl<'de> Deserialize<'de> for FileLengthKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_bytes(FileLengthKeyVisitor)
    }
}

struct FileLengthKeyVisitor;

impl Visitor<'_> for FileLengthKeyVisitor {
    type Value = FileLengthKey;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object key")
    }

    fn visit_bytes<E: Error>(self, key: &[u8]) -> Result<FileLengthKey, E> {
        Ok(FileLengthKey(key.eq_ignore_ascii_case(b"FileLength")))
    }
}

struct TooLargeSeen<'a>(&'a mut bool);

impl<'de> Visitor<'de> for TooLargeSeen<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        while let Some(FileLengthKey(matches)) = map.next_key()? {
            if !matches {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            let value: &RawValue = map.next_value()?;
            *self.0 |= value
                .get()
                .parse()
                .is_ok_and(|length: f64| length > MEDIA_LIMIT as f64);
        }
        Ok(())
    }
}

fn declares_too_much(body: &[u8]) -> bool {
    let mut seen = false;
    let _ = serde_json::Deserializer::from_slice(body).deserialize_map(TooLargeSeen(&mut seen));
    seen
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

fn granted_groups(
    mut data: Value,
    retain_granted: impl FnOnce(&mut Vec<(ChatId, Value)>),
) -> Option<Value> {
    let groups = match data.get_mut("Groups")?.take() {
        Value::Null => Value::Null,
        Value::Array(groups) => {
            let mut named = groups
                .into_iter()
                .map(|group| {
                    let chat = ChatId(group.get("JID")?.as_str()?.to_owned());
                    Some((chat, group))
                })
                .collect::<Option<Vec<_>>>()?;
            retain_granted(&mut named);
            named.into_iter().map(|(_, group)| group).collect()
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
    use axum::http::StatusCode;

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
    fn raw_operations_say_whether_a_grant_limits_them() {
        let body =
            json!({"Phone": GROUP, "group": GROUP, "Chat": GROUP, "GroupJID": GROUP}).to_string();
        let query = "groupJID=120363000000000000%40g.us";
        let asks_about_listed_groups = |call: &RawCall| {
            let mut asked = false;
            let answer = RawAnswer {
                status: StatusCode::OK,
                content_type: None,
                body: json!({"data": {"Groups": [{"JID": GROUP}]}})
                    .to_string()
                    .into(),
            };
            let _ = call.restrict(answer, |_| asked = true);
            asked
        };
        for (operation, listed) in OPERATIONS.iter().zip(listed()) {
            let (verb, path) = operation.name.split_once(" /").unwrap();
            let path = path.replace(JID_PARAMETER, PERSON);
            let call = RawCall::find(&verb.parse().unwrap(), &path).unwrap();
            let names_a_chat = matches!(
                call.target(Some(query), body.as_bytes()),
                Ok(RawTarget::Chat(_))
            );
            let expected = match (
                names_a_chat || asks_about_listed_groups(&call),
                path.as_str(),
            ) {
                (true, _) => RawReach::GrantedChats,
                (false, "user/contacts") => RawReach::AddressBook,
                (false, _) => RawReach::Account,
            };

            assert_eq!(listed.operation, call.operation());
            assert_eq!(listed.reach, expected, "{}", operation.name);
        }
        assert_eq!(listed().len(), OPERATIONS.len());
    }

    #[test]
    fn only_a_group_list_asks_which_chats_are_granted() {
        let asked = |path: &str, data: Value| {
            let mut asked = Vec::new();
            let answer = RawAnswer {
                status: StatusCode::OK,
                content_type: None,
                body: json!({ "data": data }).to_string().into(),
            };
            RawCall::find(&Method::GET, path)
                .unwrap()
                .restrict(answer, |groups| {
                    asked.extend(groups.iter().map(|(chat, _)| chat.clone()));
                })
                .unwrap();
            asked
        };
        let session = json!({"connected": true, "loggedIn": true, "jid": "", "name": "main"});

        assert_eq!(
            asked("group/list", json!({"Groups": [{"JID": GROUP}]})),
            [ChatId(GROUP.to_owned())]
        );
        assert_eq!(asked("group/list", json!({"Groups": null})), []);
        assert_eq!(asked("session/status", session), []);
        assert_eq!(asked("user/contacts", json!({})), []);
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
            Err(NOT_ONE_CHAT)
        );
    }
}
