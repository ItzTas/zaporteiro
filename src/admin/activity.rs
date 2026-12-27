use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use askama::Template;
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;
use tokio::task::JoinSet;

use crate::delivery::queue::QueueStats;
use crate::model::{Account, AccountId, Bot, BotId, ChatId, ChatKind};
use crate::store::{DeliveryLogRow, DeliveryStatus, UnmatchedRow};

use super::auth::Session;
use super::bots::named;
use super::chats::{Group, Groups, cached_names, chat_title, listed, load_names, load_names_of};
use super::moment::Moment;
use super::route_form::kind_label;
use super::{Admin, AdminError, Frame, render, section_per_account};

const DELIVERIES_SHOWN: u32 = 100;
const UNMATCHED_SHOWN: u32 = 50;

struct Queue {
    id: String,
    name: String,
    stats: Result<QueueStats, &'static str>,
    stale: bool,
}

struct Chat {
    title: String,
    id: String,
}

struct Unmatched {
    chat: Chat,
    count: u64,
    last: Moment,
}

struct Section {
    account: String,
    enabled: bool,
    chats: Vec<Unmatched>,
    loading: bool,
    failed: bool,
}

struct Delivery {
    failed: bool,
    when: Moment,
    chat: Option<Chat>,
    account: String,
    kind: &'static str,
    attempts: u32,
    took: String,
    error: Option<String>,
}

#[derive(Template)]
#[template(path = "activity.html")]
struct OverviewPage {
    frame: Frame,
    unapplied: bool,
    queues: Vec<Queue>,
    sections: Vec<Section>,
}

#[derive(Template)]
#[template(path = "unmatched.html")]
struct SectionFragment {
    section: Section,
}

#[derive(Template)]
#[template(path = "deliveries.html", blocks = ["list"])]
struct DeliveriesPage {
    frame: Frame,
    name: String,
    bot: String,
    deliveries: Vec<Delivery>,
    loading: bool,
    unnamed: Vec<String>,
}

pub(super) async fn overview(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
) -> Result<Response, AdminError> {
    let gate = admin.gate();
    let (accounts, bots) = tokio::try_join!(gate.accounts(), gate.bots())?;
    let unmatched = unmatched_of(&admin, &accounts).await?;
    let (frame, sections) = section_per_account(&admin, &session, accounts, |account, names| {
        let rows = unmatched.get(&account.id).map_or(&[][..], Vec::as_slice);
        section(&admin, account, rows, names)
    });
    let page = OverviewPage {
        frame,
        unapplied: gate.unapplied(),
        queues: queues(&admin, bots),
        sections,
    };
    render(StatusCode::OK, &page)
}

pub(super) async fn unmatched(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let id = AccountId(id);
    let read = async { Ok(admin.gate().unmatched(&id, UNMATCHED_SHOWN).await?) };
    let ((account, names), rows) = tokio::try_join!(load_names(&admin, &id), read)?;
    let section = section(&admin, &account, &rows, Some(names));
    render(StatusCode::OK, &SectionFragment { section })
}

pub(super) async fn deliveries(
    State(admin): State<Admin>,
    Extension(session): Extension<Session>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let gate = admin.gate();
    let bot = gate.bot(&BotId(id)).await?;
    let (rows, accounts) =
        tokio::try_join!(gate.deliveries(&bot.id, DELIVERIES_SHOWN), gate.accounts())?;
    let grouped = accounts_with_groups(&rows);
    let names = accounts
        .into_iter()
        .filter(|account| grouped.contains(&account.id))
        .map(|account| {
            let names = cached_names(&admin, &account.id);
            (account.id, names)
        })
        .collect();
    let mut page = deliveries_page(&admin, &bot, rows, &names);
    page.frame.csrf = Some(session.csrf().to_owned());
    render(StatusCode::OK, &page)
}

pub(super) async fn delivery_list(
    State(admin): State<Admin>,
    Path(id): Path<String>,
) -> Result<Response, AdminError> {
    let bot = admin.gate().bot(&BotId(id)).await?;
    let rows = admin.gate().deliveries(&bot.id, DELIVERIES_SHOWN).await?;
    let names = load_names_of(&admin, accounts_with_groups(&rows))
        .await?
        .into_iter()
        .map(|(account, names)| (account, Some(names)))
        .collect();
    let page = deliveries_page(&admin, &bot, rows, &names);
    render(StatusCode::OK, &page.as_list())
}

