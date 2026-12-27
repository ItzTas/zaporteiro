use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};

use crate::identity::LidMap;
use crate::model::{Account, AccountId, Bot, RouteId};
use crate::rules::Route;
use crate::store::NewRoute;

use super::auth::Session;
use super::bots::named;
use super::chats::{Groups, cached_names, load_names};
use super::gate::Writer;
use super::people::{self, List, Note, notes};
use super::picker::{Picker, picker};
use super::route_form::{self, Checked, Errors, RouteForm};
use super::route_list::{Section, SectionFragment, section, warnings};
use super::{
    Admin, AdminError, Frame, HX_REDIRECT, SectionPage, full_page, rejected_section, render,
    saved_section,
};

const HX_PUSH_URL: HeaderName = HeaderName::from_static("hx-push-url");

type Pairs = Form<Vec<(String, String)>>;

#[derive(Template)]
#[template(path = "routes.html")]
struct RoutesPage {
    frame: Frame,
    sections: Vec<Section>,
}

struct BotChoice {
    id: String,
    name: String,
    chosen: bool,
}

#[derive(Template)]
#[template(path = "route.html", blocks = ["section"])]
struct RoutePage {
    frame: Frame,
    heading: String,
    account: String,
    action: String,
    delete: Option<String>,
    form: RouteForm,
    picker: Picker,
    chat_notes: Note,
    allow_notes: Note,
    block_notes: Note,
    bots: Vec<BotChoice>,
    warnings: Vec<String>,
    unchecked: Option<String>,
}

impl SectionPage for RoutePage {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.as_section().render()
    }
}

struct Place {
    account: Account,
    route: Option<Route>,
}

enum Target {
    New(AccountId),
    Existing(RouteId),
}

pub(super) async fn list(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
) -> Result<Response, AdminError> {
    let gate = admin.gate();
    let (mut accounts, bots, routes) =
        tokio::try_join!(gate.accounts(), gate.bots(), gate.routes())?;
    accounts.sort_by(|one, other| one.id.cmp(&other.id));
    let sections = accounts
        .iter()
        .map(|account| {
            let names = cached_names(&admin, &account.id);
            section(&admin, account, &bots, &routes, names)
        })
        .collect();
    let frame = Frame {
        csrf: Some(session.csrf().to_owned()),
        ..Frame::default()
    };
    render(StatusCode::OK, &RoutesPage { frame, sections })
}

pub(super) async fn of_account(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let (account, names) = load_names(&admin, &AccountId(id)).await?;
    let gate = admin.gate();
    let (bots, routes) = tokio::try_join!(gate.bots(), gate.routes())?;
    let fragment = SectionFragment {
        frame: Frame::default(),
        section: section(&admin, &account, &bots, &routes, Some(names)),
    };
    render(StatusCode::OK, &fragment)
}

pub(super) async fn new(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let id = AccountId(id);
    let (account, bots) = tokio::try_join!(admin.gate().account(&id), known_bots(&admin))?;
    let page = shown_page(&admin, &account, None, &bots, RouteForm::default());
    full_page(page, &session)
}

pub(super) async fn show(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let route = admin.gate().route(&route_id(&id)?).await?;
    let (account, bots) =
        tokio::try_join!(admin.gate().account(&route.account), known_bots(&admin))?;
    let form = RouteForm::of(&route);
    let page = shown_page(&admin, &account, Some(&route), &bots, form);
    full_page(page, &session)
}

pub(super) async fn create(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(pairs): Pairs,
) -> Result<Response, AdminError> {
    save(admin, Target::New(AccountId(id)), pairs).await
}

pub(super) async fn update(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(pairs): Pairs,
) -> Result<Response, AdminError> {
    save(admin, Target::Existing(route_id(&id)?), pairs).await
}

async fn save(
    admin: Admin,
    target: Target,
    pairs: Vec<(String, String)>,
) -> Result<Response, AdminError> {
    let (place, bots) = tokio::try_join!(place(&admin, &target), known_bots(&admin))?;
    let form = RouteForm::from_pairs(pairs);
    let draft = match form.checked(&bots) {
        Ok(draft) => draft,
        Err(errors) => return rejected(&admin, &place, &bots, form, *errors),
    };
    let provider = admin.gate().provider(place.account.provider);
    let resolved = people::resolve(provider, &place.account, draft.numbers()).await;
    let checked = match draft.finish(&resolved) {
        Ok(checked) => checked,
        Err(errors) => return rejected(&admin, &place, &bots, form, *errors),
    };
    let unchecked = resolved.into_unchecked();
    admin
        .clone()
        .gate()
        .exclusively(|writer| write(admin, writer, target, form, checked, unchecked))
        .await
}

