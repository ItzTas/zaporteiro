use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tokio::sync::OwnedSemaphorePermit;

use crate::app::{AppState, Snapshot};
use crate::body_budget::BodyBudget;
use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::contract::v1::{self, CommandErrorCode, MediaKind};
use crate::crypto;
use crate::identity::Directory;
use crate::model::{Account, AccountId, BotId, ChatId};
use crate::provider::{Capabilities, ExecuteError, Provider, ProviderError, Providers};
use crate::rules::RuleSet;

use self::validate::Access;

pub(crate) mod raw;
mod validate;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Refusal {
    #[error("a valid bot token is required")]
    Unauthenticated,
    #[error("unknown account")]
    UnknownAccount,
    #[error("the request body could not be read")]
    Unreadable(StatusCode),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("the provider of this account does not support the command")]
    Unsupported,
    #[error("the bot is not granted to send there")]
    NotGranted,
    #[error("the bot may not call this operation")]
    NotPermitted,
    #[error("the provider call failed: {0}")]
    Provider(ProviderError),
}

impl Refusal {
    fn status_and_code(&self) -> (StatusCode, CommandErrorCode) {
        match self {
            Refusal::Unauthenticated => {
                (StatusCode::UNAUTHORIZED, CommandErrorCode::Unauthenticated)
            }
            Refusal::UnknownAccount => (StatusCode::NOT_FOUND, CommandErrorCode::UnknownAccount),
            Refusal::Unreadable(status) => (*status, CommandErrorCode::Invalid),
            Refusal::Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, CommandErrorCode::Invalid),
            Refusal::Unsupported => (
                StatusCode::UNPROCESSABLE_ENTITY,
                CommandErrorCode::UnsupportedByProvider,
            ),
            Refusal::NotGranted | Refusal::NotPermitted => {
                (StatusCode::FORBIDDEN, CommandErrorCode::NotGranted)
            }
            Refusal::Provider(_) => (StatusCode::BAD_GATEWAY, CommandErrorCode::ProviderError),
        }
    }
}

