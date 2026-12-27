use std::collections::BTreeSet;

use askama::Template;

use crate::identity::LidMap;
use crate::model::{Account, Bot, BotId, ChatId};
use crate::rules::{ChatMatcher, Conditions, Route, TextOp};

use super::bots::format_name;
use super::chats::{Group, Groups, listed};
use super::people::{self, List};
use super::picker::chat_title;
use super::route_form::{ACCOUNT_KINDS, EVENT_KINDS, name_of};
use super::{Admin, Frame, SectionPage};

pub(super) struct Item {
    pub(super) id: i64,
    pub(super) title: String,
    pub(super) chat: Option<String>,
    pub(super) summary: Vec<String>,
    pub(super) bots: String,
    pub(super) enabled: bool,
    pub(super) warnings: Vec<String>,
}

pub(super) struct Section {
    pub(super) account: String,
    pub(super) enabled: bool,
    pub(super) routes: Vec<Item>,
    pub(super) loading: bool,
    pub(super) failed: bool,
}

#[derive(Template)]
#[template(path = "route_list.html")]
pub(super) struct SectionFragment {
    pub(super) frame: Frame,
    pub(super) section: Section,
}

impl SectionPage for SectionFragment {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.render()
    }
}

pub(super) fn section(
    admin: &Admin,
    account: &Account,
    bots: &[Bot],
    routes: &[Route],
    names: Option<Groups>,
) -> Section {
    let groups = listed(&names);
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
    chat_title(chat, groups, lids)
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

pub(super) fn warnings(route: &Route, account: &Account, bots: &[Bot]) -> Vec<String> {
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

pub(super) fn named(bot: &Bot) -> String {
    match bot.enabled {
        true => bot.name.clone(),
        false => format!("{} (disabled)", bot.name),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::crypto;
    use crate::model::{AccountId, Format, ProviderKind, RouteId};
    use crate::secret::Secret;

    pub(in crate::admin) const CONFLICT: &str = "Alpha bot gets nothing from this route: its \
        format is Raw WuzAPI events, and this account uses test.";

    pub(in crate::admin) fn account(provider: ProviderKind) -> Account {
        Account {
            id: AccountId("main".to_owned()),
            provider,
            base_url: "http://example.invalid/".parse().unwrap(),
            token: Secret::new("token".to_owned()),
            webhook_secret: Secret::new("secret".to_owned()),
            enabled: true,
        }
    }

    pub(in crate::admin) fn bot() -> Bot {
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

    pub(in crate::admin) fn route() -> Route {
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

    #[test]
    fn the_route_list_warns_of_a_format_conflict() {
        assert!(list(ProviderKind::Test).contains(CONFLICT));
        assert!(!list(ProviderKind::WuzApi).contains("gets nothing"));
    }
}
