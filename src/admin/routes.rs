use std::collections::BTreeSet;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Form};

use crate::identity::LidMap;
use crate::model::{Account, AccountId, Bot, BotId, ChatId, ChatKind, RouteId};
use crate::rules::{ChatMatcher, Conditions, Route, TextOp};
use crate::store::NewRoute;

use super::auth::Session;
use super::bots::format_name;
use super::chats::{self, Group, Groups};
use super::gate::Writer;
use super::people::{self, List};
use super::route_form::{self, ACCOUNT_KINDS, Checked, EVENT_KINDS, Errors, RouteForm, name_of};
use super::{
    Admin, AdminError, Frame, HX_REDIRECT, SectionPage, full_page, rejected_section, render,
    saved_section,
};

const HX_PUSH_URL: HeaderName = HeaderName::from_static("hx-push-url");

type Pairs = Form<Vec<(String, String)>>;

struct Item {
    id: i64,
    title: String,
    chat: Option<String>,
    summary: Vec<String>,
    bots: String,
    enabled: bool,
    warnings: Vec<String>,
}

struct Section {
    account: String,
    enabled: bool,
    routes: Vec<Item>,
    loading: bool,
    failed: bool,
}

#[derive(Template)]
#[template(path = "routes.html")]
struct RoutesPage {
    frame: Frame,
    sections: Vec<Section>,
}

#[derive(Template)]
#[template(path = "route_list.html")]
struct SectionFragment {
    frame: Frame,
    section: Section,
}

struct Picker {
    current: String,
    options: Vec<(String, String)>,
    loading: bool,
    failed: bool,
}

#[derive(Template)]
#[template(path = "chats.html")]
struct ChatsFragment {
    picker: Picker,
}

