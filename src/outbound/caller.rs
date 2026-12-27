use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;

use crate::app::{AppState, Snapshot};
use crate::crypto;
use crate::model::{Account, AccountId, BotId, ProviderKind};
use crate::rules::RawOperation;

use super::Refusal;

pub(crate) struct Caller {
    bot: BotId,
    token_hash: [u8; 32],
    arrived: Arc<Snapshot>,
}

impl Caller {
    pub(super) fn bot(&self) -> &BotId {
        &self.bot
    }

    pub(super) fn check_on_arrival(
        &self,
        account: &AccountId,
        operation: Option<&RawOperation>,
    ) -> Result<ProviderKind, Refusal> {
        self.check(&self.arrived, account, operation)
            .map(|account| account.provider)
    }

    pub(super) fn check<'a>(
        &self,
        snapshot: &'a Snapshot,
        account: &AccountId,
        operation: Option<&RawOperation>,
    ) -> Result<&'a Account, Refusal> {
        authenticate(snapshot, &self.token_hash)
            .filter(|bot| *bot == self.bot)
            .ok_or(Refusal::Unauthenticated)?;
        let account = snapshot
            .enabled_account(account)
            .ok_or(Refusal::UnknownAccount)?;
        let permitted = operation.is_none_or(|operation| {
            snapshot
                .rules()
                .may_call_raw(&self.bot, &account.id, operation)
        });
        permitted.then_some(account).ok_or(Refusal::NotPermitted)
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = Refusal;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Refusal> {
        let arrived = state.snapshot();
        let token_hash = bearer_hash(&parts.headers).ok_or(Refusal::Unauthenticated)?;
        let bot = authenticate(&arrived, &token_hash).ok_or(Refusal::Unauthenticated)?;
        Ok(Self {
            bot,
            token_hash,
            arrived,
        })
    }
}

fn bearer_hash(headers: &HeaderMap) -> Option<[u8; 32]> {
    let token = headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    Some(crypto::hash_token(token))
}

fn authenticate(snapshot: &Snapshot, hash: &[u8; 32]) -> Option<BotId> {
    snapshot
        .bots()
        .filter(|bot| bot.enabled)
        .fold(None, |found, bot| {
            match crypto::same_hash(&bot.token_hash, hash) {
                true => Some(bot.id.clone()),
                false => found,
            }
        })
}
