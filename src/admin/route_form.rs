use std::collections::BTreeSet;

use crate::envelope::{AccountEventKind, EventKind};
use crate::model::{Bot, BotId, ChatId, ChatKind};
use crate::rules::{
    ChatMatcher, CompiledConditions, Conditions, Route, RuleError, TextCondition, TextOp,
};

use super::people::{self, Resolved, Typed};

const PEOPLE_LIMIT: usize = 100;
const TEXT_LIMIT: usize = 1000;

const MATCHERS: [(&str, &str); 4] = [
    ("chat", "One chat"),
    ("all_groups", "All groups"),
    ("all_direct", "All direct chats"),
    ("account", "Account events"),
];

pub(super) const EVENT_KINDS: [(EventKind, &str, &str); 8] = [
    (EventKind::Message, "message", "Messages"),
    (EventKind::MessageEdit, "message_edit", "Edited messages"),
    (
        EventKind::MessageDelete,
        "message_delete",
        "Deleted messages",
    ),
    (EventKind::Reaction, "reaction", "Reactions"),
    (EventKind::GroupChange, "group_change", "Group changes"),
    (EventKind::Presence, "presence", "Presence, such as typing"),
    (EventKind::Receipt, "receipt", "Delivery and read receipts"),
    (EventKind::Other, "other", "Other events"),
];

pub(super) const ACCOUNT_KINDS: [(AccountEventKind, &str, &str); 5] = [
    (AccountEventKind::Connected, "connected", "Connected"),
    (
        AccountEventKind::Disconnected,
        "disconnected",
        "Disconnected",
    ),
    (AccountEventKind::LoggedOut, "logged_out", "Logged out"),
    (
        AccountEventKind::PairingRequired,
        "pairing_required",
        "Pairing required",
    ),
    (
        AccountEventKind::HistorySync,
        "history_sync",
        "History sync",
    ),
];

const TEXT_OPS: [(TextOp, &str, &str); 4] = [
    (TextOp::StartsWith, "starts_with", "Starts with"),
    (TextOp::Contains, "contains", "Contains"),
    (TextOp::Equals, "equals", "Is exactly"),
    (TextOp::Regex, "regex", "Matches the regular expression"),
];

#[derive(Default, PartialEq)]
pub(super) struct Errors {
    pub(super) matcher: Option<String>,
    pub(super) chat: Option<String>,
    pub(super) chat_typed: Option<String>,
    pub(super) kinds: Option<String>,
    pub(super) account_kinds: Option<String>,
    pub(super) sender_allow: Option<String>,
    pub(super) sender_block: Option<String>,
    pub(super) text_op: Option<String>,
    pub(super) text_value: Option<String>,
    pub(super) bots: Option<String>,
}

pub(super) struct Choice {
    pub(super) value: &'static str,
    pub(super) label: &'static str,
    pub(super) chosen: bool,
}

pub(super) struct RouteForm {
    pub(super) prefix: &'static str,
    matcher: String,
    pub(super) chat: String,
    pub(super) chat_typed: String,
    kinds: BTreeSet<String>,
    account_kinds: BTreeSet<String>,
    pub(super) sender_allow: String,
    pub(super) sender_block: String,
    text_op: String,
    pub(super) text_value: String,
    pub(super) case_sensitive: bool,
    pub(super) include_from_me: bool,
    pub(super) bots: BTreeSet<String>,
    pub(super) enabled: bool,
    pub(super) errors: Errors,
}

enum DraftMatcher {
    Chat(Typed),
    Fixed(ChatMatcher),
}

pub(super) struct Draft {
    matcher: DraftMatcher,
    conditions: Conditions,
    allow: BTreeSet<Typed>,
    block: BTreeSet<Typed>,
    bots: BTreeSet<BotId>,
    enabled: bool,
}

pub(super) struct Checked {
    pub(super) matcher: ChatMatcher,
    pub(super) conditions: CompiledConditions,
    pub(super) bots: BTreeSet<BotId>,
    pub(super) enabled: bool,
}

impl Default for RouteForm {
    fn default() -> Self {
        Self {
            prefix: "route",
            matcher: "chat".to_owned(),
            chat: String::new(),
            chat_typed: String::new(),
            kinds: ["message".to_owned()].into(),
            account_kinds: every_account_kind(),
            sender_allow: String::new(),
            sender_block: String::new(),
            text_op: String::new(),
            text_value: String::new(),
            case_sensitive: false,
            include_from_me: false,
            bots: BTreeSet::new(),
            enabled: true,
            errors: Errors::default(),
        }
    }
}

