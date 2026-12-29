use std::collections::BTreeSet;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use jiff::{SignedDuration, Timestamp};
use tokio::task::spawn;

use crate::app::AppState;
use crate::contract::v1::{self, open_direct_session};
use crate::identity::{LidMap, LidPhone};
use crate::model::{AccountId, BotId, ChatId, ChatKind};
use crate::provider::{Member, Provider};
use crate::store::StoreError;
use crate::store::direct::{Opening, SessionRequest};
use crate::timestamp::to_proto;

use super::caller::Caller;
use super::{Refusal, json_response, serialized, validate};

const BODY_LIMIT: u32 = 64 * 1024;
const NAME_LIMIT: usize = 64;
const PEOPLE_LIMIT: usize = 256;

pub(crate) async fn open(
    caller: Caller,
    Path((account, name)): Path<(AccountId, String)>,
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, Refusal> {
    let bot = caller.bot().clone();
    let opened = open_session(caller, &account, name, &state, request).await;
    log_call("open", &bot, &account, opened.as_ref().err());
    let result = open_direct_session::Result {
        expires_at: Some(to_proto(opened?)),
    };
    Ok(json_response(
        StatusCode::OK,
        Body::from(serialized(&result)),
    ))
}

pub(crate) async fn close(
    caller: Caller,
    Path((account, name)): Path<(AccountId, String)>,
    State(state): State<AppState>,
) -> Result<Response, Refusal> {
    let bot = caller.bot().clone();
    let closed = close_session(caller, &account, name, &state).await;
    log_call("close", &bot, &account, closed.as_ref().err());
    closed.map(|()| StatusCode::NO_CONTENT.into_response())
}

async fn open_session(
    caller: Caller,
    account: &AccountId,
    name: String,
    state: &AppState,
    request: Request,
) -> Result<Timestamp, Refusal> {
    caller.check_on_arrival(account, None)?;
    let (body, reservation) = state
        .api_bodies()
        .read_at_most(request, BODY_LIMIT)
        .await
        .map_err(Refusal::Unreadable)?;
    let wish = wish(caller.bot(), account, name, &body).map_err(Refusal::Invalid)?;
    drop(reservation);
    require_members(&caller, state, &wish).await?;
    finish(state, async move |state| {
        caller.check(&state.snapshot(), &wish.account, None)?;
        let opened = state.store().open_direct_session(&wish, state.now()).await;
        match saved(&state, opened).await? {
            Opening::Open { until } => Ok(until),
            Opening::NotPermitted => Err(Refusal::NoDirectPermission),
            Opening::OfAnotherGroup => {
                Err(Refusal::Invalid("the open session is for another group"))
            }
            Opening::TooMany => Err(Refusal::Invalid("the bot has too many open sessions")),
        }
    })
    .await
}

async fn close_session(
    caller: Caller,
    account: &AccountId,
    name: String,
    state: &AppState,
) -> Result<(), Refusal> {
    caller.check_on_arrival(account, None)?;
    check_name(&name).map_err(Refusal::Invalid)?;
    let account = account.clone();
    finish(state, async move |state| {
        let store = state.store();
        let closed = store
            .close_direct_session(caller.bot(), &account, &name)
            .await;
        saved(&state, closed).await.map(|_| ())
    })
    .await
}

// The work runs in its own task: a caller that goes away must not leave a saved change unapplied.
async fn finish<T, W>(
    state: &AppState,
    work: impl FnOnce(AppState) -> W + Send + 'static,
) -> Result<T, Refusal>
where
    T: Send + 'static,
    W: Future<Output = Result<T, Refusal>> + Send + 'static,
{
    spawn(work(state.clone()))
        .await
        .map_err(|_| Refusal::Unavailable)?
}

async fn saved<T>(state: &AppState, written: Result<T, StoreError>) -> Result<T, Refusal> {
    let value = match written {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "could not save a direct session");
            if error.may_have_saved() {
                state.reload_until_loaded().await;
            }
            return Err(Refusal::Unavailable);
        }
    };
    state.apply_saved().await.map_err(|error| {
        tracing::warn!(%error, "a direct session is saved but not applied yet");
        Refusal::Unavailable
    })?;
    Ok(value)
}

fn check_name(name: &str) -> Result<(), &'static str> {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"_-".contains(&byte);
    if name.is_empty() || name.len() > NAME_LIMIT || !name.bytes().all(allowed) {
        return Err("the session name must have 1 to 64 letters, digits, _ or -");
    }
    Ok(())
}

fn wish(
    bot: &BotId,
    account: &AccountId,
    name: String,
    body: &Bytes,
) -> Result<SessionRequest, &'static str> {
    check_name(&name)?;
    let asked: v1::OpenDirectSession =
        serde_json::from_slice(body).map_err(|_| "the body does not open a session")?;
    let group = validate::canonical(&asked.group_id)?;
    if group.kind() != ChatKind::Group {
        return Err("the group id does not name a group");
    }
    if asked.participant_ids.is_empty() {
        return Err("no participant was named");
    }
    if asked.participant_ids.len() > PEOPLE_LIMIT {
        return Err("a session has at most 256 participants");
    }
    let mut people = BTreeSet::new();
    for id in &asked.participant_ids {
        let person = validate::canonical(id)?;
        if !person.is_person() {
            return Err("an id does not name a person");
        }
        people.insert(person);
    }
    let seconds = i64::from(asked.seconds);
    Ok(SessionRequest {
        bot: bot.clone(),
        account: account.clone(),
        name,
        group,
        people: people.into_iter().collect(),
        wanted: (seconds > 0).then(|| SignedDuration::from_secs(seconds)),
    })
}

async fn require_members(
    caller: &Caller,
    state: &AppState,
    wish: &SessionRequest,
) -> Result<(), Refusal> {
    let snapshot = state.snapshot();
    let account = caller.check(&snapshot, &wish.account, None)?;
    if !snapshot
        .direct()
        .permits(&wish.bot, &wish.account, &wish.group)
    {
        return Err(Refusal::NoDirectPermission);
    }
    let members = state
        .providers()
        .for_kind(account.provider)
        .group_members(account, &wish.group)
        .await
        .map_err(Refusal::Provider)?;
    let found: Option<Vec<&Member>> = state.identities().view(&account.id, |lids| {
        let member_of =
            |person: &ChatId| members.iter().find(|member| goes_by(member, person, lids));
        wish.people.iter().map(member_of).collect()
    });
    let players = found.ok_or(Refusal::Invalid("a participant is not in the group"))?;
    for pair in players.iter().filter_map(|member| member.pair.as_ref()) {
        state.remember(&account.id, pair);
    }
    Ok(())
}

fn goes_by(member: &Member, person: &ChatId, lids: &LidMap) -> bool {
    match &member.pair {
        Some(LidPhone { lid, phone }) => member.id == *person || lid == person || phone == person,
        None => lids.same_person(&member.id, person),
    }
}

fn log_call(action: &str, bot: &BotId, account: &AccountId, refusal: Option<&Refusal>) {
    let (bot, account) = (&bot.0, &account.0);
    let Some(outcome) = refusal else {
        tracing::info!(%bot, %account, action, outcome = "ok", "direct session changed");
        return;
    };
    tracing::warn!(%bot, %account, action, %outcome, "direct session refused");
}