async fn unmatched_of(
    admin: &Admin,
    accounts: &[Account],
) -> Result<HashMap<AccountId, Vec<UnmatchedRow>>, AdminError> {
    let mut reads = JoinSet::new();
    for account in accounts {
        let admin = admin.clone();
        let id = account.id.clone();
        reads.spawn(async move {
            let rows = admin.gate().unmatched(&id, UNMATCHED_SHOWN).await;
            rows.map(|rows| (id, rows))
        });
    }
    let mut unmatched = HashMap::new();
    while let Some(read) = reads.join_next().await {
        let (id, rows) = read??;
        unmatched.insert(id, rows);
    }
    Ok(unmatched)
}

fn queues(admin: &Admin, mut bots: Vec<Bot>) -> Vec<Queue> {
    let stats = admin.gate().queues();
    bots.sort_by(|one, other| one.id.cmp(&other.id));
    bots.iter()
        .map(|bot| {
            let stats = stats.get(&bot.id).copied();
            let receives = bot.enabled && bot.delivery.is_some();
            Queue {
                id: bot.id.0.clone(),
                name: named(bot),
                stale: stats.is_some() && !receives,
                stats: stats.ok_or_else(|| no_queue(bot)),
            }
        })
        .collect()
}

fn no_queue(bot: &Bot) -> &'static str {
    if !bot.enabled {
        return "This bot is disabled. It has no queue and receives nothing.";
    }
    if bot.delivery.is_none() {
        return "This bot has no delivery URL. It has no queue and receives nothing.";
    }
    "This bot has no queue, so it receives nothing. Its last change may not be applied yet."
}

fn section(
    admin: &Admin,
    account: &Account,
    rows: &[UnmatchedRow],
    names: Option<Groups>,
) -> Section {
    let grouped = rows.iter().any(|row| row.chat.kind() == ChatKind::Group);
    let groups = listed(&names);
    let now = admin.gate().now();
    let chats = admin.gate().lids(&account.id, |lids| {
        rows.iter()
            .map(|row| Unmatched {
                chat: chat(&row.chat, chat_title(&row.chat, groups, lids)),
                count: row.count,
                last: Moment::of(row.last_seen, now),
            })
            .collect()
    });
    Section {
        account: account.id.0.clone(),
        enabled: account.enabled,
        chats,
        loading: grouped && names.is_none(),
        failed: grouped && matches!(names, Some(Groups::Failed)),
    }
}

fn chat(id: &ChatId, title: String) -> Chat {
    Chat {
        title,
        id: id.0.clone(),
    }
}

fn accounts_with_groups(rows: &[DeliveryLogRow]) -> BTreeSet<AccountId> {
    rows.iter()
        .filter(|row| {
            row.chat
                .as_ref()
                .is_some_and(|chat| chat.kind() == ChatKind::Group)
        })
        .map(|row| row.account.clone())
        .collect()
}

fn deliveries_page(
    admin: &Admin,
    bot: &Bot,
    rows: Vec<DeliveryLogRow>,
    names: &BTreeMap<AccountId, Option<Groups>>,
) -> DeliveriesPage {
    let now = admin.gate().now();
    let deliveries = rows
        .into_iter()
        .map(|row| {
            let groups = names.get(&row.account).map_or(&[][..], listed);
            delivery(admin, row, groups, now)
        })
        .collect();
    let unnamed = names
        .iter()
        .filter(|(_, names)| matches!(names, Some(Groups::Failed)))
        .map(|(account, _)| account.0.clone())
        .collect();
    DeliveriesPage {
        frame: Frame::default(),
        name: named(bot),
        bot: bot.id.0.clone(),
        deliveries,
        loading: names.values().any(Option::is_none),
        unnamed,
    }
}

fn delivery(admin: &Admin, row: DeliveryLogRow, groups: &[Group], now: Timestamp) -> Delivery {
    let chat = row.chat.as_ref().map(|id| {
        let title = admin
            .gate()
            .lids(&row.account, |lids| chat_title(id, groups, lids));
        chat(id, title)
    });
    Delivery {
        failed: row.status == DeliveryStatus::Failed,
        when: Moment::of(row.at, now),
        chat,
        account: row.account.0,
        kind: kind_label(row.kind),
        attempts: row.attempts,
        took: took(row.latency),
        error: row.error_class,
    }
}

fn took(latency: Duration) -> String {
    if latency < Duration::from_secs(1) {
        return format!("{} ms", latency.as_millis());
    }
    format!("{:.1} s", latency.as_secs_f64())
}