impl RouteForm {
    pub(super) fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        let mut form = Self {
            matcher: String::new(),
            kinds: BTreeSet::new(),
            account_kinds: BTreeSet::new(),
            enabled: false,
            ..Self::default()
        };
        for (name, value) in pairs {
            form.take(&name, value);
        }
        form
    }

    fn take(&mut self, name: &str, value: String) {
        match name {
            "matcher" => self.matcher = value,
            "chat" => self.chat = value,
            "chat_typed" => self.chat_typed = value,
            "kind" => {
                self.kinds.insert(value);
            }
            "account_kind" => {
                self.account_kinds.insert(value);
            }
            "sender_allow" => self.sender_allow = value,
            "sender_block" => self.sender_block = value,
            "text_op" => self.text_op = value,
            "text_value" => self.text_value = value,
            "case_sensitive" => self.case_sensitive = true,
            "include_from_me" => self.include_from_me = true,
            "bot" => {
                self.bots.insert(value);
            }
            "enabled" => self.enabled = true,
            _ => {}
        }
    }

    pub(super) fn of(route: &Route) -> Self {
        let source = route.conditions.source();
        let mut form = Self {
            sender_allow: lines(source.sender_allow.iter().flatten()),
            sender_block: lines(source.sender_block.iter()),
            include_from_me: source.include_from_me,
            bots: route.bots.iter().map(|bot| bot.0.clone()).collect(),
            enabled: route.enabled,
            ..Self::default()
        };
        if let Some(text) = &source.text {
            form.text_op = name_of(&TEXT_OPS, text.op).0.to_owned();
            form.text_value = text.value.clone();
            form.case_sensitive = text.case_sensitive;
        }
        let matcher = match &route.matcher {
            ChatMatcher::Chat(chat) => {
                form.show_chat(chat);
                "chat"
            }
            ChatMatcher::AllGroups => "all_groups",
            ChatMatcher::AllDirect => "all_direct",
            ChatMatcher::Account => "account",
        };
        form.matcher = matcher.to_owned();
        if route.matcher == ChatMatcher::Account {
            if let Some(account_kinds) = &source.account_kinds {
                form.account_kinds = account_kinds
                    .iter()
                    .map(|kind| name_of(&ACCOUNT_KINDS, *kind).0.to_owned())
                    .collect();
            }
            return form;
        }
        if let Some(kinds) = &source.kinds {
            form.kinds = EVENT_KINDS
                .iter()
                .filter(|(kind, ..)| kinds.contains(kind))
                .map(|(_, value, _)| (*value).to_owned())
                .collect();
        }
        form
    }

    fn show_chat(&mut self, chat: &ChatId) {
        match chat.kind() {
            ChatKind::Group => self.chat = chat.0.clone(),
            ChatKind::Direct | ChatKind::Other => self.chat_typed = chat.0.clone(),
        }
    }

    pub(super) fn matchers(&self) -> Vec<Choice> {
        MATCHERS
            .into_iter()
            .map(|(value, label)| Choice {
                value,
                label,
                chosen: self.matcher == value,
            })
            .collect()
    }

    pub(super) fn event_kinds(&self) -> Vec<Choice> {
        choices(&EVENT_KINDS, |value| self.kinds.contains(value))
    }

    pub(super) fn account_events(&self) -> Vec<Choice> {
        choices(&ACCOUNT_KINDS, |value| self.account_kinds.contains(value))
    }

    pub(super) fn text_ops(&self) -> Vec<Choice> {
        let none = Choice {
            value: "",
            label: "No text condition",
            chosen: self.text_op.is_empty(),
        };
        let ops = choices(&TEXT_OPS, |value| self.text_op == value);
        std::iter::once(none).chain(ops).collect()
    }

    pub(super) fn checked(&self, bots: &[Bot]) -> Result<Draft, Box<Errors>> {
        let mut errors = Errors::default();
        let kinds = chosen(&EVENT_KINDS, &self.kinds).ok_or("Choose event kinds from the list.");
        let kinds = noted(&mut errors.kinds, kinds);
        let account_kinds = chosen(&ACCOUNT_KINDS, &self.account_kinds)
            .ok_or("Choose account events from the list.");
        let account_kinds = noted(&mut errors.account_kinds, account_kinds);
        let route_bots = noted(&mut errors.bots, self.checked_bots(bots));
        if !self.text_op.is_empty() && value_of(&TEXT_OPS, &self.text_op).is_none() {
            errors.text_op = Some("Choose a comparison from the list.".to_owned());
        }
        let mut draft = Draft {
            matcher: DraftMatcher::Fixed(ChatMatcher::Account),
            conditions: Conditions::default(),
            allow: BTreeSet::new(),
            block: BTreeSet::new(),
            bots: route_bots,
            enabled: self.enabled,
        };
        match self.matcher.as_str() {
            "account" => account_conditions(&mut draft.conditions, account_kinds),
            "chat" | "all_groups" | "all_direct" => {
                self.check_chat_fields(&mut draft, kinds, &mut errors)
            }
            _ => errors.matcher = Some("Choose which chats from the list.".to_owned()),
        }
        if let Err(error) = draft.conditions.clone().validate() {
            note_rule_error(&mut errors, error);
        }
        match errors == Errors::default() {
            true => Ok(draft),
            false => Err(Box::new(errors)),
        }
    }

    fn check_chat_fields(
        &self,
        draft: &mut Draft,
        kinds: BTreeSet<EventKind>,
        errors: &mut Errors,
    ) {
        draft.matcher = match self.matcher.as_str() {
            "all_groups" => DraftMatcher::Fixed(ChatMatcher::AllGroups),
            "all_direct" => DraftMatcher::Fixed(ChatMatcher::AllDirect),
            _ => self.checked_chat(errors),
        };
        if kinds.is_empty() && errors.kinds.is_none() {
            errors.kinds = Some("Choose at least one event kind.".to_owned());
        }
        let messages_only = kinds == [EventKind::Message].into();
        draft.conditions.kinds = (!messages_only).then_some(kinds);
        draft.allow = noted(&mut errors.sender_allow, people_in(&self.sender_allow));
        draft.block = noted(&mut errors.sender_block, people_in(&self.sender_block));
        draft.conditions.include_from_me = self.include_from_me;
        draft.conditions.text = self.checked_text(errors);
    }

    fn checked_chat(&self, errors: &mut Errors) -> DraftMatcher {
        let unused = DraftMatcher::Fixed(ChatMatcher::Account);
        let typed = self.chat_typed.trim();
        let (field, problem) = match (self.chat.as_str(), typed) {
            ("", "") => (
                &mut errors.chat_typed,
                "Choose a group, or type a phone number or a complete id.",
            ),
            ("", text) => match people::typed(text) {
                Some(typed) => return DraftMatcher::Chat(typed),
                None => (
                    &mut errors.chat_typed,
                    "Type a phone number of 8 to 15 digits, or a complete id such as \
                     120363000000000000@g.us.",
                ),
            },
            (group, "") => {
                let id = ChatId(group.to_owned());
                if id.is_canonical() {
                    return DraftMatcher::Chat(Typed::Id(id));
                }
                (&mut errors.chat, "Choose a group from the list.")
            }
            _ => (
                &mut errors.chat_typed,
                "Choose a group or type a chat, not both.",
            ),
        };
        *field = Some(problem.to_owned());
        unused
    }

    fn checked_text(&self, errors: &mut Errors) -> Option<TextCondition> {
        if self.text_op.is_empty() {
            if !self.text_value.is_empty() {
                let problem = "Choose how to compare the text, or clear the text.";
                errors.text_op = Some(problem.to_owned());
            }
            return None;
        }
        let op = value_of(&TEXT_OPS, &self.text_op)?;
        if self.text_value.is_empty() {
            let problem = "Type the text to look for, or choose no text condition.";
            errors.text_value = Some(problem.to_owned());
            return None;
        }
        if self.text_value.chars().count() > TEXT_LIMIT {
            errors.text_value = Some(format!("Use at most {TEXT_LIMIT} characters."));
            return None;
        }
        Some(TextCondition {
            op,
            value: self.text_value.clone(),
            case_sensitive: self.case_sensitive,
        })
    }

    fn checked_bots(&self, known: &[Bot]) -> Result<BTreeSet<BotId>, &'static str> {
        if self.bots.is_empty() {
            return Err("Choose at least one bot.");
        }
        let chosen: BTreeSet<BotId> = self.bots.iter().cloned().map(BotId).collect();
        if !all_exist(&chosen, known) {
            return Err("A chosen bot no longer exists. Choose again.");
        }
        Ok(chosen)
    }
}

