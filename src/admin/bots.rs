use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use crate::crypto;
use crate::model::{Bot, BotId, DeliveryTarget, Format};
use crate::secret::Secret;

use super::auth::Session;
use super::{
    Admin, AdminError, HX_REDIRECT, http_url, is_slug, rejected_section, render, saved_section,
};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Fields {
    id: String,
    name: String,
    delivery_url: String,
    format: String,
    enabled: Option<String>,
}

#[derive(Default, PartialEq)]
struct Errors {
    id: Option<&'static str>,
    name: Option<&'static str>,
    delivery_url: Option<&'static str>,
    format: Option<&'static str>,
}

struct BotForm {
    prefix: &'static str,
    creating: bool,
    id: String,
    name: String,
    delivery_url: String,
    format: String,
    enabled: bool,
    errors: Errors,
}

impl BotForm {
    fn choices(&self) -> [(&'static str, &'static str); 3] {
        [
            ("canonical", "Canonical events"),
            ("raw:wuzapi", "Raw WuzAPI events"),
            ("canonical+raw:wuzapi", "Canonical and raw WuzAPI events"),
        ]
    }
}

struct Settings {
    name: String,
    delivery: Option<DeliveryTarget>,
    format: Format,
    enabled: bool,
}

struct Shown {
    field: &'static str,
    label: &'static str,
    value: Secret,
}

impl Shown {
    fn token(value: Secret) -> Self {
        Self {
            field: "bot-token",
            label: "Token",
            value,
        }
    }

    fn signing_secret(value: Secret) -> Self {
        Self {
            field: "bot-signing-secret",
            label: "Signing secret",
            value,
        }
    }
}

struct Row {
    id: String,
    name: String,
    enabled: bool,
    delivery: String,
    format: String,
}

#[derive(Template)]
#[template(path = "bots.html", blocks = ["section"])]
struct BotsPage {
    csrf: Option<String>,
    fragment: bool,
    flash: Option<&'static str>,
    secrets: Vec<Shown>,
    bots: Vec<Row>,
    new: BotForm,
}

#[derive(Template)]
#[template(path = "bot.html", blocks = ["section"])]
struct BotPage {
    csrf: Option<String>,
    fragment: bool,
    flash: Option<&'static str>,
    secrets: Vec<Shown>,
    name: String,
    form: BotForm,
}

pub(super) async fn list(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
) -> Result<Response, AdminError> {
    let mut page = load_list(&admin).await?;
    page.csrf = Some(session.csrf().to_owned());
    render(StatusCode::OK, &page)
}

pub(super) async fn show(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let mut page = page_of(find(&admin, &BotId(id)).await?);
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
    let taken = store.bots().await?.iter().any(|bot| bot.id.0 == fields.id);
    let id_error = match (is_slug(&fields.id), taken) {
        (false, _) => Some("Use 1 to 40 lowercase letters, digits or hyphens."),
        (true, true) => Some("A bot with this id already exists. Choose another id."),
        (true, false) => None,
    };
    let settings = match (checked(&fields), id_error) {
        (Ok(settings), None) => settings,
        (settings, id_error) => {
            let mut errors = settings.err().unwrap_or_default();
            errors.id = id_error;
            let mut page = load_list(&admin).await?;
            page.new = typed(fields, "new", errors);
            page.new.creating = true;
            page.fragment = true;
            return rejected_section(&page.as_section(), "new");
        }
    };
    let token = crypto::new_token();
    let signing_secret = crypto::new_token();
    let bot = Bot {
        id: BotId(fields.id),
        name: settings.name,
        delivery: settings.delivery,
        format: settings.format,
        token_hash: crypto::hash_token(token.expose()),
        signing_secret: signing_secret.clone(),
        enabled: settings.enabled,
    };
    store.upsert_bot(&bot).await?;
    tracing::info!(bot = %bot.id.0, "bot created");
    let applied = admin.apply_new_secret().await?;
    let mut page = list_of(applied.bots());
    page.fragment = true;
    page.flash = Some("Bot created.");
    page.secrets = vec![Shown::token(token), Shown::signing_secret(signing_secret)];
    saved_section(&page.as_section())
}

pub(super) async fn update(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(fields): Form<Fields>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .exclusively(update_from(admin, BotId(id), fields))
        .await
}

async fn update_from(admin: Admin, id: BotId, fields: Fields) -> Result<Response, AdminError> {
    let current = find(&admin, &id).await?;
    let settings = match checked(&fields) {
        Ok(settings) => settings,
        Err(errors) => {
            let mut page = page_of(current);
            page.form = typed(fields, "edit", errors);
            page.form.id = id.0;
            page.fragment = true;
            return rejected_section(&page.as_section(), "edit");
        }
    };
    let bot = Bot {
        name: settings.name,
        delivery: settings.delivery,
        format: settings.format,
        enabled: settings.enabled,
        ..current
    };
    admin.0.state.store().upsert_bot(&bot).await?;
    tracing::info!(bot = %bot.id.0, "bot updated");
    admin.apply().await?;
    let mut page = page_of(bot);
    page.fragment = true;
    page.flash = Some("Bot saved.");
    saved_section(&page.as_section())
}

pub(super) async fn delete(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin.clone().exclusively(delete_by(admin, BotId(id))).await
}

