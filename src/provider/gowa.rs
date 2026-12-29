mod commands;
mod media_ref;
mod parse;

use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jiff::Timestamp;
use reqwest::header::AUTHORIZATION;
use reqwest::{Client, RequestBuilder, Response, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::crypto;
use crate::envelope::Envelope;
use crate::identity::LidPhone;
use crate::model::{Account, ChatId, ProviderKind};
use crate::provider::http::{self, endpoint, transport_error};
use crate::provider::{
    Capabilities, Connection, ExecuteError, LOOKUP_TIMEOUT, Limits, ListedRawOperation, Member,
    Provider, ProviderError, RawAnswer, RawCall, WebhookError,
};

pub struct Gowa {
    client: Client,
    limits: Limits,
}

#[derive(Deserialize)]
struct Answer<T> {
    results: T,
}

#[derive(Deserialize)]
struct Checked {
    is_on_whatsapp: bool,
}

#[derive(Deserialize)]
struct UserInfo {
    #[serde(default)]
    data: Vec<User>,
    #[serde(default)]
    resolved_phone: String,
    #[serde(default)]
    resolved_lid: String,
}

#[derive(Deserialize)]
struct User {
    status: String,
}

#[derive(Deserialize)]
struct Status {
    is_connected: bool,
    is_logged_in: bool,
}

impl Gowa {
    pub fn new(client: Client, limits: Limits) -> Self {
        Self { client, limits }
    }

    async fn send(
        &self,
        account: &Account,
        request: RequestBuilder,
        timeout: Duration,
    ) -> Result<Response, ProviderError> {
        let credentials = STANDARD.encode(account.token.expose());
        let response = request
            .timeout(timeout)
            .header(AUTHORIZATION, format!("Basic {credentials}"))
            .header("x-device-id", &account.id.0)
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        if !status.is_success() {
            return Err(ProviderError::Status(status.as_u16()));
        }
        Ok(response)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        account: &Account,
        request: RequestBuilder,
        timeout: Duration,
    ) -> Result<T, ProviderError> {
        let response = self.send(account, request, timeout).await?;
        let body = http::read(response, self.limits.answer_bytes).await?;
        serde_json::from_slice::<Answer<T>>(&body)
            .map(|answer| answer.results)
            .map_err(|_| ProviderError::InvalidResponse)
    }

    async fn get<T: DeserializeOwned>(
        &self,
        account: &Account,
        path: &[&str],
        query: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<T, ProviderError> {
        let url = with_query(endpoint(account, path)?, query);
        self.call(account, self.client.get(url), timeout).await
    }

    async fn info(
        &self,
        account: &Account,
        person: &str,
        timeout: Duration,
    ) -> Result<UserInfo, ProviderError> {
        self.get(account, &["user", "info"], &[("phone", person)], timeout)
            .await
    }

    async fn find(&self, account: &Account, number: &str) -> Result<Option<ChatId>, ProviderError> {
        let query = [("phone", number)];
        let path = ["user", "check"];
        let checked: Checked = self.get(account, &path, &query, LOOKUP_TIMEOUT).await?;
        if !checked.is_on_whatsapp {
            return Ok(None);
        }
        let phone = ChatId(format!("{number}@s.whatsapp.net"));
        // The check also accepts a number spelled in another way than the person registered it.
        // Only the registered one has a LID.
        let info = self.info(account, &phone.0, LOOKUP_TIMEOUT).await?;
        LidPhone::new(&info.resolved_lid, &phone.0)
            .map(|pair| Some(pair.phone))
            .ok_or(ProviderError::InvalidResponse)
    }
}

fn with_query(mut url: Url, query: &[(&str, &str)]) -> Url {
    url.query_pairs_mut().extend_pairs(query);
    url
}

fn is_authentic(
    account: &Account,
    headers: &HeaderMap,
    body: &[u8],
    received_at: Timestamp,
) -> bool {
    const TOLERATED_SECONDS: u64 = 5 * 60;
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let signature =
        header("x-webhook-signature-256").and_then(|value| value.strip_prefix("sha256="));
    let (Some(signature), Some(timestamp)) = (signature, header("x-webhook-timestamp")) else {
        return false;
    };
    let recent = timestamp
        .parse::<i64>()
        .is_ok_and(|sent_at| received_at.as_second().abs_diff(sent_at) <= TOLERATED_SECONDS);
    let signed = [timestamp.as_bytes(), b".", body].concat();
    recent && crypto::verify(&account.webhook_secret, &signed, signature)
}

impl Provider for Gowa {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Gowa
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            groups: true,
            reactions: true,
            polls: true,
            participants: true,
            presence: true,
            presence_recording: false,
            media_image: true,
            media_audio: true,
            media_video: true,
            media_document: true,
            media_sticker: true,
            media_gif: true,
        }
    }

    async fn parse_webhook(
        &self,
        account: &Account,
        headers: &HeaderMap,
        body: &[u8],
        received_at: Timestamp,
    ) -> Result<Vec<Envelope>, WebhookError> {
        if !is_authentic(account, headers, body, received_at) {
            return Err(WebhookError::BadSignature);
        }
        parse::parse(account, body, received_at)
    }

    async fn lookup_lid(
        &self,
        account: &Account,
        phone: &ChatId,
    ) -> Result<Option<LidPhone>, ProviderError> {
        let info = self.info(account, &phone.0, LOOKUP_TIMEOUT).await?;
        Ok(LidPhone::new(&info.resolved_lid, &phone.0))
    }

    async fn find_people(
        &self,
        account: &Account,
        numbers: &[String],
    ) -> Result<Vec<Option<ChatId>>, ProviderError> {
        let mut people = Vec::with_capacity(numbers.len());
        for number in numbers {
            people.push(self.find(account, number).await?);
        }
        Ok(people)
    }

    async fn group_members(
        &self,
        account: &Account,
        group: &ChatId,
    ) -> Result<Vec<Member>, ProviderError> {
        let participants = self.participants(account, &group.0).await?;
        Ok(participants.into_iter().map(Member::from).collect())
    }

    async fn connection(&self, account: &Account) -> Result<Connection, ProviderError> {
        let path = ["devices", &account.id.0, "status"];
        let status: Status = self.get(account, &path, &[], self.limits.command).await?;
        Ok(Connection {
            connected: status.is_connected,
            logged_in: status.is_logged_in,
        })
    }

    async fn execute(&self, account: &Account, command: &Kind) -> Result<Outcome, ExecuteError> {
        self.run(account, command).await
    }

    fn raw_call(&self, _method: &Method, _path: &str) -> Option<RawCall> {
        None
    }

    fn raw_operations(&self) -> Vec<ListedRawOperation> {
        Vec::new()
    }

    async fn forward_raw(
        &self,
        _account: &Account,
        _call: &RawCall,
        _query: Option<&str>,
        _body: Bytes,
    ) -> Result<RawAnswer, ProviderError> {
        Err(ProviderError::InvalidResponse)
    }
}
