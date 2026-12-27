use std::collections::BTreeSet;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::{Extension, Form};

use crate::model::{Account, AccountId, Bot, BotId, ChatId};
use crate::rules::{ChatMatcher, SendGrant};
use crate::store::StoreError;

use super::auth::Session;
use super::chat_choice::{ChatChoice, ChoiceErrors};
use super::chats::{Groups, listed};
use super::gate::Writer;
use super::grant_list::{self, Granted, Rules, Section, SectionFragment};
use super::people::{self, Note};
use super::picker::{Picker, cached_names, load_names, picker};
use super::raw_permissions::{self, RawSection};
use super::route_list::named;
use super::{
    Admin, AdminError, Frame, SectionPage, error_page, full_page, rejected_section, render,
    saved_section,
};

type Pairs = Form<Vec<(String, String)>>;

#[derive(Template)]
#[template(path = "grants.html")]
struct GrantsPage {
    frame: Frame,
    sections: Vec<Section>,
}

struct GrantForm {
    prefix: &'static str,
    choice: ChatChoice,
    errors: ChoiceErrors,
}

#[derive(Template)]
#[template(path = "grant.html", blocks = ["section", "shown", "list"])]
struct GrantPage {
    frame: Frame,
    heading: String,
    account: String,
    bot: String,
    account_enabled: bool,
    bot_enabled: bool,
    granted: Granted,
    loading: bool,
    failed: bool,
    form: GrantForm,
    picker: Picker,
    notes: Note,
    unchecked: Option<String>,
    raw: Option<RawSection>,
    removed: bool,
}

impl SectionPage for GrantPage {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        match self.removed {
            true => self.as_shown().render(),
            false => self.as_section().render(),
        }
    }
}

pub(super) struct Place {
    pub(super) account: Account,
    pub(super) bot: Bot,
}

pub(super) struct Key {
    account: AccountId,
    bot: BotId,
}

impl Key {
    pub(super) fn of((account, bot): (String, String)) -> Self {
        Self {
            account: AccountId(account),
            bot: BotId(bot),
        }
    }
}

impl GrantForm {
    fn new() -> Self {
        Self {
            prefix: "grant",
            choice: ChatChoice::one_chat(),
            errors: ChoiceErrors::default(),
        }
    }

    fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        let mut choice = ChatChoice::default();
        for (name, value) in pairs {
            choice.take(&name, value);
        }
        Self {
            choice,
            ..Self::new()
        }
    }
}

pub(super) async fn list(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
) -> Result<Response, AdminError> {
    let gate = admin.gate();
    let (mut accounts, bots, rules) =
        tokio::try_join!(gate.accounts(), gate.bots(), rules(&admin))?;
    accounts.sort_by(|one, other| one.id.cmp(&other.id));
    let sections = accounts
        .iter()
        .map(|account| {
            let names = cached_names(&admin, &account.id);
            grant_list::section(&admin, account, &bots, &rules, names)
        })
        .collect();
    let frame = Frame {
        csrf: Some(session.csrf().to_owned()),
        ..Frame::default()
    };
    render(StatusCode::OK, &GrantsPage { frame, sections })
}

pub(super) async fn of_account(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let (account, names) = load_names(&admin, &AccountId(id)).await?;
    let gate = admin.gate();
    let (bots, rules) = tokio::try_join!(gate.bots(), rules(&admin))?;
    let section = grant_list::section(&admin, &account, &bots, &rules, Some(names));
    render(StatusCode::OK, &SectionFragment { section })
}

pub(super) async fn show(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(path): Path<(String, String)>,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let place = place(&admin, &key).await?;
    let rules = rules(&admin).await?;
    let names = cached_names(&admin, &key.account);
    let mut page = grant_page(&admin, &place, &rules.grants, names, GrantForm::new());
    page.raw = Some(raw_permissions::section(
        &admin,
        &place,
        &rules.raw_permissions,
    ));
    full_page(page, &session)
}

pub(super) async fn names(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let place = place(&admin, &key).await?;
    let (_, names) = load_names(&admin, &key.account).await?;
    let grants = admin.gate().grants().await?;
    let page = grant_page(&admin, &place, &grants, Some(names), GrantForm::new());
    render(StatusCode::OK, &page.as_list())
}

pub(super) async fn add(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
    Form(pairs): Pairs,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let place = place(&admin, &key).await?;
    let form = GrantForm::from_pairs(pairs);
    let chosen = match form.choice.check(false) {
        Ok(chosen) => chosen,
        Err(errors) => return rejected(&admin, &place, form, errors).await,
    };
    let provider = admin.gate().provider(place.account.provider);
    let numbers: BTreeSet<String> = chosen.number().map(str::to_owned).into_iter().collect();
    let resolved = people::resolve(provider, &place.account, numbers).await;
    let matcher = match chosen.matcher(&resolved) {
        Ok(matcher) => matcher,
        Err(number) => {
            let errors = ChoiceErrors {
                chat_typed: Some(people::not_on_whatsapp(&[number])),
                ..ChoiceErrors::default()
            };
            return rejected(&admin, &place, form, errors).await;
        }
    };
    let unchecked = resolved.into_unchecked();
    admin
        .clone()
        .gate()
        .exclusively(|writer| insert(admin, writer, key, matcher, unchecked))
        .await
}

