use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use crate::app::Snapshot;
use crate::crypto;
use crate::model::{Bot, BotId, DeliveryTarget, Format, ProviderKind};
use crate::rules::Route;
use crate::secret::Secret;

use super::auth::Session;
use super::gate::Writer;
use super::{
    Admin, AdminError, Frame, HX_REDIRECT, Lost, SectionPage, full_page, input, rejected_section,
    saved_section,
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

const FORMATS: [(&str, &str); 5] = [
    ("canonical", "Canonical events"),
    ("raw:wuzapi", "Raw WuzAPI events"),
    ("canonical+raw:wuzapi", "Canonical and raw WuzAPI events"),
    ("raw:gowa", "Raw GOWA events"),
    ("canonical+raw:gowa", "Canonical and raw GOWA events"),
];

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
    fn choices(&self) -> [(&'static str, &'static str); 5] {
        FORMATS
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

#[derive(Debug, PartialEq, Eq)]
struct Conflict {
    route: i64,
    account: String,
}

#[derive(Template)]
#[template(path = "bots.html", blocks = ["section"])]
struct BotsPage {
    frame: Frame,
    secrets: Vec<Shown>,
    bots: Vec<Row>,
    new: BotForm,
}

#[derive(Template)]
#[template(path = "bot.html", blocks = ["section"])]
struct BotPage {
    frame: Frame,
    secrets: Vec<Shown>,
    name: String,
    form: BotForm,
    conflicts: Vec<Conflict>,
}

impl SectionPage for BotsPage {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.as_section().render()
    }
}

impl SectionPage for BotPage {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.as_section().render()
    }
}

pub(super) async fn list(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
) -> Result<Response, AdminError> {
    full_page(load_list(&admin).await?, &session)
}