pub(super) fn all_exist(chosen: &BTreeSet<BotId>, known: &[Bot]) -> bool {
    chosen
        .iter()
        .all(|id| known.iter().any(|bot| bot.id == *id))
}

impl Draft {
    pub(super) fn numbers(&self) -> BTreeSet<String> {
        let chat = match &self.matcher {
            DraftMatcher::Chat(typed) => Some(typed),
            DraftMatcher::Fixed(_) => None,
        };
        chat.into_iter()
            .chain(&self.allow)
            .chain(&self.block)
            .filter_map(|typed| match typed {
                Typed::Number(number) => Some(number.clone()),
                Typed::Id(_) => None,
            })
            .collect()
    }

    pub(super) fn finish(self, resolved: &Resolved) -> Result<Checked, Box<Errors>> {
        let mut errors = Errors::default();
        let matcher = match self.matcher {
            DraftMatcher::Fixed(matcher) => matcher,
            DraftMatcher::Chat(typed) => match resolved.id(&typed) {
                Ok(id) => ChatMatcher::Chat(id),
                Err(number) => {
                    errors.chat_typed = Some(not_on_whatsapp(&[number]));
                    ChatMatcher::Account
                }
            },
        };
        let allow = noted(&mut errors.sender_allow, ids_of(&self.allow, resolved));
        let block = noted(&mut errors.sender_block, ids_of(&self.block, resolved));
        let conditions = Conditions {
            sender_allow: (!allow.is_empty()).then_some(allow),
            sender_block: block,
            ..self.conditions
        };
        match conditions.validate() {
            Ok(conditions) if errors == Errors::default() => Ok(Checked {
                matcher,
                conditions,
                bots: self.bots,
                enabled: self.enabled,
            }),
            Ok(_) => Err(Box::new(errors)),
            Err(error) => {
                note_rule_error(&mut errors, error);
                Err(Box::new(errors))
            }
        }
    }
}