struct Note {
    numbers: Vec<String>,
    notices: Vec<String>,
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

impl SectionPage for SectionFragment {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.render()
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

pub(super) async fn chats(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(pairs): Pairs,
) -> Result<Response, AdminError> {
    let (_, names) = load_names(&admin, &AccountId(id)).await?;
    let current = RouteForm::from_pairs(pairs).chat;
    let fragment = ChatsFragment {
        picker: picker(current, Some(names)),
    };
    render(StatusCode::OK, &fragment)
}

pub(super) async fn new(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let id = AccountId(id);
    let (account, bots) = tokio::try_join!(find_account(&admin, &id), known_bots(&admin))?;
    let page = shown_page(&admin, &account, None, &bots, RouteForm::default());
    full_page(page, &session)
}

pub(super) async fn show(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let route = find_route(&admin, &route_id(&id)?).await?;
    let (account, bots) =
        tokio::try_join!(find_account(&admin, &route.account), known_bots(&admin))?;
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
        .exclusively(|writer| set_enabled(admin, writer, id, enabled))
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
    let route = find_route(&admin, &id).await?;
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

async fn find_account(admin: &Admin, id: &AccountId) -> Result<Account, AdminError> {
    let accounts = admin.gate().accounts().await?;
    accounts
        .into_iter()
        .find(|account| account.id == *id)
        .ok_or(AdminError::NotFound)
}

async fn known_bots(admin: &Admin) -> Result<Vec<Bot>, AdminError> {
    Ok(admin.gate().bots().await?)
}

async fn find_route(admin: &Admin, id: &RouteId) -> Result<Route, AdminError> {
    let routes = admin.gate().routes().await?;
    routes
        .into_iter()
        .find(|route| route.id == *id)
        .ok_or(AdminError::NotFound)
}

async fn place(admin: &Admin, target: &Target) -> Result<Place, AdminError> {
    let (account, route) = match target {
        Target::New(account) => (account.clone(), None),
        Target::Existing(id) => {
            let route = find_route(admin, id).await?;
            (route.account.clone(), Some(route))
        }
    };
    Ok(Place {
        account: find_account(admin, &account).await?,
        route,
    })
}

async fn load_names(admin: &Admin, id: &AccountId) -> Result<(Account, Groups), AdminError> {
    let slot = admin.chats().of(id);
    let account = find_account(admin, id).await?;
    let provider = admin.gate().provider(account.provider);
    let names = slot
        .load(|| admin.gate().now(), chats::fetch(provider, &account))
        .await;
    Ok((account, names))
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
    let chat_notes = notes(&form.chat_typed, lids, List::Matched);
    let allow_notes = notes(&form.sender_allow, lids, List::Matched);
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
        picker: picker(form.chat.clone(), names),
        chat_notes,
        allow_notes,
        block_notes,
        bots,
        warnings,
        unchecked: None,
        form,
    }
}

fn picker(current: String, names: Option<Groups>) -> Picker {
    let groups: &[Group] = match &names {
        Some(Groups::Loaded(groups)) => groups,
        Some(Groups::Failed) | None => &[],
    };
    let mut options: Vec<(String, String)> = groups
        .iter()
        .map(|group| {
            let id = group.id.0.clone();
            let label = match group.name.is_empty() {
                true => id.clone(),
                false => format!("{} ({id})", group.name),
            };
            (id, label)
        })
        .collect();
    let listed = options.iter().any(|(id, _)| *id == current);
    if !current.is_empty() && !listed {
        options.push((current.clone(), current.clone()));
    }
    Picker {
        current,
        options,
        loading: names.is_none(),
        failed: matches!(names, Some(Groups::Failed)),
    }
}

fn notes(field: &str, lids: &LidMap, list: List) -> Note {
    let people: Vec<ChatId> = field
        .lines()
        .map(str::trim)
        .map(|line| ChatId(line.to_owned()))
        .filter(|id| id.kind() == ChatKind::Direct && id.is_canonical())
        .collect();
    let numbers = people
        .iter()
        .filter_map(|lid| {
            let phone = lids.phone_of(lid)?;
            Some(format!("{} is {}", lid.0, people::shown(phone, lids)))
        })
        .collect();
    Note {
        numbers,
        notices: people::notices(&people, lids, list),
    }
}

fn cached_names(admin: &Admin, account: &AccountId) -> Option<Groups> {
    admin.chats().of(account).cached(admin.gate().now())
}

fn section(
    admin: &Admin,
    account: &Account,
    bots: &[Bot],
    routes: &[Route],
    names: Option<Groups>,
) -> Section {
    let groups: &[Group] = match &names {
        Some(Groups::Loaded(groups)) => groups,
        Some(Groups::Failed) | None => &[],
    };
    let routes = admin.gate().lids(&account.id, |lids| {
        routes
            .iter()
            .filter(|route| route.account == account.id)
            .map(|route| item(route, account, bots, groups, lids))
            .collect()
    });
    Section {
        account: account.id.0.clone(),
        enabled: account.enabled,
        routes,
        loading: names.is_none(),
        failed: matches!(names, Some(Groups::Failed)),
    }
}

fn item(route: &Route, account: &Account, bots: &[Bot], groups: &[Group], lids: &LidMap) -> Item {
    let conditions = route.conditions.source();
    let mut warnings = warnings(route, account, bots);
    warnings.extend(lid_notices(&route.matcher, conditions, lids));
    let names: Vec<String> = route
        .bots
        .iter()
        .filter_map(|id| find_bot(bots, id))
        .map(named)
        .collect();
    let chat = match &route.matcher {
        ChatMatcher::Chat(chat) => Some(chat.0.clone()),
        ChatMatcher::AllGroups | ChatMatcher::AllDirect | ChatMatcher::Account => None,
    };
    Item {
        id: route.id.0,
        title: title(&route.matcher, groups, lids),
        chat,
        summary: summary(&route.matcher, conditions, lids),
        bots: match names.is_empty() {
            true => "None".to_owned(),
            false => names.join(", "),
        },
        enabled: route.enabled,
        warnings,
    }
}

fn title(matcher: &ChatMatcher, groups: &[Group], lids: &LidMap) -> String {
    let chat = match matcher {
        ChatMatcher::Chat(chat) => chat,
        ChatMatcher::AllGroups => return "All groups".to_owned(),
        ChatMatcher::AllDirect => return "All direct chats".to_owned(),
        ChatMatcher::Account => return "Account events".to_owned(),
    };
    match chat.kind() {
        ChatKind::Group => groups
            .iter()
            .find(|group| group.id == *chat && !group.name.is_empty())
            .map_or_else(|| "Group".to_owned(), |group| group.name.clone()),
        ChatKind::Direct => {
            let shown = people::shown(chat, lids);
            match shown == chat.0 {
                true => "Direct chat".to_owned(),
                false => shown,
            }
        }
        ChatKind::Other => "Chat".to_owned(),
    }
}

fn summary(matcher: &ChatMatcher, conditions: &Conditions, lids: &LidMap) -> Vec<String> {
    let kinds: Vec<&str> = match &conditions.kinds {
        Some(kinds) => kinds
            .iter()
            .map(|kind| match name_of(&EVENT_KINDS, *kind) {
                ("", _) => "Account events",
                (_, label) => label,
            })
            .collect(),
        None => vec!["Messages"],
    };
    let mut lines = vec![format!("Events: {}", kinds.join(", "))];
    if let Some(account_kinds) = &conditions.account_kinds {
        let labels: Vec<&str> = account_kinds
            .iter()
            .map(|kind| name_of(&ACCOUNT_KINDS, *kind).1)
            .collect();
        lines.push(format!("Account events: {}", labels.join(", ")));
    } else if *matcher == ChatMatcher::Account {
        lines.push("Account events: all".to_owned());
    }
    let listed = |ids: &BTreeSet<ChatId>| {
        let shown: Vec<String> = ids.iter().map(|id| people::shown(id, lids)).collect();
        shown.join(", ")
    };
    if let Some(allow) = &conditions.sender_allow {
        lines.push(format!("Only from {}", listed(allow)));
    }
    if !conditions.sender_block.is_empty() {
        lines.push(format!("Never from {}", listed(&conditions.sender_block)));
    }
    if let Some(text) = &conditions.text {
        let comparison = match text.op {
            TextOp::StartsWith => "starts with",
            TextOp::Contains => "contains",
            TextOp::Equals => "is exactly",
            TextOp::Regex => "matches",
        };
        let case = match text.case_sensitive {
            true => "case sensitive",
            false => "any case",
        };
        lines.push(format!("Text {comparison} \"{}\" ({case})", text.value));
    }
    if conditions.include_from_me {
        lines.push("Includes messages this account sends".to_owned());
    }
    lines
}

fn lid_notices(matcher: &ChatMatcher, conditions: &Conditions, lids: &LidMap) -> Vec<String> {
    let chat = match matcher {
        ChatMatcher::Chat(chat) => Some(chat),
        ChatMatcher::AllGroups | ChatMatcher::AllDirect | ChatMatcher::Account => None,
    };
    let allowed = conditions.sender_allow.iter().flatten();
    let mut notices = people::notices(chat, lids, List::Matched);
    notices.extend(people::notices(allowed, lids, List::Matched));
    notices.extend(people::notices(
        &conditions.sender_block,
        lids,
        List::Blocked,
    ));
    notices
}

fn warnings(route: &Route, account: &Account, bots: &[Bot]) -> Vec<String> {
    let mut warnings = Vec::new();
    match route.matcher {
        ChatMatcher::AllGroups => warnings.push(
            "This route covers every group of this account, including groups it joins later."
                .to_owned(),
        ),
        ChatMatcher::AllDirect => warnings.push(
            "This route covers every direct chat of this account, including chats that start later."
                .to_owned(),
        ),
        ChatMatcher::Chat(_) | ChatMatcher::Account => {}
    }
    if route.bots.is_empty() {
        warnings.push("This route has no bot, so it delivers nothing.".to_owned());
    }
    let conflicts = route
        .bots
        .iter()
        .filter_map(|id| find_bot(bots, id))
        .filter(|bot| !bot.format.accepts(account.provider))
        .map(|bot| {
            format!(
                "{} gets nothing from this route: its format is {}, and this account uses {}.",
                bot.name,
                format_name(bot.format),
                account.provider
            )
        });
    warnings.extend(conflicts);
    warnings
}

fn find_bot<'a>(bots: &'a [Bot], id: &BotId) -> Option<&'a Bot> {
    bots.iter().find(|bot| bot.id == *id)
}

