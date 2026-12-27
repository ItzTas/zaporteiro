use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;

use crate::app::AppState;
use crate::model::{AccountId, BotId};
use crate::provider::{Provider, RawAnswer, RawCall, RawTarget};
use crate::rules::RawOperation;

use super::caller::Caller;
use super::{Refusal, read_body};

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
    log_call(caller.bot(), &account, operation.as_ref(), &passed);
    passed.map(respond)
}

async fn forward(
    state: &AppState,
    caller: &Caller,
    account: &AccountId,
    call: Option<RawCall>,
    request: Request,
) -> Result<RawAnswer, Refusal> {
    let call = call.ok_or(Refusal::NotPermitted)?;
    let operation = call.operation();
    caller.check_on_arrival(account, Some(&operation))?;
    let query = request.uri().query().map(str::to_owned);
    let (body, _reservation) = read_body(state.api_bodies(), request).await?;
    let target = call
        .target(query.as_deref(), &body)
        .map_err(Refusal::Invalid)?;
    let snapshot = state.snapshot();
    let account = caller.check(&snapshot, account, Some(&operation))?;
    let (rules, bot) = (snapshot.rules(), caller.bot());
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
    call.restrict(answer, |groups| {
        state.identities().view(&account.id, |lids| {
            groups.retain(|(chat, _)| rules.may_send(bot, &account.id, chat, lids));
        });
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