async fn delete_by(admin: Admin, id: BotId) -> Result<Response, AdminError> {
    find(&admin, &id).await?;
    admin.0.state.store().delete_bot(&id).await?;
    tracing::info!(bot = %id.0, "bot deleted");
    admin.apply().await?;
    Ok((StatusCode::NO_CONTENT, [(HX_REDIRECT, "/bots")]).into_response())
}

pub(super) async fn rotate_token(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .exclusively(replace_token(admin, BotId(id)))
        .await
}

async fn replace_token(admin: Admin, id: BotId) -> Result<Response, AdminError> {
    let mut bot = find(&admin, &id).await?;
    let token = crypto::new_token();
    bot.token_hash = crypto::hash_token(token.expose());
    admin.0.state.store().upsert_bot(&bot).await?;
    tracing::info!(bot = %bot.id.0, "bot token rotated");
    admin.apply_new_secret().await?;
    rotated(bot, "Token rotated.", Shown::token(token))
}

pub(super) async fn rotate_signing_secret(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .exclusively(replace_signing_secret(admin, BotId(id)))
        .await
}

async fn replace_signing_secret(admin: Admin, id: BotId) -> Result<Response, AdminError> {
    let mut bot = find(&admin, &id).await?;
    let signing_secret = crypto::new_token();
    bot.signing_secret = signing_secret.clone();
    admin.0.state.store().upsert_bot(&bot).await?;
    tracing::info!(bot = %bot.id.0, "bot signing secret rotated");
    admin.apply_new_secret().await?;
    let shown = Shown::signing_secret(signing_secret);
    rotated(bot, "Signing secret rotated.", shown)
}

fn rotated(bot: Bot, flash: &'static str, shown: Shown) -> Result<Response, AdminError> {
    let mut page = page_of(bot);
    page.fragment = true;
    page.flash = Some(flash);
    page.secrets = vec![shown];
    saved_section(&page.as_section())
}

async fn find(admin: &Admin, id: &BotId) -> Result<Bot, AdminError> {
    let bots = admin.0.state.store().bots().await?;
    bots.into_iter()
        .find(|bot| bot.id == *id)
        .ok_or(AdminError::NotFound)
}

async fn load_list(admin: &Admin) -> Result<BotsPage, AdminError> {
    let bots = admin.0.state.store().bots().await?;
    Ok(list_of(bots.iter()))
}

fn list_of<'a>(bots: impl Iterator<Item = &'a Bot>) -> BotsPage {
    let mut bots: Vec<&Bot> = bots.collect();
    bots.sort_by(|one, other| one.id.cmp(&other.id));
    BotsPage {
        csrf: None,
        fragment: false,
        flash: None,
        secrets: Vec::new(),
        bots: bots.into_iter().map(row).collect(),
        new: BotForm {
            prefix: "new",
            creating: true,
            id: String::new(),
            name: String::new(),
            delivery_url: String::new(),
            format: Format::Canonical.to_string(),
            enabled: true,
            errors: Errors::default(),
        },
    }
}

fn row(bot: &Bot) -> Row {
    Row {
        id: bot.id.0.clone(),
        name: bot.name.clone(),
        enabled: bot.enabled,
        delivery: delivery_url(bot.delivery.clone()).unwrap_or_else(|| "None".to_owned()),
        format: bot.format.to_string(),
    }
}

fn page_of(bot: Bot) -> BotPage {
    BotPage {
        csrf: None,
        fragment: false,
        flash: None,
        secrets: Vec::new(),
        name: bot.name.clone(),
        form: BotForm {
            prefix: "edit",
            creating: false,
            id: bot.id.0,
            name: bot.name,
            delivery_url: delivery_url(bot.delivery).unwrap_or_default(),
            format: bot.format.to_string(),
            enabled: bot.enabled,
            errors: Errors::default(),
        },
    }
}

fn delivery_url(delivery: Option<DeliveryTarget>) -> Option<String> {
    delivery.map(|DeliveryTarget::Http { url }| url.into())
}

fn typed(fields: Fields, prefix: &'static str, errors: Errors) -> BotForm {
    BotForm {
        prefix,
        creating: false,
        id: fields.id,
        name: fields.name,
        delivery_url: fields.delivery_url,
        format: fields.format,
        enabled: fields.enabled.is_some(),
        errors,
    }
}

fn checked(fields: &Fields) -> Result<Settings, Errors> {
    let name = checked_name(&fields.name);
    let delivery = checked_delivery(&fields.delivery_url);
    let format = fields
        .format
        .parse::<Format>()
        .map_err(|_| "Choose a format from the list.");
    match (name, delivery, format) {
        (Ok(name), Ok(delivery), Ok(format)) => Ok(Settings {
            name,
            delivery,
            format,
            enabled: fields.enabled.is_some(),
        }),
        (name, delivery, format) => Err(Errors {
            id: None,
            name: name.err(),
            delivery_url: delivery.err(),
            format: format.err(),
        }),
    }
}

fn checked_name(typed: &str) -> Result<String, &'static str> {
    let name = typed.trim();
    if !(1..=80).contains(&name.chars().count()) || name.chars().any(char::is_control) {
        return Err("Enter a name of 1 to 80 characters, without control characters.");
    }
    Ok(name.to_owned())
}

fn checked_delivery(typed: &str) -> Result<Option<DeliveryTarget>, &'static str> {
    if typed.trim().is_empty() {
        return Ok(None);
    }
    http_url(typed).map(|url| Some(DeliveryTarget::Http { url }))
}