fn named(bot: &Bot) -> String {
    match bot.enabled {
        true => bot.name.clone(),
        false => format!("{} (disabled)", bot.name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto;
    use crate::model::{Format, ProviderKind};
    use crate::secret::Secret;

    fn account(provider: ProviderKind) -> Account {
        Account {
            id: AccountId("main".to_owned()),
            provider,
            base_url: "http://example.invalid/".parse().unwrap(),
            token: Secret::new("token".to_owned()),
            webhook_secret: Secret::new("secret".to_owned()),
            enabled: true,
        }
    }

    fn bot() -> Bot {
        Bot {
            id: BotId("alpha".to_owned()),
            name: "Alpha bot".to_owned(),
            delivery: None,
            format: Format::Raw(ProviderKind::WuzApi),
            token_hash: crypto::hash_token("token"),
            signing_secret: Secret::new("signing".to_owned()),
            enabled: true,
        }
    }

    fn route() -> Route {
        Route {
            id: RouteId(1),
            account: AccountId("main".to_owned()),
            matcher: ChatMatcher::Account,
            conditions: Conditions::default().validate().unwrap(),
            bots: [BotId("alpha".to_owned())].into(),
            enabled: true,
        }
    }

    fn list(provider: ProviderKind) -> String {
        let item = item(
            &route(),
            &account(provider),
            &[bot()],
            &[],
            &LidMap::default(),
        );
        let section = Section {
            account: "main".to_owned(),
            enabled: true,
            routes: vec![item],
            loading: false,
            failed: false,
        };
        let fragment = SectionFragment {
            frame: Frame::default(),
            section,
        };
        fragment.render().unwrap()
    }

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

    const CONFLICT: &str = "Alpha bot gets nothing from this route: its format is Raw WuzAPI \
                            events, and this account uses test.";

    #[test]
    fn the_route_list_warns_of_a_format_conflict() {
        assert!(list(ProviderKind::Test).contains(CONFLICT));
        assert!(!list(ProviderKind::WuzApi).contains("gets nothing"));
    }

    #[test]
    fn the_route_page_warns_of_a_format_conflict() {
        assert!(page(ProviderKind::Test).contains(CONFLICT));
        assert!(!page(ProviderKind::WuzApi).contains("gets nothing"));
    }
}