async fn write(
    admin: Admin,
    writer: Writer,
    target: Target,
    form: RouteForm,
    checked: Checked,
    unchecked: Vec<String>,
) -> Result<Response, AdminError> {
    let (current, bots) = tokio::try_join!(place(&admin, &target), known_bots(&admin))?;
    if !route_form::all_exist(&checked.bots, &bots) {
        let errors = Errors {
            bots: Some("A chosen bot no longer exists. Choose again.".to_owned()),
            ..Errors::default()
        };
        return rejected(&admin, &current, &bots, form, errors);
    }
    let account = current.account.id;
    let route = match current.route {
        Some(route) => {
            let route = Route {
                matcher: checked.matcher,
                conditions: checked.conditions,
                bots: checked.bots,
                enabled: checked.enabled,
                ..route
            };
            writer.update_route(&route).await?;
            log_write("route updated", &route);
            route
        }
        None => {
            let new = NewRoute {
                account: account.clone(),
                matcher: checked.matcher,
                conditions: checked.conditions,
                bots: checked.bots,
                enabled: checked.enabled,
            };
            let route = Route {
                id: writer.insert_route(new.clone()).await?,
                account: new.account,
                matcher: new.matcher,
                conditions: new.conditions,
                bots: new.bots,
                enabled: new.enabled,
            };
            log_write("route created", &route);
            route
        }
    };
    let applied = writer.apply().await?;
    let account = applied.account(&account).ok_or(AdminError::NotFound)?;
    let bots: Vec<Bot> = applied.bots().cloned().collect();
    let form = RouteForm::of(&route);
    let mut page = shown_page(&admin, account, Some(&route), &bots, form);
    page.unchecked = people::unchecked_notice(&unchecked);
    match target {
        Target::New(_) => created(page, &route.id),
        Target::Existing(_) => saved_section(page, "Route saved."),
    }
}

fn created(page: RoutePage, id: &RouteId) -> Result<Response, AdminError> {
    let mut response = saved_section(page, "Route created.")?;
    let pushed = HeaderValue::try_from(format!("/routes/{}", id.0))
        .expect("a numeric path makes a valid header");
    response.headers_mut().insert(HX_PUSH_URL, pushed);
    Ok(response)
}

pub(super) async fn enable(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(pairs): Pairs,
) -> Result<Response, AdminError> {
    let id = route_id(&id)?;
    let enabled = RouteForm::from_pairs(pairs).enabled;
    admin
        .clone()
        .gate()
        .exclusively(move |writer| set_enabled(admin, writer, id, enabled))
        .await
}

async fn set_enabled(
    admin: Admin,
    writer: Writer,
    id: RouteId,
    enabled: bool,
) -> Result<Response, AdminError> {
    let mut routes = admin.gate().routes().await?;
    let route = routes
        .iter_mut()
        .find(|route| route.id == id)
        .ok_or(AdminError::NotFound)?;
    route.enabled = enabled;
    writer.update_route(route).await?;
    let account = route.account.clone();
    let (action, flash) = match enabled {
        true => ("route enabled", "Route enabled."),
        false => ("route disabled", "Route disabled."),
    };
    log_write(action, route);
    let applied = writer.apply().await?;
    let account = applied.account(&account).ok_or(AdminError::NotFound)?;
    let bots: Vec<Bot> = applied.bots().cloned().collect();
    let names = cached_names(&admin, &account.id);
    let fragment = SectionFragment {
        frame: Frame::default(),
        section: section(&admin, account, &bots, &routes, names),
    };
    saved_section(fragment, flash)
}

pub(super) async fn delete(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let id = route_id(&id)?;
    admin
        .clone()
        .gate()
        .exclusively(|writer| delete_by(admin, writer, id))
        .await
}

