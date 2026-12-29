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
use super::gate::Writer;
use super::{
    Admin, AdminError, Frame, SectionPage, full_page, input, rejected_section, render,
    saved_section,
};

const GATEWAYS: [(&str, &str); 2] = [("wuzapi", "WuzAPI"), ("gowa", "GOWA")];

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Fields {
    id: String,
    provider: String,
    base_url: String,
    token: String,
    webhook_secret: String,
    enabled: Option<String>,
}

#[derive(Default, PartialEq)]
struct Errors {
    id: Option<&'static str>,
    provider: Option<&'static str>,
    base_url: Option<&'static str>,
    token: Option<&'static str>,
    webhook_secret: Option<&'static str>,
}

struct AccountForm {
    prefix: String,
    creating: bool,
    id: String,
    provider: String,
    base_url: String,
    enabled: bool,
    errors: Errors,
}

impl AccountForm {
    fn gateways(&self) -> [(&'static str, &'static str); 2] {
        GATEWAYS
    }
}

struct Row {
    id: String,
    gateway: String,
    enabled: bool,
    capabilities: String,
    open: bool,
    form: AccountForm,
}

#[derive(Template)]
#[template(path = "accounts.html", blocks = ["section"])]
struct AccountsPage {
    frame: Frame,
    accounts: Vec<Row>,
    new: AccountForm,
}

impl SectionPage for AccountsPage {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.as_section().render()
    }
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
    full_page(load(&admin).await?, &session)
}

pub(super) async fn create(
    State(admin): State<Admin>,
    Form(fields): Form<Fields>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .gate()
        .exclusively(|writer| create_from(admin, writer, fields))
        .await
}

async fn create_from(admin: Admin, writer: Writer, fields: Fields) -> Result<Response, AdminError> {
    let taken = admin
        .gate()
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
            return rejected_section(page, "new");
        }
    };
    writer.upsert_account(&account).await?;
    admin.chats().forget(&account.id);
    tracing::info!(account = %account.id.0, "account created");
    let applied = writer.apply().await?;
    saved(&admin, &applied, "Account created.")
}

pub(super) async fn update(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(fields): Form<Fields>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .gate()
        .exclusively(|writer| update_from(admin, writer, AccountId(id), fields))
        .await
}

async fn update_from(
    admin: Admin,
    writer: Writer,
    id: AccountId,
    fields: Fields,
) -> Result<Response, AdminError> {
    let current = admin.gate().account(&id).await?;
    let account = match checked(&fields, &current) {
        Ok(account) => account,
        Err(errors) => {
            let mut page = load(&admin).await?;
            let prefix = format!("edit-{}_form", id.0);
            if let Some(row) = page.accounts.iter_mut().find(|row| row.id == id.0) {
                row.open = true;
                row.form = typed(fields, prefix.clone(), errors);
            }
            return rejected_section(page, &prefix);
        }
    };
    writer.upsert_account(&account).await?;
    admin.chats().forget(&id);
    tracing::info!(account = %id.0, "account updated");
    let applied = writer.apply().await?;
    saved(&admin, &applied, "Account saved.")
}

pub(super) async fn delete(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .gate()
        .exclusively(|writer| delete_by(admin, writer, AccountId(id)))
        .await
}

async fn delete_by(admin: Admin, writer: Writer, id: AccountId) -> Result<Response, AdminError> {
    admin.gate().account(&id).await?;
    writer.delete_account(&id).await?;
    admin.chats().forget(&id);
    tracing::info!(account = %id.0, "account deleted");
    let applied = writer.apply().await?;
    saved(&admin, &applied, "Account deleted.")
}

pub(super) async fn status(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let snapshot = admin.gate().snapshot();
    let account = snapshot
        .account(&AccountId(id))
        .ok_or(AdminError::NotFound)?;
    let provider = admin.gate().provider(account.provider);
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

async fn load(admin: &Admin) -> Result<AccountsPage, AdminError> {
    let accounts = admin.gate().accounts().await?;
    Ok(page_of(admin, accounts.iter()))
}

fn page_of<'a>(admin: &Admin, accounts: impl Iterator<Item = &'a Account>) -> AccountsPage {
    let mut accounts: Vec<&Account> = accounts.collect();
    accounts.sort_by(|one, other| one.id.cmp(&other.id));
    let rows = accounts.into_iter().map(|account| row(admin, account));
    AccountsPage {
        frame: Frame::default(),
        accounts: rows.collect(),
        new: AccountForm {
            prefix: "new".to_owned(),
            creating: true,
            id: String::new(),
            provider: ProviderKind::WuzApi.to_string(),
            base_url: String::new(),
            enabled: true,
            errors: Errors::default(),
        },
    }
}

