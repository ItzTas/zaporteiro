use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;

use crate::app::AppState;
use crate::model::{Account, AccountId, BotId};
use crate::provider::{Provider, RawAnswer, RawCall, RawTarget};
use crate::rules::RawOperation;

use super::{Caller, Refusal, read_body};

pub(crate) async fn pass_through(
    caller: Caller,
    path: Result<Path<(AccountId, String)>, PathRejection>,
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, Refusal> {
    let Path((account, _)) = path.map_err(|_| Refusal::NotPermitted)?;
    let account = caller.account(&account)?;
    let path = request.uri().path().splitn(6, '/').nth(5);
    let call = state
        .providers()
        .for_kind(account.provider)
        .raw_call(request.method(), path.unwrap_or_default());
    let operation = call.as_ref().map(RawCall::operation);
    let passed = forward(&state, &caller, account, call, request).await;
    log_call(&caller.bot, &account.id, operation.as_ref(), &passed);
    passed.map(respond)
}

async fn forward(
    state: &AppState,
    caller: &Caller,
    account: &Account,
    call: Option<RawCall>,
    request: Request,
) -> Result<RawAnswer, Refusal> {
    let (rules, bot) = (caller.snapshot.rules(), &caller.bot);
    let call = call
        .filter(|call| rules.may_call_raw(bot, &account.id, &call.operation()))
        .ok_or(Refusal::NotPermitted)?;
    let query = request.uri().query().map(str::to_owned);
    let body = read_body(request).await?;
    let target = call
        .target(query.as_deref(), &body)
        .map_err(Refusal::Invalid)?;
    let granted = match &target {
        RawTarget::Chat(chat) => state.identities().view(&account.id, |lids| {
            rules.may_send(bot, &account.id, chat, lids)
        }),
        RawTarget::NoChat => true,
    };
    if !granted {
        return Err(Refusal::NotGranted);
    }
    let answer = state
        .providers()
        .for_kind(account.provider)
        .forward_raw(account, &call, query.as_deref(), body)
        .await
        .map_err(Refusal::Provider)?;
    state
        .identities()
        .view(&account.id, |lids| {
            call.restrict(answer, |chat| rules.may_send(bot, &account.id, chat, lids))
        })
        .map_err(Refusal::Provider)
}

fn respond(answer: RawAnswer) -> Response {
    let mut response = Response::new(Body::from(answer.body));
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
    passed: &Result<RawAnswer, Refusal>,
) {
    let (bot, account) = (&bot.0, &account.0);
    let operation = operation.map(|operation| operation.0.as_str());
    match passed {
        Ok(answer) if answer.status.is_success() => {
            let outcome = answer.status.as_u16();
            tracing::info!(%bot, %account, operation, outcome, "raw call answered");
        }
        Ok(answer) => {
            let outcome = answer.status.as_u16();
            tracing::warn!(%bot, %account, operation, outcome, "raw call answered");
        }
        Err(outcome) => tracing::warn!(%bot, %account, operation, %outcome, "raw call refused"),
    }
}
