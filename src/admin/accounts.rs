use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::{Extension, Form};
use serde::Deserialize;

use crate::app::Snapshot;
use crate::model::{Account, AccountId, ProviderKind};
use crate::provider::{Capabilities, Connection, Provider};
use crate::secret::Secret;

use super::auth::Session;
use super::{Admin, AdminError, http_url, is_slug, rejected_section, render, saved_section};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Fields {
    id: String,
    base_url: String,
    token: String,
    webhook_secret: String,
    enabled: Option<String>,
}

#[derive(Default, PartialEq)]
struct Errors {
    id: Option<&'static str>,
    base_url: Option<&'static str>,
    token: Option<&'static str>,
    webhook_secret: Option<&'static str>,
}

struct AccountForm {
    prefix: String,
    creating: bool,
    id: String,
    base_url: String,
    enabled: bool,
    errors: Errors,
}

struct Row {
    id: String,
    enabled: bool,
    capabilities: String,
    open: bool,
    form: AccountForm,
}

#[derive(Template)]
#[template(path = "accounts.html", blocks = ["section"])]
struct AccountsPage {
    csrf: Option<String>,
    fragment: bool,
    flash: Option<&'static str>,
    accounts: Vec<Row>,
    new: AccountForm,
}

#[derive(Template)]
#[template(path = "status.html")]
struct StatusText {
    text: String,
    failed: bool,
}

pub(super) async fn list(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
) -> Result<Response, AdminError> {
    let mut page = load(&admin).await?;
    page.csrf = Some(session.csrf().to_owned());
    render(StatusCode::OK, &page)
}

pub(super) async fn create(
    State(admin): State<Admin>,
    Form(fields): Form<Fields>,
) -> Result<Response, AdminError> {
    admin.clone().exclusively(create_from(admin, fields)).await
}

async fn create_from(admin: Admin, fields: Fields) -> Result<Response, AdminError> {
    let store = admin.0.state.store();
    let taken = store
        .accounts()
        .await?
        .iter()
        .any(|account| account.id.0 == fields.id);
    let account = match checked_new(&fields, taken) {
        Ok(account) => account,
        Err(errors) => {
            let mut page = load(&admin).await?;
            page.new = typed(fields, "new".to_owned(), errors);
            page.new.creating = true;
            return rejected(page, "new");
        }
    };
    store.upsert_account(&account).await?;
    tracing::info!(account = %account.id.0, "account created");
    let applied = admin.apply().await?;
    saved(&admin, &applied, "Account created.")
}

pub(super) async fn update(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(fields): Form<Fields>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .exclusively(update_from(admin, AccountId(id), fields))
        .await
}

async fn update_from(admin: Admin, id: AccountId, fields: Fields) -> Result<Response, AdminError> {
    let current = find(&admin, &id).await?;
    let account = match checked(&fields, &current) {
        Ok(account) => account,
        Err(errors) => {
            let mut page = load(&admin).await?;
            let prefix = format!("edit-{}", id.0);
            if let Some(row) = page.accounts.iter_mut().find(|row| row.id == id.0) {
                row.open = true;
                row.form = typed(fields, prefix.clone(), errors);
            }
            return rejected(page, &prefix);
        }
    };
    admin.0.state.store().upsert_account(&account).await?;
    tracing::info!(account = %id.0, "account updated");
    let applied = admin.apply().await?;
    saved(&admin, &applied, "Account saved.")
}

pub(super) async fn delete(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .exclusively(delete_by(admin, AccountId(id)))
        .await
}

async fn delete_by(admin: Admin, id: AccountId) -> Result<Response, AdminError> {
    find(&admin, &id).await?;
    admin.0.state.store().delete_account(&id).await?;
    tracing::info!(account = %id.0, "account deleted");
    let applied = admin.apply().await?;
    saved(&admin, &applied, "Account deleted.")
}

pub(super) async fn status(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let snapshot = admin.0.state.snapshot();
    let account = snapshot
        .account(&AccountId(id))
        .ok_or(AdminError::NotFound)?;
    let provider = admin.0.state.providers().for_kind(account.provider);
    let status = match provider.connection(account).await {
        Ok(connection) => StatusText {
            text: describe(connection).to_owned(),
            failed: false,
        },
        Err(error) => StatusText {
            text: format!("Could not check: {error}"),
            failed: true,
        },
    };
    render(StatusCode::OK, &status)
}

fn describe(connection: Connection) -> &'static str {
    match (connection.connected, connection.logged_in) {
        (false, _) => "Not connected",
        (true, false) => "Connected, not logged in",
        (true, true) => "Connected and logged in",
    }
}

async fn find(admin: &Admin, id: &AccountId) -> Result<Account, AdminError> {
    let accounts = admin.0.state.store().accounts().await?;
    accounts
        .into_iter()
        .find(|account| account.id == *id)
        .ok_or(AdminError::NotFound)
}

async fn load(admin: &Admin) -> Result<AccountsPage, AdminError> {
    let accounts = admin.0.state.store().accounts().await?;
    Ok(page_of(admin, accounts.iter()))
}

