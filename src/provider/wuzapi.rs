mod parse;

use std::time::Duration;

use axum::http::HeaderMap;
use reqwest::{Client, StatusCode};
use serde::Deserialize;

use crate::crypto;
use crate::envelope::Envelope;
use crate::identity::LidPhone;
use crate::model::{Account, ChatId, ProviderKind};
use crate::provider::{Capabilities, LookupError, Provider, WebhookError};

const SIGNATURE_HEADER: &str = "x-hmac-signature";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

pub struct WuzApi {
    client: Client,
}

#[derive(Deserialize)]
struct LidAnswer {
    data: LidData,
}

#[derive(Deserialize)]
struct LidData {
    lid: String,
}

impl WuzApi {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

fn transport_error(error: reqwest::Error) -> LookupError {
    match (error.is_timeout(), error.is_connect()) {
        (true, _) => LookupError::Timeout,
        (_, true) => LookupError::Connect,
        _ => LookupError::Network,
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
    ) -> Result<Option<LidPhone>, LookupError> {
        let mut url = account.base_url.clone();
        url.path_segments_mut()
            .map_err(|()| LookupError::InvalidBaseUrl)?
            .pop_if_empty()
            .extend(["user", "lid", &phone.0]);
        let response = self
            .client
            .get(url)
            .timeout(LOOKUP_TIMEOUT)
            .header("token", account.token.expose())
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(LookupError::Status(status.as_u16()));
        }
        let body = response.bytes().await.map_err(transport_error)?;
        let answer: LidAnswer =
            serde_json::from_slice(&body).map_err(|_| LookupError::InvalidResponse)?;
        LidPhone::new(&parse::without_device(&answer.data.lid), &phone.0)
            .map(Some)
            .ok_or(LookupError::InvalidResponse)
    }
}
