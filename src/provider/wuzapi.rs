mod answer;
mod commands;
mod media_ref;
mod parse;
mod raw;

use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, Method};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::crypto;
use crate::envelope::Envelope;
use crate::identity::{LidPhone, without_device};
use crate::model::{Account, ChatId, ProviderKind};
use crate::provider::{
    Capabilities, Connection, ExecuteError, ListedRawOperation, Member, Provider, ProviderError,
    RawAnswer, WebhookError,
};

pub use self::raw::RawCall;

const SIGNATURE_HEADER: &str = "x-hmac-signature";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const MEDIA_LIMIT: u64 = 48 * 1024 * 1024;
const MEDIA_TOO_LARGE: &str = "the media is larger than the 48 MiB limit";

#[derive(Clone, Copy)]
pub struct Limits {
    pub command: Duration,
    pub slow: Duration,
    pub answer_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            command: Duration::from_secs(10),
            slow: Duration::from_secs(30),
            answer_bytes: 65 * 1024 * 1024,
        }
    }
}

pub struct WuzApi {
    client: Client,
    limits: Limits,
}

#[derive(Deserialize)]
struct Answer<T> {
    data: T,
}

#[derive(Deserialize)]
struct LidData {
    lid: String,
}

#[derive(Deserialize)]
struct SessionData {
    connected: bool,
    #[serde(rename = "loggedIn")]
    logged_in: bool,
}

impl WuzApi {
    pub fn new(client: Client, limits: Limits) -> Self {
        Self { client, limits }
    }

    async fn send(
        &self,
        account: &Account,
        request: RequestBuilder,
        timeout: Duration,
    ) -> Result<Response, ProviderError> {
        request
            .timeout(timeout)
            .header("token", account.token.expose())
            .send()
            .await
            .map_err(transport_error)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        account: &Account,
        request: RequestBuilder,
        timeout: Duration,
    ) -> Result<T, ProviderError> {
        let response = self.send(account, request, timeout).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(ProviderError::Status(status.as_u16()));
        }
        let body = answer::read(response, self.limits.answer_bytes).await?;
        serde_json::from_slice::<Answer<T>>(&body)
            .map(|answer| answer.data)
            .map_err(|_| ProviderError::InvalidResponse)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CheckedUsers {
    users: Vec<CheckedUser>,
}

#[derive(Deserialize)]
struct CheckedUser {
    #[serde(rename = "Query")]
    query: String,
    #[serde(rename = "IsInWhatsapp")]
    is_in_whatsapp: bool,
    #[serde(rename = "JID", default)]
    jid: String,
}

fn matched(
    numbers: &[String],
    users: &[CheckedUser],
) -> Result<Vec<Option<ChatId>>, ProviderError> {
    numbers.iter().map(|number| person(number, users)).collect()
}

fn person(number: &str, users: &[CheckedUser]) -> Result<Option<ChatId>, ProviderError> {
    let user = users
        .iter()
        .find(|user| digits(&user.query) == number)
        .ok_or(ProviderError::InvalidResponse)?;
    if !user.is_in_whatsapp {
        return Ok(None);
    }
    Some(ChatId(without_device(&user.jid)))
        .filter(ChatId::is_person)
        .map(Some)
        .ok_or(ProviderError::InvalidResponse)
}

fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

fn endpoint(account: &Account, path: &[&str]) -> Result<Url, ProviderError> {
    let mut url = account.base_url.clone();
    url.path_segments_mut()
        .map_err(|()| ProviderError::InvalidBaseUrl)?
        .pop_if_empty()
        .extend(path);
    Ok(url)
}

fn transport_error(error: reqwest::Error) -> ProviderError {
    match (error.is_timeout(), error.is_connect()) {
        (true, _) => ProviderError::Timeout,
        (_, true) => ProviderError::Connect,
        _ => ProviderError::Network,
    }
}

impl Provider for WuzApi {
    fn kind(&self) -> ProviderKind {
        ProviderKind::WuzApi
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            groups: true,
            reactions: true,
            polls: true,
            participants: true,
            presence: true,
            media_image: true,
            media_audio: true,
            media_video: true,
            media_document: true,
            media_sticker: true,
        }
    }

    async fn parse_webhook(
        &self,
        account: &Account,
        headers: &HeaderMap,
        body: &[u8],
        received_at: jiff::Timestamp,
    ) -> Result<Vec<Envelope>, WebhookError> {
        let signature = headers
            .get(SIGNATURE_HEADER)
            .and_then(|value| value.to_str().ok())
            .ok_or(WebhookError::BadSignature)?;
        if !crypto::verify(&account.webhook_secret, body, signature) {
            return Err(WebhookError::BadSignature);
        }
        parse::parse(account, body, received_at)
    }