fn page_of<'a>(admin: &Admin, accounts: impl Iterator<Item = &'a Account>) -> AccountsPage {
    let mut accounts: Vec<&Account> = accounts.collect();
    accounts.sort_by(|one, other| one.id.cmp(&other.id));
    let rows = accounts.into_iter().map(|account| row(admin, account));
    AccountsPage {
        csrf: None,
        fragment: false,
        flash: None,
        accounts: rows.collect(),
        new: AccountForm {
            prefix: "new".to_owned(),
            creating: true,
            id: String::new(),
            base_url: String::new(),
            enabled: true,
            errors: Errors::default(),
        },
    }
}

fn row(admin: &Admin, account: &Account) -> Row {
    let provider = admin.0.state.providers().for_kind(account.provider);
    let id = account.id.0.clone();
    Row {
        enabled: account.enabled,
        capabilities: capability_names(provider.capabilities()),
        open: false,
        form: AccountForm {
            prefix: format!("edit-{id}"),
            creating: false,
            id: id.clone(),
            base_url: account.base_url.to_string(),
            enabled: account.enabled,
            errors: Errors::default(),
        },
        id,
    }
}

fn capability_names(capabilities: Capabilities) -> String {
    let names = [
        (capabilities.groups, "groups"),
        (capabilities.reactions, "reactions"),
        (capabilities.polls, "polls"),
        (capabilities.participants, "participants"),
        (capabilities.presence, "presence"),
        (capabilities.media_image, "images"),
        (capabilities.media_audio, "audio"),
        (capabilities.media_video, "video"),
        (capabilities.media_document, "documents"),
        (capabilities.media_sticker, "stickers"),
    ];
    let supported: Vec<&str> = names
        .into_iter()
        .filter_map(|(supported, name)| supported.then_some(name))
        .collect();
    supported.join(", ")
}

fn typed(fields: Fields, prefix: String, errors: Errors) -> AccountForm {
    AccountForm {
        prefix,
        creating: false,
        id: fields.id,
        base_url: fields.base_url,
        enabled: fields.enabled.is_some(),
        errors,
    }
}

fn rejected(mut page: AccountsPage, form: &str) -> Result<Response, AdminError> {
    page.fragment = true;
    rejected_section(&page.as_section(), form)
}

fn saved(admin: &Admin, applied: &Snapshot, flash: &'static str) -> Result<Response, AdminError> {
    let mut page = page_of(admin, applied.accounts());
    page.fragment = true;
    page.flash = Some(flash);
    saved_section(&page.as_section())
}

fn checked_new(fields: &Fields, taken: bool) -> Result<Account, Errors> {
    let id_error = match (is_slug(&fields.id), taken) {
        (false, _) => Some("Use 1 to 40 lowercase letters, digits or hyphens."),
        (true, true) => Some("An account with this id already exists. Choose another id."),
        (true, false) => None,
    };
    let base_url = http_url(&fields.base_url);
    let token = secret(&fields.token, None, "Enter the WuzAPI token.");
    let webhook_secret = secret(&fields.webhook_secret, None, "Enter the webhook secret.");
    match (base_url, token, webhook_secret) {
        (Ok(base_url), Ok(token), Ok(webhook_secret)) if id_error.is_none() => Ok(Account {
            id: AccountId(fields.id.clone()),
            provider: ProviderKind::WuzApi,
            base_url,
            token,
            webhook_secret,
            enabled: fields.enabled.is_some(),
        }),
        (base_url, token, webhook_secret) => Err(Errors {
            id: id_error,
            base_url: base_url.err(),
            token: token.err(),
            webhook_secret: webhook_secret.err(),
        }),
    }
}

fn checked(fields: &Fields, current: &Account) -> Result<Account, Errors> {
    let base_url = http_url(&fields.base_url);
    let moved = base_url.as_ref().is_ok_and(|url| *url != current.base_url);
    let kept_token = (!moved).then_some(&current.token);
    let token = secret(
        &fields.token,
        kept_token,
        "Type the token again to change the base URL.",
    );
    let webhook_secret = secret(
        &fields.webhook_secret,
        Some(&current.webhook_secret),
        "Enter the webhook secret.",
    );
    match (base_url, token, webhook_secret) {
        (Ok(base_url), Ok(token), Ok(webhook_secret)) => Ok(Account {
            id: current.id.clone(),
            provider: current.provider,
            base_url,
            token,
            webhook_secret,
            enabled: fields.enabled.is_some(),
        }),
        (base_url, token, webhook_secret) => Err(Errors {
            id: None,
            base_url: base_url.err(),
            token: token.err(),
            webhook_secret: webhook_secret.err(),
        }),
    }
}

fn secret(
    typed: &str,
    kept: Option<&Secret>,
    missing: &'static str,
) -> Result<Secret, &'static str> {
    if typed != typed.trim() {
        return Err("Remove the spaces at the start or end.");
    }
    if typed.is_empty() {
        return kept.cloned().ok_or(missing);
    }
    Ok(Secret::new(typed.to_owned()))
}