pub(super) async fn show(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let bot = admin.gate().bot(&BotId(id)).await?;
    full_page(applied_page(&admin.gate().snapshot(), bot), &session)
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
        .bots()
        .await?
        .iter()
        .any(|bot| bot.id.0 == fields.id);
    let exists = "A bot with this id already exists. Choose another id.";
    let id_error = input::id_error(&fields.id, taken, exists);
    let settings = match (checked(&fields), id_error) {
        (Ok(settings), None) => settings,
        (settings, id_error) => {
            let mut errors = settings.err().unwrap_or_default();
            errors.id = id_error;
            let mut page = load_list(&admin).await?;
            page.new = typed(fields, "new", errors);
            page.new.creating = true;
            return rejected_section(page, "new");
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
    writer
        .upsert_bot(&bot)
        .await
        .map_err(|error| error.losing(Lost::BothSecrets))?;
    tracing::info!(bot = %bot.id.0, "bot created");
    let applied = writer.apply_losing(Lost::BothSecrets).await?;
    let mut page = list_of(applied.bots());
    page.secrets = vec![Shown::token(token), Shown::signing_secret(signing_secret)];
    saved_section(page, "Bot created.")
}

pub(super) async fn update(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(fields): Form<Fields>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .gate()
        .exclusively(|writer| update_from(admin, writer, BotId(id), fields))
        .await
}

async fn update_from(
    admin: Admin,
    writer: Writer,
    id: BotId,
    fields: Fields,
) -> Result<Response, AdminError> {
    let current = admin.gate().bot(&id).await?;
    let settings = match checked(&fields) {
        Ok(settings) => settings,
        Err(errors) => {
            let mut page = applied_page(&admin.gate().snapshot(), current);
            page.form = typed(fields, "edit", errors);
            page.form.id = id.0;
            return rejected_section(page, "edit");
        }
    };
    let bot = Bot {
        name: settings.name,
        delivery: settings.delivery,
        format: settings.format,
        enabled: settings.enabled,
        ..current
    };
    writer.upsert_bot(&bot).await?;
    tracing::info!(bot = %bot.id.0, "bot updated");
    let applied = writer.apply().await?;
    saved_section(applied_page(&applied, bot), "Bot saved.")
}

pub(super) async fn delete(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .gate()
        .exclusively(|writer| delete_by(admin, writer, BotId(id)))
        .await
}

async fn delete_by(admin: Admin, writer: Writer, id: BotId) -> Result<Response, AdminError> {
    admin.gate().bot(&id).await?;
    writer.delete_bot(&id).await?;
    tracing::info!(bot = %id.0, "bot deleted");
    writer.apply().await?;
    Ok((StatusCode::NO_CONTENT, [(HX_REDIRECT, "/bots")]).into_response())
}

pub(super) async fn rotate_token(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .gate()
        .exclusively(|writer| replace_token(admin, writer, BotId(id)))
        .await
}

async fn replace_token(admin: Admin, writer: Writer, id: BotId) -> Result<Response, AdminError> {
    let mut bot = admin.gate().bot(&id).await?;
    let token = crypto::new_token();
    bot.token_hash = crypto::hash_token(token.expose());
    writer
        .upsert_bot(&bot)
        .await
        .map_err(|error| error.losing(Lost::OneSecret))?;
    tracing::info!(bot = %bot.id.0, "bot token rotated");
    let applied = writer.apply_losing(Lost::OneSecret).await?;
    let page = applied_page(&applied, bot);
    rotated(page, "Token rotated.", Shown::token(token))
}

pub(super) async fn rotate_signing_secret(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    admin
        .clone()
        .gate()
        .exclusively(|writer| replace_signing_secret(admin, writer, BotId(id)))
        .await
}

async fn replace_signing_secret(
    admin: Admin,
    writer: Writer,
    id: BotId,
) -> Result<Response, AdminError> {
    let mut bot = admin.gate().bot(&id).await?;
    let signing_secret = crypto::new_token();
    bot.signing_secret = signing_secret.clone();
    writer
        .upsert_bot(&bot)
        .await
        .map_err(|error| error.losing(Lost::OneSecret))?;
    tracing::info!(bot = %bot.id.0, "bot signing secret rotated");
    let applied = writer.apply_losing(Lost::OneSecret).await?;
    let shown = Shown::signing_secret(signing_secret);
    let page = applied_page(&applied, bot);
    rotated(page, "Signing secret rotated.", shown)
}

fn rotated(mut page: BotPage, flash: &'static str, shown: Shown) -> Result<Response, AdminError> {
    page.secrets = vec![shown];
    saved_section(page, flash)
}

async fn load_list(admin: &Admin) -> Result<BotsPage, AdminError> {
    let bots = admin.gate().bots().await?;
    Ok(list_of(bots.iter()))
}

fn list_of<'a>(bots: impl Iterator<Item = &'a Bot>) -> BotsPage {
    let mut bots: Vec<&Bot> = bots.collect();
    bots.sort_by(|one, other| one.id.cmp(&other.id));
    BotsPage {
        frame: Frame::default(),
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
        format: format_name(bot.format),
    }
}

pub(super) fn format_name(format: Format) -> String {
    let value = format.to_string();
    let named = FORMATS.iter().find(|(known, _)| *known == value);
    named.map_or(value, |(_, name)| (*name).to_owned())
}

pub(super) fn named(bot: &Bot) -> String {
    match bot.enabled {
        true => bot.name.clone(),
        false => format!("{} (disabled)", bot.name),
    }
}

fn applied_page(applied: &Snapshot, bot: Bot) -> BotPage {
    let routes = applied.accounts().flat_map(|account| {
        let routes = applied.rules().routes_of(&account.id);
        routes.iter().map(move |route| (account.provider, route))
    });
    let conflicts = conflicts(&bot, routes);
    page_of(bot, conflicts)
}

fn conflicts<'a>(
    bot: &Bot,
    routes: impl Iterator<Item = (ProviderKind, &'a Route)>,
) -> Vec<Conflict> {
    let mut conflicts: Vec<Conflict> = routes
        .filter(|(provider, route)| route.bots.contains(&bot.id) && !bot.format.accepts(*provider))
        .map(|(_, route)| Conflict {
            route: route.id.0,
            account: route.account.0.clone(),
        })
        .collect();
    conflicts.sort_by_key(|conflict| conflict.route);
    conflicts
}

fn page_of(bot: Bot, conflicts: Vec<Conflict>) -> BotPage {
    BotPage {
        frame: Frame::default(),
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
        conflicts,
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
    let name = input::name(&fields.name);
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

fn checked_delivery(typed: &str) -> Result<Option<DeliveryTarget>, &'static str> {
    if typed.trim().is_empty() {
        return Ok(None);
    }
    input::http_url(typed).map(|url| Some(DeliveryTarget::Http { url }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AccountId, RouteId};
    use crate::rules::{ChatMatcher, Conditions};

    #[test]
    fn the_bot_page_links_the_routes_of_a_format_conflict() {
        let bot = Bot {
            id: BotId("alpha".to_owned()),
            name: "Alpha bot".to_owned(),
            delivery: None,
            format: Format::Raw(ProviderKind::WuzApi),
            token_hash: crypto::hash_token("token"),
            signing_secret: Secret::new("signing".to_owned()),
            enabled: true,
        };
        let route = Route {
            id: RouteId(1),
            account: AccountId("main".to_owned()),
            matcher: ChatMatcher::Account,
            conditions: Conditions::default().validate().unwrap(),
            bots: [bot.id.clone()].into(),
            enabled: true,
        };
        let page = |provider| {
            let found = conflicts(&bot, [(provider, &route)].into_iter());
            page_of(bot.clone(), found).render().unwrap()
        };
        let conflict = r#"<a href="/routes/1">route 1 on main</a>: its format does not fit"#;

        assert!(page(ProviderKind::Test).contains(conflict));
        assert!(!page(ProviderKind::WuzApi).contains("gets nothing"));
    }
}
