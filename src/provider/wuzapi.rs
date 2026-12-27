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

use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::crypto;
use crate::envelope::Envelope;
use crate::identity::LidPhone;
use crate::model::{Account, ChatId, ProviderKind};
use crate::provider::{
    Capabilities, Connection, ExecuteError, Provider, ProviderError, RawAnswer, WebhookError,
};

pub use self::raw::RawCall;

const SIGNATURE_HEADER: &str = "x-hmac-signature";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub struct Timeouts {
    pub command: Duration,
    pub media: Duration,
}

pub struct WuzApi {
    client: Client,
    timeouts: Timeouts,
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
    pub fn new(client: Client, timeouts: Timeouts) -> Self {
        Self { client, timeouts }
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
        let body = response.bytes().await.map_err(transport_error)?;
        serde_json::from_slice::<Answer<T>>(&body)
            .map(|answer| answer.data)
            .map_err(|_| ProviderError::InvalidResponse)
    }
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

    async fn connection(&self, account: &Account) -> Result<Connection, ProviderError> {
        let request = self.client.get(endpoint(account, &["session", "status"])?);
        let data: SessionData = self.call(account, request, self.timeouts.command).await?;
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
        let timeout = match call.is_media() {
            true => self.timeouts.media,
            false => self.timeouts.command,
        };
        let response = self.send(account, request, timeout).await?;
        let status = response.status();
        let content_type = response.headers().get(CONTENT_TYPE).cloned();
        let body = response.bytes().await.map_err(transport_error)?;
        Ok(RawAnswer {
            status,
            content_type,
            body,
        })
    }
}