impl From<ExecuteError> for Refusal {
    fn from(error: ExecuteError) -> Self {
        match error {
            ExecuteError::Invalid(reason) => Refusal::Invalid(reason),
            ExecuteError::Call(error) => Refusal::Provider(error),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        let error = v1::CommandError {
            code: code as i32,
            message: self.to_string(),
        };
        json_response(status, &error)
    }
}

pub(crate) struct Caller {
    bot: BotId,
    snapshot: Arc<Snapshot>,
}

impl Caller {
    fn account(&self, id: &AccountId) -> Result<&Account, Refusal> {
        self.snapshot
            .account(id)
            .filter(|account| account.enabled)
            .ok_or(Refusal::UnknownAccount)
    }
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = Refusal;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Refusal> {
        let snapshot = state.snapshot();
        let bot = authenticate(&snapshot, &parts.headers).ok_or(Refusal::Unauthenticated)?;
        Ok(Self { bot, snapshot })
    }
}

fn authenticate(snapshot: &Snapshot, headers: &HeaderMap) -> Option<BotId> {
    let token = headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    let hash = crypto::hash_token(token);
    snapshot
        .bots()
        .filter(|bot| bot.enabled)
        .fold(None, |found, bot| {
            match crypto::same_hash(&bot.token_hash, &hash) {
                true => Some(bot.id.clone()),
                false => found,
            }
        })
}

pub(crate) async fn command(
    caller: Caller,
    Path(account): Path<AccountId>,
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, Refusal> {
    let account = caller.account(&account)?;
    let (command, _reservation) = read_command(state.api_bodies(), request, &account.id).await?;
    let performed = perform(
        state.providers(),
        caller.snapshot.rules(),
        state.identities(),
        &caller.bot,
        account,
        &command,
    )
    .await;
    log_command(&caller.bot, &account.id, &command, performed.as_ref().err());
    let result = v1::CommandResult {
        outcome: Some(performed?),
    };
    Ok(json_response(StatusCode::OK, &result))
}

async fn read_body(
    budget: &BodyBudget,
    request: Request,
) -> Result<(Bytes, OwnedSemaphorePermit), Refusal> {
    budget.read(request).await.map_err(Refusal::Unreadable)
}

async fn read_command(
    budget: &BodyBudget,
    request: Request,
    account: &AccountId,
) -> Result<(Kind, OwnedSemaphorePermit), Refusal> {
    let (body, reservation) = read_body(budget, request).await?;
    let command: v1::Command =
        serde_json::from_slice(&body).map_err(|_| Refusal::Invalid("the body is not a command"))?;
    if !command.account_id.is_empty() && command.account_id != account.0 {
        return Err(Refusal::Invalid("the account id does not match the path"));
    }
    let kind = command
        .kind
        .ok_or(Refusal::Invalid("the body has no command"))?;
    Ok((kind, reservation))
}

async fn perform(
    providers: &Providers,
    rules: &RuleSet,
    identities: &Directory,
    bot: &BotId,
    account: &Account,
    command: &Kind,
) -> Result<Outcome, Refusal> {
    let access = validate::access(command).map_err(Refusal::Invalid)?;
    let provider = providers.for_kind(account.provider);
    if !supports(provider.capabilities(), command) {
        return Err(Refusal::Unsupported);
    }
    let granted = identities.view(&account.id, |lids| match &access {
        Access::Chat(chat) => rules.may_send(bot, &account.id, chat, lids),
        Access::Account => rules.has_any_grant(bot, &account.id),
    });
    if !granted {
        return Err(Refusal::NotGranted);
    }
    let mut outcome = provider.execute(account, command).await?;
    if let Outcome::ListGroups(list) = &mut outcome {
        identities.view(&account.id, |lids| {
            list.groups.retain(|group| {
                group.chat.as_ref().is_some_and(|chat| {
                    rules.may_send(bot, &account.id, &ChatId(chat.id.clone()), lids)
                })
            });
        });
    }
    Ok(outcome)
}

fn supports(capabilities: Capabilities, command: &Kind) -> bool {
    match command {
        Kind::SendMedia(command) => match MediaKind::try_from(command.kind).unwrap_or_default() {
            MediaKind::Image => capabilities.media_image,
            MediaKind::Video => capabilities.media_video,
            MediaKind::Audio | MediaKind::VoiceNote => capabilities.media_audio,
            MediaKind::Document => capabilities.media_document,
            MediaKind::Sticker => capabilities.media_sticker,
            MediaKind::Unspecified => false,
        },
        Kind::SendReaction(_) => capabilities.reactions,
        Kind::SetPresence(_) => capabilities.presence,
        Kind::GetGroupInfo(_) | Kind::ListGroups(_) => capabilities.groups,
        Kind::UpdateParticipants(_) => capabilities.groups && capabilities.participants,
        Kind::SendText(_) | Kind::GetUserInfo(_) | Kind::GetAvatar(_) | Kind::DownloadMedia(_) => {
            true
        }
    }
}

fn command_name(command: &Kind) -> &'static str {
    match command {
        Kind::SendText(_) => "send_text",
        Kind::SendMedia(_) => "send_media",
        Kind::SendReaction(_) => "send_reaction",
        Kind::SetPresence(_) => "set_presence",
        Kind::GetGroupInfo(_) => "get_group_info",
        Kind::ListGroups(_) => "list_groups",
        Kind::UpdateParticipants(_) => "update_participants",
        Kind::GetUserInfo(_) => "get_user_info",
        Kind::GetAvatar(_) => "get_avatar",
        Kind::DownloadMedia(_) => "download_media",
    }
}

fn log_command(bot: &BotId, account: &AccountId, command: &Kind, refusal: Option<&Refusal>) {
    let (bot, account, command) = (&bot.0, &account.0, command_name(command));
    let Some(outcome) = refusal else {
        tracing::info!(%bot, %account, command, outcome = "ok", "command performed");
        return;
    };
    tracing::warn!(%bot, %account, command, %outcome, "command refused");
}

fn json_response(status: StatusCode, body: &impl Serialize) -> Response {
    let body = serde_json::to_vec(body).expect("serializing a contract message cannot fail");
    (status, [(CONTENT_TYPE, "application/json")], body).into_response()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::model::ProviderKind;
    use crate::provider::AnyProvider;
    use crate::provider::wuzapi::Limits;
    use crate::rules::{ChatMatcher, SendGrant};
    use crate::secret::Secret;

    const GROUP: &str = "120363000000000000@g.us";
    const PERSON: &str = "5500000000000@s.whatsapp.net";

    fn providers() -> Providers {
        let limits = Limits {
            command: Duration::from_secs(10),
            media: Duration::from_secs(30),
            answer_bytes: 64 * 1024 * 1024,
        };
        Providers::new(reqwest::Client::new(), limits)
    }

    fn group() -> Option<v1::Chat> {
        Some(v1::Chat {
            id: GROUP.to_owned(),
            kind: 0,
        })
    }

    fn account() -> Account {
        Account {
            id: AccountId("main".to_owned()),
            provider: ProviderKind::Test,
            base_url: "http://provider.internal".parse().unwrap(),
            token: Secret::new("provider-token".to_owned()),
            webhook_secret: Secret::new("webhook-secret".to_owned()),
            enabled: true,
        }
    }

    fn rules() -> RuleSet {
        let bot = crate::model::Bot {
            id: BotId("alpha".to_owned()),
            name: "alpha".to_owned(),
            delivery: None,
            format: crate::model::Format::Canonical,
            token_hash: [0; 32],
            signing_secret: Secret::new("signing".to_owned()),
            enabled: true,
        };
        let grant = SendGrant {
            bot: bot.id.clone(),
            account: account().id,
            matcher: ChatMatcher::AllGroups,
        };
        RuleSet::new(Vec::new(), vec![grant], Vec::new(), &[bot])
    }

    #[tokio::test]
    async fn capabilities_are_checked_before_the_grant() {
        let providers = providers();
        let update = Kind::UpdateParticipants(v1::UpdateParticipants {
            chat: group(),
            action: v1::ParticipantAction::Add as i32,
            participant_ids: vec![PERSON.to_owned()],
        });
        let identities = Directory::default();
        let ungranted = BotId("beta".to_owned());
        let (rules, account) = (rules(), account());

        let refused = perform(
            &providers,
            &rules,
            &identities,
            &ungranted,
            &account,
            &update,
        )
        .await;

        assert!(matches!(refused, Err(Refusal::Unsupported)));
    }

    #[tokio::test]
    async fn unsupported_command_is_rejected_before_provider() {
        let providers = providers();
        let AnyProvider::Test(provider) = providers.for_kind(ProviderKind::Test) else {
            panic!("the test provider serves the test kind");
        };
        let update = Kind::UpdateParticipants(v1::UpdateParticipants {
            chat: group(),
            action: v1::ParticipantAction::Add as i32,
            participant_ids: vec![PERSON.to_owned()],
        });
        let text = Kind::SendText(v1::SendText {
            chat: group(),
            text: "hello".to_owned(),
            ..v1::SendText::default()
        });
        let identities = Directory::default();
        let bot = BotId("alpha".to_owned());
        let (rules, account) = (rules(), account());

        let refused = perform(&providers, &rules, &identities, &bot, &account, &update).await;

        assert!(matches!(refused, Err(Refusal::Unsupported)));
        assert_eq!(provider.calls(), 0);
        let supported = perform(&providers, &rules, &identities, &bot, &account, &text).await;
        assert!(supported.is_ok());
        assert_eq!(provider.calls(), 1);
    }
}
