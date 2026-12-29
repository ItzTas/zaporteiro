use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;

use crate::app::AppState;
use crate::model::{AccountId, BotId};
use crate::provider::{Provider, RawAnswer, RawCall, RawTarget};
use crate::rules::RawOperation;

use super::Refusal;
use super::caller::Caller;
use super::downloads::{self, Slot};

pub(crate) async fn pass_through(
    caller: Caller,
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, Refusal> {
    let mut segments = request.uri().path().splitn(6, '/').skip(3);
    let account = AccountId(segments.next().unwrap_or_default().to_owned());
    let provider = caller.check_on_arrival(&account, None)?;
    let path = segments.nth(1).unwrap_or_default();
    let call = state
        .providers()
        .for_kind(provider)
        .raw_call(request.method(), path);
    let operation = call.as_ref().map(RawCall::operation);
    let passed = forward(&state, &caller, &account, call, request).await;
    let logged = passed.as_ref().map(|(answer, _)| answer.status);
    log_call(caller.bot(), &account, operation.as_ref(), logged);
    passed.map(|(answer, slot)| respond(answer, slot))
}

async fn forward(
    state: &AppState,
    caller: &Caller,
    account: &AccountId,
    call: Option<RawCall>,
    request: Request,
) -> Result<(RawAnswer, Option<Slot>), Refusal> {
    let call = call.ok_or(Refusal::NotPermitted)?;
    let operation = call.operation();
    caller.check_on_arrival(account, Some(&operation))?;
    let query = request.uri().query().map(str::to_owned);
    let budget = state.api_bodies();
    let (body, reservation) = match call.is_download() {
        true => budget.read_at_most(request, downloads::BODY_LIMIT).await,
        false => budget.read(request).await,
    }
    .map_err(Refusal::Unreadable)?;
    let target = call
        .target(query.as_deref(), &body)
        .map_err(Refusal::Invalid)?;
    let (slot, _reservation) = match call.is_download() {
        true => {
            drop(reservation);
            (Some(state.downloads().slot().await), None)
        }
        false => (None, Some(reservation)),
    };
    let snapshot = state.snapshot();
    let account = caller.check(&snapshot, account, Some(&operation))?;
    let (bot, now) = (caller.bot(), state.now());
    let granted = match &target {
        RawTarget::Chat(chat) => state.identities().view(&account.id, |lids| {
            snapshot.may_send(bot, &account.id, chat, lids, now)
        }),
        RawTarget::NoChat => true,
    };
    if !granted {
        return Err(Refusal::NotGranted);
    }
    call.check_size(&body).map_err(Refusal::Invalid)?;
    let answer = state
        .providers()
        .for_kind(account.provider)
        .forward_raw(account, &call, query.as_deref(), body)
        .await
        .map_err(Refusal::Provider)?;
    let answer = call.restrict(answer, |groups| {
        state.identities().view(&account.id, |lids| {
            groups.retain(|(chat, _)| snapshot.may_send(bot, &account.id, chat, lids, now));
        });
    });
    Ok((answer.map_err(Refusal::Provider)?, slot))
}

fn respond(answer: RawAnswer, slot: Option<Slot>) -> Response {
    let body = match slot {
        Some(slot) => slot.answer(answer.body),
        None => Body::from(answer.body),
    };
    let mut response = Response::new(body);
    *response.status_mut() = answer.status;
    if let Some(content_type) = answer.content_type {
        response.headers_mut().insert(CONTENT_TYPE, content_type);
    }
    response
}

fn log_call(
    bot: &BotId,
    account: &AccountId,
    operation: Option<&RawOperation>,
    passed: Result<StatusCode, &Refusal>,
) {
    let (bot, account) = (&bot.0, &account.0);
    let operation = operation.map(|operation| operation.0.as_str());
    match passed {
        Ok(status) if status.is_success() => {
            let outcome = status.as_u16();
            tracing::info!(%bot, %account, operation, outcome, "raw call answered");
        }
        Ok(status) => {
            let outcome = status.as_u16();
            tracing::warn!(%bot, %account, operation, outcome, "raw call answered");
        }
        Err(outcome) => tracing::warn!(%bot, %account, operation, %outcome, "raw call refused"),
    }
}