async fn insert(
    admin: Admin,
    writer: Writer,
    key: Key,
    matcher: ChatMatcher,
    unchecked: Vec<String>,
) -> Result<Response, AdminError> {
    let place = place(&admin, &key).await?;
    let mut grants = admin.gate().grants().await?;
    let exists = grants.iter().any(|grant| is(grant, &key, &matcher));
    if !exists {
        let grant = SendGrant {
            bot: key.bot,
            account: key.account,
            matcher,
        };
        writer.insert_grant(&grant).await?;
        log_write("send grant added", &grant);
        grants.push(grant);
    }
    writer.apply().await?;
    let flash = match exists {
        true => "That grant already exists. Nothing changed.",
        false => "Grant added.",
    };
    let names = cached_names(&admin, &place.account.id);
    let mut page = grant_page(&admin, &place, &grants, names, GrantForm::new());
    page.unchecked = people::unchecked_grant_notice(&unchecked);
    saved_section(page, flash)
}

pub(super) async fn remove(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
    Form(pairs): Pairs,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let Some(matcher) = removed_matcher(pairs) else {
        return Ok(error_page(
            StatusCode::BAD_REQUEST,
            "Unknown grant. Reload the page.",
        ));
    };
    admin
        .clone()
        .gate()
        .exclusively(|writer| delete(admin, writer, key, matcher))
        .await
}

async fn delete(
    admin: Admin,
    writer: Writer,
    key: Key,
    matcher: ChatMatcher,
) -> Result<Response, AdminError> {
    let place = place(&admin, &key).await?;
    let mut grants = admin.gate().grants().await?;
    grants.retain(|grant| !is(grant, &key, &matcher));
    let grant = SendGrant {
        bot: key.bot,
        account: key.account,
        matcher,
    };
    writer.delete_grant(&grant).await?;
    log_write("send grant removed", &grant);
    writer.apply().await?;
    let names = cached_names(&admin, &place.account.id);
    let mut page = grant_page(&admin, &place, &grants, names, GrantForm::new());
    page.removed = true;
    saved_section(page, "Grant removed.")
}

fn removed_matcher(pairs: Vec<(String, String)>) -> Option<ChatMatcher> {
    let mut matcher = String::new();
    let mut chat = String::new();
    for (name, value) in pairs {
        match name.as_str() {
            "matcher" => matcher = value,
            "chat_id" => chat = value,
            _ => {}
        }
    }
    match matcher.as_str() {
        "chat" => Some(ChatMatcher::Chat(ChatId(chat))),
        "all_groups" => Some(ChatMatcher::AllGroups),
        "all_direct" => Some(ChatMatcher::AllDirect),
        _ => None,
    }
}

fn is(grant: &SendGrant, key: &Key, matcher: &ChatMatcher) -> bool {
    grant.bot == key.bot && grant.account == key.account && grant.matcher == *matcher
}

fn log_write(action: &str, grant: &SendGrant) {
    tracing::info!(bot = %grant.bot.0, account = %grant.account.0, "{action}");
}

pub(super) async fn place(admin: &Admin, key: &Key) -> Result<Place, AdminError> {
    let gate = admin.gate();
    let (account, bot) = tokio::try_join!(gate.account(&key.account), gate.bot(&key.bot))?;
    Ok(Place { account, bot })
}

async fn rules(admin: &Admin) -> Result<Rules, StoreError> {
    let gate = admin.gate();
    let (grants, raw_permissions) = tokio::try_join!(gate.grants(), gate.raw_permissions())?;
    Ok(Rules {
        grants,
        raw_permissions,
    })
}

async fn rejected(
    admin: &Admin,
    place: &Place,
    mut form: GrantForm,
    errors: ChoiceErrors,
) -> Result<Response, AdminError> {
    form.errors = errors;
    let prefix = form.prefix;
    let grants = admin.gate().grants().await?;
    let names = cached_names(admin, &place.account.id);
    let page = grant_page(admin, place, &grants, names, form);
    rejected_section(page, prefix)
}

fn grant_page(
    admin: &Admin,
    place: &Place,
    grants: &[SendGrant],
    names: Option<Groups>,
    form: GrantForm,
) -> GrantPage {
    let Place { account, bot } = place;
    let groups = listed(&names);
    let granted = admin.gate().lids(&account.id, |lids| {
        grant_list::granted(account, bot, grants, groups, lids)
    });
    GrantPage {
        frame: Frame::default(),
        heading: format!("{} on {}", named(bot), account.id.0),
        account: account.id.0.clone(),
        bot: bot.id.0.clone(),
        account_enabled: account.enabled,
        bot_enabled: bot.enabled,
        granted,
        loading: names.is_none(),
        failed: matches!(names, Some(Groups::Failed)),
        picker: picker(form.choice.chat.clone(), names),
        notes: Note::default(),
        unchecked: None,
        raw: None,
        removed: false,
        form,
    }
}