    async fn lookup_lid(
        &self,
        account: &Account,
        phone: &ChatId,
    ) -> Result<Option<LidPhone>, ProviderError> {
        let url = endpoint(account, &["user", "lid", &phone.0])?;
        let request = self.client.get(url);
        let data: LidData = match self.call(account, request, LOOKUP_TIMEOUT).await {
            Err(ProviderError::Status(status)) if status == StatusCode::NOT_FOUND.as_u16() => {
                return Ok(None);
            }
            answer => answer?,
        };
        LidPhone::new(&data.lid, &phone.0)
            .map(Some)
            .ok_or(ProviderError::InvalidResponse)
    }

    async fn find_people(
        &self,
        account: &Account,
        numbers: &[String],
    ) -> Result<Vec<Option<ChatId>>, ProviderError> {
        let phones: Vec<String> = numbers.iter().map(|number| format!("+{number}")).collect();
        let request = self
            .client
            .post(endpoint(account, &["user", "check"])?)
            .header(CONTENT_TYPE, "application/json")
            .body(json!({ "Phone": phones }).to_string());
        let data: CheckedUsers = self.call(account, request, LOOKUP_TIMEOUT).await?;
        matched(numbers, &data.users)
    }

    async fn group_members(
        &self,
        account: &Account,
        group: &ChatId,
    ) -> Result<Vec<Member>, ProviderError> {
        self.members_of(account, group).await
    }

    async fn connection(&self, account: &Account) -> Result<Connection, ProviderError> {
        let request = self.client.get(endpoint(account, &["session", "status"])?);
        let data: SessionData = self.call(account, request, self.limits.command).await?;
        Ok(Connection {
            connected: data.connected,
            logged_in: data.logged_in,
        })
    }

    async fn execute(&self, account: &Account, command: &Kind) -> Result<Outcome, ExecuteError> {
        self.run(account, command).await
    }

    fn raw_call(&self, method: &Method, path: &str) -> Option<RawCall> {
        RawCall::find(method, path)
    }

    fn raw_operations(&self) -> Vec<ListedRawOperation> {
        raw::listed()
    }

    async fn forward_raw(
        &self,
        account: &Account,
        call: &RawCall,
        query: Option<&str>,
        body: Bytes,
    ) -> Result<RawAnswer, ProviderError> {
        let mut url = endpoint(account, &call.segments())?;
        url.set_query(query);
        let mut request = self.client.request(call.method(), url);
        if !body.is_empty() {
            request = request.header(CONTENT_TYPE, "application/json").body(body);
        }
        let timeout = match call.is_slow() {
            true => self.limits.slow,
            false => self.limits.command,
        };
        let response = self.send(account, request, timeout).await?;
        let status = response.status();
        let content_type = response.headers().get(CONTENT_TYPE).cloned();
        let body = answer::read(response, self.limits.answer_bytes).await?;
        Ok(RawAnswer {
            status,
            content_type,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(query: &str, found: bool, jid: &str) -> CheckedUser {
        CheckedUser {
            query: query.to_owned(),
            is_in_whatsapp: found,
            jid: jid.to_owned(),
        }
    }

    fn people(users: Vec<CheckedUser>) -> Result<Vec<Option<ChatId>>, ProviderError> {
        let numbers = ["5500000000000".to_owned(), "5500000000001".to_owned()];
        matched(&numbers, &users)
    }

    #[test]
    fn people_are_matched_by_the_digits_of_the_query() {
        let found = people(vec![
            user("+55 (00) 00000-0001", false, ""),
            user("+5500000000000", true, "100000000000000:3@lid"),
        ]);

        let lid = ChatId("100000000000000@lid".to_owned());
        assert_eq!(found, Ok(vec![Some(lid), None]));
    }

    #[test]
    fn an_answer_that_misses_a_number_or_has_no_person_is_invalid() {
        let other = user("+5500000000001", false, "");
        for users in [
            vec![other],
            vec![
                user("+5500000000001", false, ""),
                user("+5500000000000", true, "120363000000000000@g.us"),
            ],
            vec![
                user("+5500000000001", false, ""),
                user("+5500000000000", true, "not an id"),
            ],
        ] {
            assert_eq!(people(users), Err(ProviderError::InvalidResponse));
        }
    }
}