fn noted<T: Default>(slot: &mut Option<String>, outcome: Result<T, impl Into<String>>) -> T {
    match outcome {
        Ok(value) => value,
        Err(problem) => {
            *slot = Some(problem.into());
            T::default()
        }
    }
}

fn account_conditions(conditions: &mut Conditions, account_kinds: BTreeSet<AccountEventKind>) {
    conditions.kinds = Some([EventKind::Account].into());
    let every = account_kinds.len() == ACCOUNT_KINDS.len();
    conditions.account_kinds = (!every).then_some(account_kinds);
}

fn note_rule_error(errors: &mut Errors, error: RuleError) {
    match error {
        RuleError::InvalidRegex(error) => {
            errors.text_value = Some(format!("Fix the pattern: {error}"));
        }
        RuleError::EmptyAccountKinds => {
            errors
                .account_kinds
                .get_or_insert_with(|| "Choose at least one account event.".to_owned());
        }
        RuleError::EmptySenderAllow => {
            errors.sender_allow = Some("Name at least one person, or leave it empty.".to_owned());
        }
        RuleError::UnsupportedVersion(_) => errors.matcher = Some(error.to_string()),
    }
}

fn people_in(text: &str) -> Result<BTreeSet<Typed>, String> {
    let people = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            people::person(line).ok_or_else(|| {
                format!(
                    "\"{line}\" is not a person. Type a phone number of 8 to 15 digits, or an id \
                     ending in @s.whatsapp.net or @lid."
                )
            })
        })
        .collect::<Result<BTreeSet<Typed>, String>>()?;
    if people.len() > PEOPLE_LIMIT {
        return Err(format!("Keep at most {PEOPLE_LIMIT} people here."));
    }
    Ok(people)
}

fn ids_of(people: &BTreeSet<Typed>, resolved: &Resolved) -> Result<BTreeSet<ChatId>, String> {
    let mut ids = BTreeSet::new();
    let mut missing = Vec::new();
    for typed in people {
        match resolved.id(typed) {
            Ok(id) => {
                ids.insert(id);
            }
            Err(number) => missing.push(number),
        }
    }
    if !missing.is_empty() {
        return Err(not_on_whatsapp(&missing));
    }
    Ok(ids)
}

fn not_on_whatsapp(numbers: &[String]) -> String {
    match numbers {
        [number] => format!("{number} is not on WhatsApp. Check the number."),
        numbers => format!(
            "{} are not on WhatsApp. Check the numbers.",
            numbers.join(", ")
        ),
    }
}

fn lines<'a>(ids: impl Iterator<Item = &'a ChatId>) -> String {
    ids.map(|id| id.0.as_str()).collect::<Vec<_>>().join("\n")
}

fn every_account_kind() -> BTreeSet<String> {
    ACCOUNT_KINDS
        .iter()
        .map(|(_, value, _)| (*value).to_owned())
        .collect()
}

fn choices<T>(
    table: &[(T, &'static str, &'static str)],
    chosen: impl Fn(&str) -> bool,
) -> Vec<Choice> {
    table
        .iter()
        .map(|(_, value, label)| Choice {
            value,
            label,
            chosen: chosen(value),
        })
        .collect()
}

fn value_of<T: Copy>(table: &[(T, &'static str, &'static str)], value: &str) -> Option<T> {
    table
        .iter()
        .find(|(_, known, _)| *known == value)
        .map(|(item, ..)| *item)
}

fn chosen<T: Copy + Ord>(
    table: &[(T, &'static str, &'static str)],
    values: &BTreeSet<String>,
) -> Option<BTreeSet<T>> {
    values.iter().map(|value| value_of(table, value)).collect()
}

pub(super) fn name_of<T: PartialEq>(
    table: &[(T, &'static str, &'static str)],
    wanted: T,
) -> (&'static str, &'static str) {
    table
        .iter()
        .find(|(item, ..)| *item == wanted)
        .map_or(("", ""), |(_, value, label)| (*value, *label))
}