fn row(admin: &Admin, account: &Account) -> Row {
    let provider = admin.gate().provider(account.provider);
    let id = account.id.0.clone();
    Row {
        gateway: gateway_name(account.provider),
        enabled: account.enabled,
        capabilities: capability_names(provider.capabilities()),
        open: false,
        form: AccountForm {
            prefix: format!("edit-{id}_form"),
            creating: false,
            id: id.clone(),
            provider: account.provider.to_string(),
            base_url: account.base_url.to_string(),
            enabled: account.enabled,
            errors: Errors::default(),
        },
        id,
    }
}

fn gateway_name(provider: ProviderKind) -> String {
    let value = provider.to_string();
    let named = GATEWAYS.iter().find(|(known, _)| *known == value);
    named.map_or(value, |(_, name)| (*name).to_owned())
}

fn capability_names(capabilities: Capabilities) -> String {
    let names = [
        (capabilities.groups, "groups"),
        (capabilities.reactions, "reactions"),
        (capabilities.polls, "polls"),
        (capabilities.participants, "participants"),
        (capabilities.presence, "presence"),
        (capabilities.presence_recording, "recording presence"),
        (capabilities.media_image, "images"),
        (capabilities.media_audio, "audio"),
        (capabilities.media_video, "video"),
        (capabilities.media_document, "documents"),
        (capabilities.media_sticker, "stickers"),
        (capabilities.media_gif, "gifs"),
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
        provider: fields.provider,
        base_url: fields.base_url,
        enabled: fields.enabled.is_some(),
        errors,
    }
}

fn saved(admin: &Admin, applied: &Snapshot, flash: &'static str) -> Result<Response, AdminError> {
    saved_section(page_of(admin, applied.accounts()), flash)
}

fn checked_new(fields: &Fields, taken: bool) -> Result<Account, Errors> {
    let exists = "An account with this id already exists. Choose another id.";
    let id_error = input::id_error(&fields.id, taken, exists);
    let provider = gateway(&fields.provider);
    let base_url = input::http_url(&fields.base_url);
    let token = token(fields, provider, None, "Enter the token.");
    let webhook_secret = secret(&fields.webhook_secret, None, "Enter the webhook secret.");
    match (provider, base_url, token, webhook_secret) {
        (Ok(provider), Ok(base_url), Ok(token), Ok(webhook_secret)) if id_error.is_none() => {
            Ok(Account {
                id: AccountId(fields.id.clone()),
                provider,
                base_url,
                token,
                webhook_secret,
                enabled: fields.enabled.is_some(),
            })
        }
        (provider, base_url, token, webhook_secret) => Err(Errors {
            id: id_error,
            provider: provider.err(),
            base_url: base_url.err(),
            token: token.err(),
            webhook_secret: webhook_secret.err(),
        }),
    }
}

fn checked(fields: &Fields, current: &Account) -> Result<Account, Errors> {
    let provider = gateway(&fields.provider);
    let base_url = input::http_url(&fields.base_url);
    let moved = base_url.as_ref().is_ok_and(|url| *url != current.base_url);
    let replaced = provider.is_ok_and(|provider| provider != current.provider);
    let kept_token = (!moved && !replaced).then_some(&current.token);
    let token = token(
        fields,
        provider,
        kept_token,
        "Type the token again to change the gateway or the base URL.",
    );
    let webhook_secret = secret(
        &fields.webhook_secret,
        Some(&current.webhook_secret),
        "Enter the webhook secret.",
    );
    match (provider, base_url, token, webhook_secret) {
        (Ok(provider), Ok(base_url), Ok(token), Ok(webhook_secret)) => Ok(Account {
            id: current.id.clone(),
            provider,
            base_url,
            token,
            webhook_secret,
            enabled: fields.enabled.is_some(),
        }),
        (provider, base_url, token, webhook_secret) => Err(Errors {
            id: None,
            provider: provider.err(),
            base_url: base_url.err(),
            token: token.err(),
            webhook_secret: webhook_secret.err(),
        }),
    }
}

fn gateway(typed: &str) -> Result<ProviderKind, &'static str> {
    typed.parse().map_err(|_| "Choose a gateway from the list.")
}

fn token(
    fields: &Fields,
    gateway: Result<ProviderKind, &'static str>,
    kept: Option<&Secret>,
    missing: &'static str,
) -> Result<Secret, &'static str> {
    let token = secret(&fields.token, kept, missing)?;
    if gateway == Ok(ProviderKind::Gowa) && !token.expose().contains(':') {
        return Err("Enter the user name and password of GOWA as user:password.");
    }
    Ok(token)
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
