use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};

use crate::app::{AppState, Snapshot};
use crate::envelope::Envelope;
use crate::model::{AccountId, BotId};
use crate::provider::{Provider, WebhookError};

pub async fn webhook(
    State(state): State<AppState>,
    Path(account_id): Path<AccountId>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let snapshot = state.snapshot();
    let Some(account) = snapshot
        .account(&account_id)
        .filter(|account| account.enabled)
    else {
        return StatusCode::NOT_FOUND;
    };
    let received_at = state.now();
    let provider = state.providers().for_kind(account.provider);
    let envelopes = match provider
        .parse_webhook(account, &headers, &body, received_at)
        .await
    {
        Ok(envelopes) => envelopes,
        Err(WebhookError::BadSignature) => {
            tracing::warn!(account = %account_id.0, "webhook rejected: bad signature");
            return StatusCode::UNAUTHORIZED;
        }
        Err(WebhookError::Unparseable(reason)) => {
            tracing::warn!(account = %account_id.0, %reason, "webhook rejected: unparseable body");
            return StatusCode::BAD_REQUEST;
        }
    };
    for envelope in envelopes {
        route(&state, &snapshot, Arc::new(envelope));
    }
    StatusCode::OK
}

fn route(state: &AppState, snapshot: &Snapshot, envelope: Arc<Envelope>) {
    let targets = snapshot.rules().targets(&envelope);
    for bot_id in &targets.format_conflicts {
        warn_format_conflict(state, &envelope, bot_id);
    }
    if targets.bots.is_empty() {
        count_unmatched(state, &envelope);
        return;
    }
    for bot in targets.bots.iter().filter_map(|id| snapshot.bot(id)) {
        state.dispatcher().enqueue(bot, envelope.clone());
    }
}

fn count_unmatched(state: &AppState, envelope: &Envelope) {
    let Some(chat) = envelope.chat.clone() else {
        return;
    };
    let store = state.store();
    let account = envelope.account.clone();
    let at = state.now();
    tokio::spawn(async move {
        if let Err(error) = store.record_unmatched(&account, &chat, at).await {
            tracing::warn!(account = %account.0, %error, "could not record the unmatched chat");
        }
    });
}

fn warn_format_conflict(state: &AppState, envelope: &Envelope, bot: &BotId) {
    let now = state.now();
    if !state.conflict_due(&envelope.account, bot, now) {
        return;
    }
    tracing::warn!(
        account = %envelope.account.0,
        bot = %bot.0,
        provider = %envelope.provider,
        "event not delivered: the bot's format does not accept this provider"
    );
}
