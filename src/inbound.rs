use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use jiff::{SignedDuration, Timestamp};

use crate::app::{AppState, Snapshot};
use crate::envelope::Envelope;
use crate::model::{Account, AccountId, BotId};
use crate::provider::{Provider, WebhookError};

const CONFLICT_WARNING_INTERVAL: SignedDuration = SignedDuration::from_hours(1);

#[derive(Default)]
pub(crate) struct ConflictLimiter(Mutex<HashMap<(AccountId, BotId), Timestamp>>);

impl ConflictLimiter {
    fn due(&self, account: &AccountId, bot: &BotId, now: Timestamp) -> bool {
        let mut warned = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (account.clone(), bot.clone());
        let due = warned
            .get(&key)
            .is_none_or(|last| now.duration_since(*last) >= CONFLICT_WARNING_INTERVAL);
        if due {
            warned.insert(key, now);
        }
        due
    }
}

pub(crate) async fn webhook(
    State(state): State<AppState>,
    Path(account_id): Path<AccountId>,
    headers: HeaderMap,
    request: Request,
) -> StatusCode {
    if enabled_account(&state.snapshot(), &account_id).is_none() {
        return StatusCode::NOT_FOUND;
    }
    let (body, _reservation) = match state.webhook_bodies().read(request).await {
        Ok(read) => read,
        Err(status) => {
            let status_code = status.as_u16();
            tracing::warn!(account = %account_id.0, status_code, "webhook rejected: body not read");
            return status;
        }
    };
    let snapshot = state.snapshot();
    let Some(account) = enabled_account(&snapshot, &account_id) else {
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
        for pair in &envelope.pairs {
            state.remember(&envelope.account, pair);
        }
        route(&state, &snapshot, Arc::new(envelope));
    }
    StatusCode::OK
}

fn enabled_account<'a>(snapshot: &'a Snapshot, id: &AccountId) -> Option<&'a Account> {
    snapshot.account(id).filter(|account| account.enabled)
}

fn route(state: &AppState, snapshot: &Snapshot, envelope: Arc<Envelope>) {
    let targets = state.identities().view(&envelope.account, |lids| {
        snapshot.rules().targets(&envelope, lids)
    });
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
    let at = envelope.received_at;
    tokio::spawn(async move {
        if let Err(error) = store.record_unmatched(&account, &chat, at).await {
            tracing::warn!(account = %account.0, %error, "could not record the unmatched chat");
        }
    });
}

fn warn_format_conflict(state: &AppState, envelope: &Envelope, bot: &BotId) {
    if !state
        .conflicts()
        .due(&envelope.account, bot, envelope.received_at)
    {
        return;
    }
    tracing::warn!(
        account = %envelope.account.0,
        bot = %bot.0,
        provider = %envelope.provider,
        "event not delivered: the bot's format does not accept this provider"
    );
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::ConflictLimiter;
    use crate::model::{AccountId, BotId};

    fn account(id: &str) -> AccountId {
        AccountId(id.to_owned())
    }

    fn bot(id: &str) -> BotId {
        BotId(id.to_owned())
    }

    fn after(seconds: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_secs(seconds)
    }

    #[test]
    fn conflict_warning_is_due_once_per_hour() {
        let limiter = ConflictLimiter::default();
        let (main, alpha) = (account("main"), bot("alpha"));

        assert!(limiter.due(&main, &alpha, after(0)));
        assert!(!limiter.due(&main, &alpha, after(0)));
        assert!(!limiter.due(&main, &alpha, after(3599)));
        assert!(limiter.due(&main, &alpha, after(3600)));
        assert!(!limiter.due(&main, &alpha, after(3601)));
    }

    #[test]
    fn conflict_warnings_are_limited_per_account_and_bot() {
        let limiter = ConflictLimiter::default();

        assert!(limiter.due(&account("main"), &bot("alpha"), after(0)));
        assert!(limiter.due(&account("main"), &bot("beta"), after(0)));
        assert!(limiter.due(&account("other"), &bot("alpha"), after(0)));
    }
}
