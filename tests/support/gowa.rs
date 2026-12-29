use axum::http::HeaderMap;
use jiff::Timestamp;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use zaporteiro::crypto::sign;
use zaporteiro::envelope::Envelope;
use zaporteiro::model::{Account, AccountId, ProviderKind};
use zaporteiro::provider::{Limits, Provider, Providers, WebhookError};
use zaporteiro::secret::Secret;

pub const GROUP: &str = "120363000000000000@g.us";
pub const PHONE: &str = "5500000000000@s.whatsapp.net";
pub const LID: &str = "100000000000000@lid";
pub const OWN: &str = "5500000000009@s.whatsapp.net";
pub const MESSAGE: &str = "3EB000000000000000AA";

pub fn account(base_url: Url) -> Account {
    Account {
        id: AccountId("main".to_owned()),
        provider: ProviderKind::Gowa,
        base_url,
        token: Secret::new("user:password".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled: true,
    }
}

pub fn providers() -> Providers {
    Providers::new(Client::new(), Limits::default())
}

pub fn received_at() -> Timestamp {
    "2026-01-02T03:04:10Z".parse().unwrap()
}

pub fn body(event: &str, payload: Value) -> String {
    json!({
        "event": event,
        "device_id": "main",
        "device_jid": OWN,
        "timestamp": "2026-01-02T03:04:05Z",
        "payload": payload
    })
    .to_string()
}

pub fn message(message: Value) -> Value {
    json!({"raw": {
        "info": {
            "ID": MESSAGE,
            "Chat": GROUP,
            "Sender": "100000000000000:3@lid",
            "SenderAlt": PHONE,
            "IsFromMe": false,
            "PushName": "Example",
            "Timestamp": "2026-01-02T00:04:05-03:00"
        },
        "message": message
    }})
}

pub async fn deliver(
    account: &Account,
    body: &str,
    sent_at: Timestamp,
    secret: &Secret,
) -> Result<Vec<Envelope>, WebhookError> {
    let sent_at = sent_at.as_second();
    let signature = sign(secret, format!("{sent_at}.{body}").as_bytes());
    let mut headers = HeaderMap::new();
    headers.insert("x-webhook-timestamp", sent_at.into());
    headers.insert(
        "x-webhook-signature-256",
        format!("sha256={signature}").parse().unwrap(),
    );
    providers()
        .for_kind(ProviderKind::Gowa)
        .parse_webhook(account, &headers, body.as_bytes(), received_at())
        .await
}
