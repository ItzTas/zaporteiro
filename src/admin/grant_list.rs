use askama::Template;

use crate::direct::DirectPermission;
use crate::identity::LidMap;
use crate::model::{Account, Bot, ChatId, ChatKind};
use crate::provider::Provider;
use crate::rules::{ChatMatcher, RawPermission, SendGrant};

use super::Admin;
use super::bots::named;
use super::chat_choice::named as named_matcher;
use super::chats::{Group, Groups, chat_title, listed};
use super::direct;
use super::people::{self, List};
use super::raw_permissions;

pub(super) struct Item {
    pub(super) title: String,
    pub(super) chat: Option<String>,
    pub(super) matcher: &'static str,
}

pub(super) struct Granted {
    pub(super) items: Vec<Item>,
    pub(super) warnings: Vec<&'static str>,
    pub(super) notices: Vec<String>,
}

pub(super) struct Entry {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) enabled: bool,
    pub(super) granted: Granted,
    pub(super) raw_count: usize,
    pub(super) raw_warnings: Vec<&'static str>,
    pub(super) direct_count: usize,
}

pub(super) struct Rules {
    pub(super) grants: Vec<SendGrant>,
    pub(super) raw_permissions: Vec<RawPermission>,
    pub(super) direct_permissions: Vec<DirectPermission>,
}

pub(super) struct Section {
    pub(super) account: String,
    pub(super) enabled: bool,
    pub(super) bots: Vec<Entry>,
    pub(super) loading: bool,
    pub(super) failed: bool,
}

#[derive(Template)]
#[template(path = "grant_list.html")]
pub(super) struct SectionFragment {
    pub(super) section: Section,
}

pub(super) fn section(
    admin: &Admin,
    account: &Account,
    bots: &[Bot],
    rules: &Rules,
    names: Option<Groups>,
) -> Section {
    let groups = listed(&names);
    let mut sorted: Vec<&Bot> = bots.iter().collect();
    sorted.sort_by(|one, other| one.id.cmp(&other.id));
    let listed = admin.gate().provider(account.provider).raw_operations();
    let bots = admin.gate().lids(&account.id, |lids| {
        sorted
            .into_iter()
            .map(|bot| {
                let permitted = raw_permissions::permitted(account, bot, &rules.raw_permissions);
                let operations = listed
                    .iter()
                    .filter(|listed| permitted.contains(&listed.operation));
                Entry {
                    id: bot.id.0.clone(),
                    name: named(bot),
                    enabled: bot.enabled,
                    granted: granted(account, bot, &rules.grants, groups, lids),
                    raw_count: operations.clone().count(),
                    raw_warnings: raw_permissions::warnings(operations),
                    direct_count: direct::permitted(account, bot, &rules.direct_permissions)
                        .count(),
                }
            })
            .collect()
    });
    Section {
        account: account.id.0.clone(),
        enabled: account.enabled,
        bots,
        loading: names.is_none(),
        failed: matches!(names, Some(Groups::Failed)),
    }
}

pub(super) fn granted(
    account: &Account,
    bot: &Bot,
    grants: &[SendGrant],
    groups: &[Group],
    lids: &LidMap,
) -> Granted {
    let matchers: Vec<&ChatMatcher> = grants
        .iter()
        .filter(|grant| grant.account == account.id && grant.bot == bot.id)
        .map(|grant| &grant.matcher)
        .collect();
    let mut ordered = matchers.clone();
    ordered.sort_by_key(|matcher| place_in_the_list(matcher));
    let items = ordered
        .into_iter()
        .map(|matcher| item(matcher, groups, lids))
        .collect();
    Granted {
        items,
        warnings: warnings(&matchers),
        notices: notices(&matchers, lids),
    }
}

fn place_in_the_list(matcher: &ChatMatcher) -> (u8, &str) {
    match matcher {
        ChatMatcher::AllGroups => (0, ""),
        ChatMatcher::AllDirect => (1, ""),
        ChatMatcher::Chat(chat) if chat.kind() == ChatKind::Group => (2, &chat.0),
        ChatMatcher::Chat(chat) => (3, &chat.0),
        ChatMatcher::Account => (4, ""),
    }
}

fn item(matcher: &ChatMatcher, groups: &[Group], lids: &LidMap) -> Item {
    let (value, label) = named_matcher(matcher);
    let (title, chat) = match matcher {
        ChatMatcher::Chat(chat) => (chat_title(chat, groups, lids), Some(chat.0.clone())),
        ChatMatcher::AllGroups | ChatMatcher::AllDirect | ChatMatcher::Account => {
            (label.to_owned(), None)
        }
    };
    Item {
        title,
        chat,
        matcher: value,
    }
}

fn warnings(matchers: &[&ChatMatcher]) -> Vec<&'static str> {
    let wide = [
        (
            ChatMatcher::AllGroups,
            "This bot may send to every group of this account, including groups it joins later.",
        ),
        (
            ChatMatcher::AllDirect,
            "This bot may send to any person on WhatsApp, including people this account has never \
             talked to.",
        ),
    ];
    wide.into_iter()
        .filter(|(matcher, _)| matchers.contains(&matcher))
        .map(|(_, warning)| warning)
        .collect()
}

fn notices(matchers: &[&ChatMatcher], lids: &LidMap) -> Vec<String> {
    if matchers.contains(&&ChatMatcher::AllDirect) {
        return Vec::new();
    }
    let chats: Vec<&ChatId> = matchers
        .iter()
        .filter_map(|matcher| match matcher {
            ChatMatcher::Chat(chat) => Some(chat),
            ChatMatcher::AllGroups | ChatMatcher::AllDirect | ChatMatcher::Account => None,
        })
        .collect();
    people::notices(chats, lids, List::Granted)
}