async fn delete_by(admin: Admin, writer: Writer, id: RouteId) -> Result<Response, AdminError> {
    let route = admin.gate().route(&id).await?;
    writer.delete_route(route.id.clone()).await?;
    log_write("route deleted", &route);
    writer.apply().await?;
    Ok((StatusCode::NO_CONTENT, [(HX_REDIRECT, "/")]).into_response())
}

fn log_write(action: &str, route: &Route) {
    tracing::info!(account = %route.account.0, route = route.id.0, "{action}");
}

fn route_id(typed: &str) -> Result<RouteId, AdminError> {
    typed.parse().map(RouteId).map_err(|_| AdminError::NotFound)
}

async fn known_bots(admin: &Admin) -> Result<Vec<Bot>, AdminError> {
    Ok(admin.gate().bots().await?)
}

async fn place(admin: &Admin, target: &Target) -> Result<Place, AdminError> {
    let (account, route) = match target {
        Target::New(account) => (account.clone(), None),
        Target::Existing(id) => {
            let route = admin.gate().route(id).await?;
            (route.account.clone(), Some(route))
        }
    };
    Ok(Place {
        account: admin.gate().account(&account).await?,
        route,
    })
}

fn shown_page(
    admin: &Admin,
    account: &Account,
    route: Option<&Route>,
    bots: &[Bot],
    form: RouteForm,
) -> RoutePage {
    let names = cached_names(admin, &account.id);
    admin.gate().lids(&account.id, |lids| {
        route_page(account, route, bots, form, names, lids)
    })
}

fn rejected(
    admin: &Admin,
    place: &Place,
    bots: &[Bot],
    mut form: RouteForm,
    errors: Errors,
) -> Result<Response, AdminError> {
    form.errors = errors;
    let prefix = form.prefix;
    let page = shown_page(admin, &place.account, place.route.as_ref(), bots, form);
    rejected_section(page, prefix)
}

fn route_page(
    account: &Account,
    route: Option<&Route>,
    bots: &[Bot],
    form: RouteForm,
    names: Option<Groups>,
    lids: &LidMap,
) -> RoutePage {
    let id = account.id.0.clone();
    let (heading, action, delete, warnings) = match route {
        None => (
            format!("New route on {id}"),
            format!("/accounts/{id}/routes"),
            None,
            Vec::new(),
        ),
        Some(route) => (
            format!("Route on {id}"),
            format!("/routes/{}", route.id.0),
            Some(format!("/routes/{}/delete", route.id.0)),
            warnings(route, account, bots),
        ),
    };
    let chat_notes = notes(&form.which.chat_typed, lids, List::Matched);
    let beside_chat = other_lines(&form.sender_allow, &form.which.chat_typed);
    let allow_notes = notes(&beside_chat, lids, List::Matched);
    let block_notes = notes(&form.sender_block, lids, List::Blocked);
    let mut sorted: Vec<&Bot> = bots.iter().collect();
    sorted.sort_by(|one, other| one.id.cmp(&other.id));
    let bots = sorted
        .into_iter()
        .map(|bot| BotChoice {
            id: bot.id.0.clone(),
            name: named(bot),
            chosen: form.bots.contains(&bot.id.0),
        })
        .collect();
    RoutePage {
        frame: Frame::default(),
        heading,
        account: id,
        action,
        delete,
        picker: picker(form.which.chat.clone(), names),
        chat_notes,
        allow_notes,
        block_notes,
        bots,
        warnings,
        unchecked: None,
        form,
    }
}

fn other_lines(field: &str, chat: &str) -> String {
    let others: Vec<&str> = field
        .lines()
        .filter(|line| line.trim() != chat.trim())
        .collect();
    others.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::route_list::tests::{CONFLICT, account, bot, route};
    use crate::model::ProviderKind;

    fn page(provider: ProviderKind) -> String {
        let route = route();
        let page = route_page(
            &account(provider),
            Some(&route),
            &[bot()],
            RouteForm::of(&route),
            None,
            &LidMap::default(),
        );
        page.render().unwrap()
    }

    #[test]
    fn the_route_page_warns_of_a_format_conflict() {
        assert!(page(ProviderKind::Test).contains(CONFLICT));
        assert!(!page(ProviderKind::WuzApi).contains("gets nothing"));
    }
}
