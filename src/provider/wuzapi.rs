mod parse;

use axum::http::HeaderMap;

use crate::crypto;
use crate::envelope::Envelope;
use crate::model::{Account, ProviderKind};
use crate::provider::{Capabilities, Provider, WebhookError};

const SIGNATURE_HEADER: &str = "x-hmac-signature";

pub struct WuzApi;

impl WuzApi {
    pub fn new() -> Self {
        Self
    }
}

impl Default for WuzApi {
    fn default() -> Self {
        Self::new()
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
}
