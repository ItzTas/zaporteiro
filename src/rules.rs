use std::collections::{BTreeSet, HashMap};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::envelope::{AccountEventKind, Envelope, EventKind};
use crate::identity::LidMap;
use crate::model::{AccountId, Bot, BotId, ChatId, ChatKind, Format, RouteId};

#[derive(Debug, thiserror::Error)]
pub enum RuleError {
    #[error("unsupported conditions version: {0}")]
    UnsupportedVersion(u32),
    #[error("invalid regex: {0}")]
    InvalidRegex(#[from] regex::Error),
    #[error("account_kinds must not be empty")]
    EmptyAccountKinds,
    #[error("sender_allow must not be empty")]
    EmptySenderAllow,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ChatMatcher {
    Chat(ChatId),
    AllGroups,
    AllDirect,
    Account,
}

impl ChatMatcher {
    fn chat(&self) -> Option<&ChatId> {
        match self {
            ChatMatcher::Chat(chat) => Some(chat),
            ChatMatcher::AllGroups | ChatMatcher::AllDirect | ChatMatcher::Account => None,
        }
    }

    fn matches(&self, chat: Option<&ChatId>, lids: &LidMap) -> bool {
        match (self, chat) {
            (ChatMatcher::Account, chat) => chat.is_none(),
            (_, None) => false,
            (ChatMatcher::Chat(id), Some(chat)) => lids.same_person(id, chat),
            (ChatMatcher::AllGroups, Some(chat)) => chat.kind() == ChatKind::Group,
            (ChatMatcher::AllDirect, Some(chat)) => chat.kind() == ChatKind::Direct,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextOp {
    StartsWith,
    Contains,
    Equals,
    Regex,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextCondition {
    pub op: TextOp,
    pub value: String,
    pub case_sensitive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conditions {
    pub version: u32,
    #[serde(default)]
    pub kinds: Option<BTreeSet<EventKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_kinds: Option<BTreeSet<AccountEventKind>>,
    #[serde(default)]
    pub sender_allow: Option<BTreeSet<ChatId>>,
    #[serde(default)]
    pub sender_block: BTreeSet<ChatId>,
    #[serde(default)]
    pub text: Option<TextCondition>,
    #[serde(default)]
    pub include_from_me: bool,
}

impl Default for Conditions {
    fn default() -> Self {
        Self {
            version: 1,
            kinds: None,
            account_kinds: None,
            sender_allow: None,
            sender_block: BTreeSet::new(),
            text: None,
            include_from_me: false,
        }
    }
}

impl Conditions {
    pub fn validate(self) -> Result<CompiledConditions, RuleError> {
        if self.version != 1 {
            return Err(RuleError::UnsupportedVersion(self.version));
        }
        if self.account_kinds.as_ref().is_some_and(BTreeSet::is_empty) {
            return Err(RuleError::EmptyAccountKinds);
        }
        if self.sender_allow.as_ref().is_some_and(BTreeSet::is_empty) {
            return Err(RuleError::EmptySenderAllow);
        }
        let text = self.text.as_ref().map(Pattern::compile).transpose()?;
        Ok(CompiledConditions { source: self, text })
    }
}

#[derive(Clone, Debug)]
enum Pattern {
    Regex(Regex),
    Plain {
        check: fn(&str, &str) -> bool,
        value: String,
        fold: bool,
    },
}

impl Pattern {
    fn compile(condition: &TextCondition) -> Result<Self, RuleError> {
        let check: fn(&str, &str) -> bool = match condition.op {
            TextOp::Regex => {
                return Ok(Pattern::Regex(
                    RegexBuilder::new(&condition.value)
                        .case_insensitive(!condition.case_sensitive)
                        .build()?,
                ));
            }
            TextOp::StartsWith => |text, value| text.starts_with(value),
            TextOp::Contains => |text, value| text.contains(value),
            TextOp::Equals => |text, value| text == value,
        };
        let fold = !condition.case_sensitive;
        let value = match fold {
            true => condition.value.to_lowercase(),
            false => condition.value.clone(),
        };
        Ok(Pattern::Plain { check, value, fold })
    }

    fn matches(&self, text: &str) -> bool {
        match self {
            Pattern::Regex(regex) => regex.is_match(text),
            Pattern::Plain {
                check,
                value,
                fold: false,
            } => check(text, value),
            Pattern::Plain {
                check,
                value,
                fold: true,
            } => check(&text.to_lowercase(), value),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CompiledConditions {
    source: Conditions,
    text: Option<Pattern>,
}

impl CompiledConditions {
    pub fn source(&self) -> &Conditions {
        &self.source
    }

    fn matches(&self, env: &Envelope, lids: &LidMap) -> bool {
        let conditions = &self.source;
        if env.from_me && !conditions.include_from_me {
            return false;
        }
        if !self.accepts_kind(env.kind) || !self.accepts_account_kind(env) {
            return false;
        }
        let sender = env.sender.as_ref();
        let listed = |list: &BTreeSet<ChatId>| {
            sender.is_some_and(|sender| list.iter().any(|id| lids.same_person(id, sender)))
        };
        if listed(&conditions.sender_block) {
            return false;
        }
        if conditions
            .sender_allow
            .as_ref()
            .is_some_and(|allow| !listed(allow))
        {
            return false;
        }
        let Some(pattern) = &self.text else {
            return true;
        };
        env.text
            .as_deref()
            .is_some_and(|text| pattern.matches(text))
    }

    fn accepts_account_kind(&self, env: &Envelope) -> bool {
        let Some(account_kinds) = &self.source.account_kinds else {
            return true;
        };
        if env.kind != EventKind::Account {
            return true;
        }
        env.account_kind
            .is_some_and(|account_kind| account_kinds.contains(&account_kind))
    }

    fn accepts_kind(&self, kind: EventKind) -> bool {
        match &self.source.kinds {
            Some(kinds) => kinds.contains(&kind),
            None => kind == EventKind::Message,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Route {
    pub id: RouteId,
    pub account: AccountId,
    pub matcher: ChatMatcher,
    pub conditions: CompiledConditions,
    pub bots: BTreeSet<BotId>,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct SendGrant {
    pub bot: BotId,
    pub account: AccountId,
    pub matcher: ChatMatcher,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RawOperation(pub String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawPermission {
    pub bot: BotId,
    pub account: AccountId,
    pub operations: BTreeSet<RawOperation>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Targets {
    pub bots: BTreeSet<BotId>,
    pub format_conflicts: BTreeSet<BotId>,
}

#[derive(Debug)]
pub struct RuleSet {
    routes: HashMap<AccountId, Vec<Route>>,
    grants: HashMap<(BotId, AccountId), Vec<ChatMatcher>>,
    raw_operations: HashMap<(BotId, AccountId), BTreeSet<RawOperation>>,
    formats: HashMap<BotId, Format>,
}

impl RuleSet {
    pub fn new(
        routes: Vec<Route>,
        grants: Vec<SendGrant>,
        raw_permissions: Vec<RawPermission>,
        bots: &[Bot],
    ) -> Self {
        let formats: HashMap<BotId, Format> = bots
            .iter()
            .filter(|bot| bot.enabled)
            .map(|bot| (bot.id.clone(), bot.format))
            .collect();
        let mut routes_by_account: HashMap<AccountId, Vec<Route>> = HashMap::new();
        for route in routes.into_iter().filter(|route| route.enabled) {
            routes_by_account
                .entry(route.account.clone())
                .or_default()
                .push(route);
        }
        let mut grants_by_key: HashMap<(BotId, AccountId), Vec<ChatMatcher>> = HashMap::new();
        for grant in grants
            .into_iter()
            .filter(|grant| formats.contains_key(&grant.bot))
        {
            grants_by_key
                .entry((grant.bot, grant.account))
                .or_default()
                .push(grant.matcher);
        }
        let raw_operations = raw_permissions
            .into_iter()
            .filter(|permission| formats.contains_key(&permission.bot))
            .map(|permission| ((permission.bot, permission.account), permission.operations))
            .collect();
        Self {
            routes: routes_by_account,
            grants: grants_by_key,
            raw_operations,
            formats,
        }
    }

    pub fn targets(&self, env: &Envelope, lids: &LidMap) -> Targets {
        let mut targets = Targets::default();
        let Some(routes) = self.routes.get(&env.account) else {
            return targets;
        };
        let reached = routes
            .iter()
            .filter(|route| {
                route.matcher.matches(env.chat.as_ref(), lids)
                    && route.conditions.matches(env, lids)
            })
            .flat_map(|route| &route.bots);
        for bot in reached {
            self.aim(&mut targets, bot, env);
        }
        targets
    }

    pub(crate) fn aim(&self, targets: &mut Targets, bot: &BotId, env: &Envelope) {
        let Some(format) = self.formats.get(bot) else {
            return;
        };
        let bucket = match format.accepts(env.provider) {
            true => &mut targets.bots,
            false => &mut targets.format_conflicts,
        };
        bucket.insert(bot.clone());
    }

    pub fn may_send(&self, bot: &BotId, account: &AccountId, chat: &ChatId, lids: &LidMap) -> bool {
        self.grants_of(bot, account)
            .iter()
            .any(|matcher| matcher.matches(Some(chat), lids))
    }

    pub fn has_any_grant(&self, bot: &BotId, account: &AccountId) -> bool {
        !self.grants_of(bot, account).is_empty()
    }

    pub fn may_call_raw(&self, bot: &BotId, account: &AccountId, operation: &RawOperation) -> bool {
        self.raw_operations
            .get(&(bot.clone(), account.clone()))
            .is_some_and(|operations| operations.contains(operation))
    }

    pub(crate) fn routes_of(&self, account: &AccountId) -> &[Route] {
        self.routes.get(account).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn named_ids<'a>(
        &'a self,
        account: &'a AccountId,
    ) -> impl Iterator<Item = &'a ChatId> {
        let from_routes = self.routes_of(account).iter().flat_map(|route| {
            let conditions = route.conditions.source();
            let senders = conditions.sender_allow.iter().flatten();
            route
                .matcher
                .chat()
                .into_iter()
                .chain(senders)
                .chain(&conditions.sender_block)
        });
        let from_grants = self
            .grants
            .iter()
            .filter(move |((_, granted), _)| granted == account)
            .flat_map(|(_, matchers)| matchers)
            .filter_map(ChatMatcher::chat);
        from_routes.chain(from_grants)
    }

    fn grants_of(&self, bot: &BotId, account: &AccountId) -> &[ChatMatcher] {
        self.grants
            .get(&(bot.clone(), account.clone()))
            .map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::LidPhone;
    use crate::model::ProviderKind;
    use crate::secret::Secret;
    use serde_json::value::RawValue;

    const GROUP: &str = "120363000000000000@g.us";
    const OTHER_GROUP: &str = "120363000000000001@g.us";
    const PERSON: &str = "5500000000000@s.whatsapp.net";
    const OTHER_PERSON: &str = "5500000000001@s.whatsapp.net";

    fn chat(raw: &str) -> ChatId {
        ChatId(raw.to_owned())
    }

    fn bot_id(raw: &str) -> BotId {
        BotId(raw.to_owned())
    }

    fn account() -> AccountId {
        AccountId("main".to_owned())
    }

    fn envelope(chat_id: Option<&str>) -> Envelope {
        Envelope {
            account: account(),
            provider: ProviderKind::WuzApi,
            received_at: jiff::Timestamp::UNIX_EPOCH,
            event: Default::default(),
            kind: EventKind::Message,
            chat: chat_id.map(chat),
            sender: Some(chat(PERSON)),
            pairs: Vec::new(),
            text: None,
            account_kind: None,
            from_me: false,
            raw: RawValue::from_string("{}".to_owned()).unwrap(),
        }
    }

    fn bot(id: &str, format: Format, enabled: bool) -> Bot {
        Bot {
            id: bot_id(id),
            name: id.to_owned(),
            delivery: None,
            format,
            token_hash: [0; 32],
            signing_secret: Secret::new("secret".to_owned()),
            enabled,
        }
    }

    fn bots(ids: &[&str]) -> Vec<Bot> {
        ids.iter()
            .map(|id| bot(id, Format::Canonical, true))
            .collect()
    }

    fn route_with(
        id: i64,
        matcher: ChatMatcher,
        conditions: Conditions,
        route_bots: &[&str],
    ) -> Route {
        Route {
            id: RouteId(id),
            account: account(),
            matcher,
            conditions: conditions.validate().unwrap(),
            bots: route_bots.iter().map(|id| bot_id(id)).collect(),
            enabled: true,
        }
    }

    fn route(id: i64, matcher: ChatMatcher, route_bots: &[&str]) -> Route {
        route_with(id, matcher, Conditions::default(), route_bots)
    }

    fn rules(routes: Vec<Route>, bots: &[Bot]) -> RuleSet {
        RuleSet::new(routes, Vec::new(), Vec::new(), bots)
    }

    fn bot_set(ids: &[&str]) -> BTreeSet<BotId> {
        ids.iter().map(|id| bot_id(id)).collect()
    }

    fn text_conditions(op: TextOp, value: &str, case_sensitive: bool) -> Conditions {
        Conditions {
            text: Some(TextCondition {
                op,
                value: value.to_owned(),
                case_sensitive,
            }),
            ..Conditions::default()
        }
    }

    fn matches_text(conditions: Conditions, text: &str) -> bool {
        let envelope = Envelope {
            text: Some(text.to_owned()),
            ..envelope(Some(GROUP))
        };
        conditions
            .validate()
            .unwrap()
            .matches(&envelope, &LidMap::default())
    }

    #[test]
    fn unmatched_group_reaches_no_bot() {
        let rules = rules(
            vec![route(1, ChatMatcher::AllDirect, &["a"])],
            &bots(&["a"]),
        );
        assert_eq!(
            rules
                .targets(&envelope(Some(PERSON)), &LidMap::default())
                .bots,
            bot_set(&["a"])
        );
        assert_eq!(
            rules.targets(&envelope(Some(GROUP)), &LidMap::default()),
            Targets::default()
        );
    }

    #[test]
    fn other_chats_match_neither_all_groups_nor_all_direct() {
        let rules = rules(
            vec![
                route(1, ChatMatcher::AllGroups, &["groups"]),
                route(2, ChatMatcher::AllDirect, &["direct"]),
            ],
            &bots(&["groups", "direct"]),
        );
        assert_eq!(
            rules.targets(&envelope(Some("status@broadcast")), &LidMap::default()),
            Targets::default()
        );
    }

    #[test]
    fn exact_chat_route_delivers_to_its_bots() {
        let rules = rules(
            vec![route(1, ChatMatcher::Chat(chat(GROUP)), &["a"])],
            &bots(&["a", "b"]),
        );
        assert_eq!(
            rules
                .targets(&envelope(Some(GROUP)), &LidMap::default())
                .bots,
            bot_set(&["a"])
        );
        assert_eq!(
            rules.targets(&envelope(Some(OTHER_GROUP)), &LidMap::default()),
            Targets::default()
        );
    }

    #[test]
    fn bot_matched_twice_gets_one_delivery() {
        let rules = rules(
            vec![
                route(1, ChatMatcher::Chat(chat(GROUP)), &["a"]),
                route(2, ChatMatcher::AllGroups, &["a"]),
            ],
            &bots(&["a"]),
        );
        assert_eq!(
            rules
                .targets(&envelope(Some(GROUP)), &LidMap::default())
                .bots,
            bot_set(&["a"])
        );
    }

    #[test]
    fn fan_out_to_two_bots() {
        let rules = rules(
            vec![
                route(1, ChatMatcher::Chat(chat(GROUP)), &["a"]),
                route(2, ChatMatcher::AllGroups, &["b"]),
            ],
            &bots(&["a", "b"]),
        );
        assert_eq!(
            rules
                .targets(&envelope(Some(GROUP)), &LidMap::default())
                .bots,
            bot_set(&["a", "b"])
        );
    }

    #[test]
    fn routes_of_another_account_are_ignored() {
        let mut other = route(1, ChatMatcher::AllGroups, &["a"]);
        other.account = AccountId("other".to_owned());
        let rules = rules(vec![other], &bots(&["a"]));
        assert_eq!(
            rules.targets(&envelope(Some(GROUP)), &LidMap::default()),
            Targets::default()
        );
    }

    #[test]
    fn disabled_route_and_disabled_bot_are_ignored() {
        let mut disabled_route = route(1, ChatMatcher::AllGroups, &["a"]);
        disabled_route.enabled = false;
        let enabled_route = route(2, ChatMatcher::AllGroups, &["b", "c"]);
        let all_bots = vec![
            bot("a", Format::Canonical, true),
            bot("b", Format::Canonical, false),
            bot("c", Format::Canonical, true),
        ];
        let rules = rules(vec![disabled_route, enabled_route], &all_bots);
        assert_eq!(
            rules
                .targets(&envelope(Some(GROUP)), &LidMap::default())
                .bots,
            bot_set(&["c"])
        );
    }

    #[test]
    fn route_naming_an_unknown_bot_reaches_nobody() {
        let rules = rules(vec![route(1, ChatMatcher::AllGroups, &["ghost"])], &[]);
        assert_eq!(
            rules.targets(&envelope(Some(GROUP)), &LidMap::default()),
            Targets::default()
        );
    }

    #[test]
    fn default_kinds_is_message_only() {
        let rules = rules(
            vec![route(1, ChatMatcher::AllGroups, &["a"])],
            &bots(&["a"]),
        );
        let reaction = Envelope {
            kind: EventKind::Reaction,
            ..envelope(Some(GROUP))
        };
        assert_eq!(
            rules.targets(&reaction, &LidMap::default()),
            Targets::default()
        );
        assert_eq!(
            rules
                .targets(&envelope(Some(GROUP)), &LidMap::default())
                .bots,
            bot_set(&["a"])
        );
    }

    #[test]
    fn explicit_kinds_replace_the_default() {
        let conditions = Conditions {
            kinds: Some(BTreeSet::from([EventKind::Reaction, EventKind::Receipt])),
            ..Conditions::default()
        };
        let rules = rules(
            vec![route_with(1, ChatMatcher::AllGroups, conditions, &["a"])],
            &bots(&["a"]),
        );
        for kind in [EventKind::Reaction, EventKind::Receipt] {
            let env = Envelope {
                kind,
                ..envelope(Some(GROUP))
            };
            assert_eq!(
                rules.targets(&env, &LidMap::default()).bots,
                bot_set(&["a"])
            );
        }
        assert_eq!(
            rules.targets(&envelope(Some(GROUP)), &LidMap::default()),
            Targets::default()
        );
    }

    #[test]
    fn account_matcher_only_matches_account_events() {
        let account_kinds = Conditions {
            kinds: Some(BTreeSet::from([EventKind::Account])),
            ..Conditions::default()
        };
        let rules = rules(
            vec![
                route_with(1, ChatMatcher::Account, account_kinds.clone(), &["acct"]),
                route_with(
                    2,
                    ChatMatcher::AllGroups,
                    account_kinds.clone(),
                    &["groups"],
                ),
                route_with(3, ChatMatcher::AllDirect, account_kinds, &["direct"]),
            ],
            &bots(&["acct", "groups", "direct"]),
        );
        let logged_out = Envelope {
            kind: EventKind::Account,
            sender: None,
            ..envelope(None)
        };
        assert_eq!(
            rules.targets(&logged_out, &LidMap::default()).bots,
            bot_set(&["acct"])
        );
    }

    fn account_event(account_kind: AccountEventKind) -> Envelope {
        Envelope {
            kind: EventKind::Account,
            account_kind: Some(account_kind),
            sender: None,
            ..envelope(None)
        }
    }

    #[test]
    fn account_kinds_condition_filters_account_events() {
        let filtered = Conditions {
            kinds: Some(BTreeSet::from([EventKind::Account])),
            account_kinds: Some(BTreeSet::from([
                AccountEventKind::LoggedOut,
                AccountEventKind::Connected,
            ])),
            ..Conditions::default()
        };
        let unfiltered = Conditions {
            kinds: Some(BTreeSet::from([EventKind::Account])),
            ..Conditions::default()
        };
        let rules = rules(
            vec![
                route_with(1, ChatMatcher::Account, filtered, &["filtered"]),
                route_with(2, ChatMatcher::Account, unfiltered, &["all"]),
            ],
            &bots(&["filtered", "all"]),
        );
        for kind in [AccountEventKind::LoggedOut, AccountEventKind::Connected] {
            assert_eq!(
                rules.targets(&account_event(kind), &LidMap::default()).bots,
                bot_set(&["filtered", "all"])
            );
        }
        assert_eq!(
            rules
                .targets(
                    &account_event(AccountEventKind::HistorySync),
                    &LidMap::default()
                )
                .bots,
            bot_set(&["all"])
        );
    }

    #[test]
    fn account_kinds_do_not_filter_other_event_kinds() {
        let conditions = Conditions {
            kinds: Some(BTreeSet::from([EventKind::Message, EventKind::Account])),
            account_kinds: Some(BTreeSet::from([AccountEventKind::LoggedOut])),
            ..Conditions::default()
        };
        let rules = rules(
            vec![route_with(1, ChatMatcher::AllGroups, conditions, &["a"])],
            &bots(&["a"]),
        );
        assert_eq!(
            rules
                .targets(&envelope(Some(GROUP)), &LidMap::default())
                .bots,
            bot_set(&["a"])
        );
    }

    #[test]
    fn empty_account_kinds_is_rejected_by_validate() {
        let result = Conditions {
            account_kinds: Some(BTreeSet::new()),
            ..Conditions::default()
        }
        .validate();
        assert!(matches!(result, Err(RuleError::EmptyAccountKinds)));
    }

    #[test]
    fn empty_sender_allow_is_rejected_by_validate() {
        let result = Conditions {
            sender_allow: Some(BTreeSet::new()),
            ..Conditions::default()
        }
        .validate();
        assert!(matches!(result, Err(RuleError::EmptySenderAllow)));
    }

    #[test]
    fn account_kinds_is_left_out_of_stored_json_when_unset() {
        let stored = serde_json::to_string(&Conditions::default()).unwrap();
        assert!(!stored.contains("account_kinds"));
        let parsed = serde_json::from_str::<Conditions>(
            r#"{"version":1,"account_kinds":["logged_out","history_sync"]}"#,
        )
        .unwrap();
        assert_eq!(
            parsed.account_kinds,
            Some(BTreeSet::from([
                AccountEventKind::LoggedOut,
                AccountEventKind::HistorySync
            ]))
        );
    }

    #[test]
    fn sender_allow_and_block() {
        let allow = Conditions {
            sender_allow: Some(BTreeSet::from([chat(PERSON)])),
            ..Conditions::default()
        };
        let block = Conditions {
            sender_block: BTreeSet::from([chat(PERSON)]),
            ..Conditions::default()
        };
        let rules = rules(
            vec![
                route_with(1, ChatMatcher::AllGroups, allow, &["allowed"]),
                route_with(2, ChatMatcher::AllGroups, block, &["unblocked"]),
            ],
            &bots(&["allowed", "unblocked"]),
        );
        let from = |sender: Option<&str>| Envelope {
            sender: sender.map(chat),
            ..envelope(Some(GROUP))
        };
        assert_eq!(
            rules.targets(&from(Some(PERSON)), &LidMap::default()).bots,
            bot_set(&["allowed"])
        );
        assert_eq!(
            rules
                .targets(&from(Some(OTHER_PERSON)), &LidMap::default())
                .bots,
            bot_set(&["unblocked"])
        );
        assert_eq!(
            rules.targets(&from(None), &LidMap::default()).bots,
            bot_set(&["unblocked"])
        );
    }

    #[test]
    fn text_ops() {
        let cases = [
            (TextOp::StartsWith, "!ping", "!ping now", "now !ping"),
            (TextOp::Contains, "ping", "a ping b", "pong"),
            (TextOp::Equals, "ping", "ping", "ping "),
            (TextOp::Regex, r"^p.ng$", "pong", "pongs"),
        ];
        for (op, value, hit, miss) in cases {
            assert!(
                matches_text(text_conditions(op, value, true), hit),
                "{op:?}"
            );
            assert!(
                !matches_text(text_conditions(op, value, true), miss),
                "{op:?}"
            );
        }
    }

    #[test]
    fn text_ops_case_insensitive() {
        let cases = [
            (TextOp::StartsWith, "!PING", "!ping now"),
            (TextOp::Contains, "PING", "a pInG b"),
            (TextOp::Equals, "PING", "ping"),
            (TextOp::Regex, r"^P.NG$", "pong"),
        ];
        for (op, value, text) in cases {
            assert!(
                matches_text(text_conditions(op, value, false), text),
                "{op:?}"
            );
            assert!(
                !matches_text(text_conditions(op, value, true), text),
                "{op:?}"
            );
        }
    }

    #[test]
    fn text_condition_needs_text() {
        let env = envelope(Some(GROUP));
        let compiled = text_conditions(TextOp::Contains, "", false)
            .validate()
            .unwrap();
        assert!(!compiled.matches(&env, &LidMap::default()));
    }

    #[test]
    fn text_taken_from_a_caption_matches() {
        let rules = rules(
            vec![route_with(
                1,
                ChatMatcher::AllGroups,
                text_conditions(TextOp::Contains, "invoice", false),
                &["a"],
            )],
            &bots(&["a"]),
        );
        let image_with_caption = Envelope {
            text: Some("Invoice for March".to_owned()),
            ..envelope(Some(GROUP))
        };
        assert_eq!(
            rules.targets(&image_with_caption, &LidMap::default()).bots,
            bot_set(&["a"])
        );
    }

    #[test]
    fn from_me_skipped_by_default() {
        let include = Conditions {
            include_from_me: true,
            ..Conditions::default()
        };
        let rules = rules(
            vec![
                route(1, ChatMatcher::AllGroups, &["skips"]),
                route_with(2, ChatMatcher::AllGroups, include, &["includes"]),
            ],
            &bots(&["skips", "includes"]),
        );
        let mine = Envelope {
            from_me: true,
            ..envelope(Some(GROUP))
        };
        assert_eq!(
            rules.targets(&mine, &LidMap::default()).bots,
            bot_set(&["includes"])
        );
        assert_eq!(
            rules
                .targets(&envelope(Some(GROUP)), &LidMap::default())
                .bots,
            bot_set(&["skips", "includes"])
        );
    }

    #[test]
    fn invalid_regex_is_rejected_by_validate() {
        let result = text_conditions(TextOp::Regex, "(", true).validate();
        assert!(matches!(result, Err(RuleError::InvalidRegex(_))));
    }

    #[test]
    fn unsupported_version_is_rejected_by_validate() {
        let result = Conditions {
            version: 2,
            ..Conditions::default()
        }
        .validate();
        assert!(matches!(result, Err(RuleError::UnsupportedVersion(2))));
    }

    #[test]
    fn unknown_condition_key_is_rejected() {
        let result = serde_json::from_str::<Conditions>(r#"{"version":1,"priority":3}"#);
        assert!(result.is_err());
    }

    #[test]
    fn conditions_parse_from_stored_json_and_keep_their_source() {
        let json = r#"{
            "version": 1,
            "kinds": ["message", "group_change"],
            "sender_allow": ["5500000000000@s.whatsapp.net"],
            "sender_block": ["5500000000001@s.whatsapp.net"],
            "text": {"op": "starts_with", "value": "!", "case_sensitive": false},
            "include_from_me": true
        }"#;
        let parsed = serde_json::from_str::<Conditions>(json).unwrap();
        let compiled = parsed.clone().validate().unwrap();
        assert_eq!(compiled.source(), &parsed);
        assert_eq!(
            parsed.kinds,
            Some(BTreeSet::from([EventKind::Message, EventKind::GroupChange]))
        );
        assert_eq!(
            serde_json::from_str::<Conditions>(&serde_json::to_string(compiled.source()).unwrap())
                .unwrap(),
            parsed
        );
    }

    #[test]
    fn raw_bot_from_other_provider_is_a_format_conflict_not_a_target() {
        let all_bots = vec![
            bot("canonical", Format::Canonical, true),
            bot("raw-wuzapi", Format::Raw(ProviderKind::WuzApi), true),
            bot("both-test", Format::Both(ProviderKind::Test), true),
            bot("raw-test", Format::Raw(ProviderKind::Test), false),
        ];
        let rules = rules(
            vec![route(
                1,
                ChatMatcher::AllGroups,
                &["canonical", "raw-wuzapi", "both-test", "raw-test"],
            )],
            &all_bots,
        );
        let targets = rules.targets(&envelope(Some(GROUP)), &LidMap::default());
        assert_eq!(targets.bots, bot_set(&["canonical", "raw-wuzapi"]));
        assert_eq!(targets.format_conflicts, bot_set(&["both-test"]));
    }

    #[test]
    fn may_send_respects_matchers() {
        let grants = vec![
            SendGrant {
                bot: bot_id("exact"),
                account: account(),
                matcher: ChatMatcher::Chat(chat(GROUP)),
            },
            SendGrant {
                bot: bot_id("groups"),
                account: account(),
                matcher: ChatMatcher::AllGroups,
            },
            SendGrant {
                bot: bot_id("direct"),
                account: account(),
                matcher: ChatMatcher::AllDirect,
            },
            SendGrant {
                bot: bot_id("account"),
                account: account(),
                matcher: ChatMatcher::Account,
            },
        ];
        let rules = RuleSet::new(
            Vec::new(),
            grants,
            Vec::new(),
            &bots(&["exact", "groups", "direct", "account"]),
        );
        let may = |bot: &str, target: &str| {
            rules.may_send(&bot_id(bot), &account(), &chat(target), &LidMap::default())
        };

        assert!(may("exact", GROUP));
        assert!(!may("exact", OTHER_GROUP));
        assert!(!may("exact", PERSON));
        assert!(may("groups", GROUP));
        assert!(may("groups", OTHER_GROUP));
        assert!(!may("groups", PERSON));
        assert!(may("direct", PERSON));
        assert!(!may("direct", GROUP));
        assert!(!may("groups", "status@broadcast"));
        assert!(!may("direct", "status@broadcast"));
        assert!(!may("account", GROUP));
        assert!(!may("account", PERSON));
        assert!(!may("nobody", GROUP));
        assert!(!rules.may_send(
            &bot_id("exact"),
            &AccountId("other".to_owned()),
            &chat(GROUP),
            &LidMap::default()
        ));
    }

    #[test]
    fn has_any_grant_counts_an_account_grant() {
        let grants = vec![SendGrant {
            bot: bot_id("account"),
            account: account(),
            matcher: ChatMatcher::Account,
        }];
        let rules = RuleSet::new(Vec::new(), grants, Vec::new(), &bots(&["account", "none"]));
        assert!(rules.has_any_grant(&bot_id("account"), &account()));
        assert!(!rules.has_any_grant(&bot_id("account"), &AccountId("other".to_owned())));
        assert!(!rules.has_any_grant(&bot_id("none"), &account()));
    }

    #[test]
    fn disabled_bot_has_no_grants() {
        let grants = vec![SendGrant {
            bot: bot_id("off"),
            account: account(),
            matcher: ChatMatcher::AllGroups,
        }];
        let rules = RuleSet::new(
            Vec::new(),
            grants,
            Vec::new(),
            &[bot("off", Format::Canonical, false)],
        );
        assert!(!rules.has_any_grant(&bot_id("off"), &account()));
        assert!(!rules.may_send(&bot_id("off"), &account(), &chat(GROUP), &LidMap::default()));
    }

    #[test]
    fn raw_calls_need_the_operation_in_the_permission_of_that_account() {
        let send = RawOperation("POST /chat/send/text".to_owned());
        let list = RawOperation("GET /group/list".to_owned());
        let permissions = ["a", "off"].map(|bot| RawPermission {
            bot: bot_id(bot),
            account: account(),
            operations: BTreeSet::from([send.clone()]),
        });
        let registered = [
            bot("a", Format::Canonical, true),
            bot("b", Format::Canonical, true),
            bot("off", Format::Canonical, false),
        ];

        let rules = RuleSet::new(Vec::new(), Vec::new(), permissions.into(), &registered);

        assert!(rules.may_call_raw(&bot_id("a"), &account(), &send));
        assert!(!rules.may_call_raw(&bot_id("a"), &account(), &list));
        assert!(!rules.may_call_raw(&bot_id("a"), &AccountId("other".to_owned()), &send));
        assert!(!rules.may_call_raw(&bot_id("b"), &account(), &send));
        assert!(!rules.may_call_raw(&bot_id("off"), &account(), &send));
    }

    const LID: &str = "100000000000001@lid";

    fn known() -> LidMap {
        let mut lids = LidMap::default();
        lids.learn(&LidPhone::new(LID, PERSON).unwrap());
        lids
    }

    fn direct(chat_id: &str) -> Envelope {
        Envelope {
            sender: Some(chat(chat_id)),
            ..envelope(Some(chat_id))
        }
    }

    fn chat_route(chat_id: &str) -> RuleSet {
        rules(
            vec![route(1, ChatMatcher::Chat(chat(chat_id)), &["a"])],
            &bots(&["a"]),
        )
    }

    #[test]
    fn phone_route_matches_direct_chat_that_arrives_as_lid() {
        let targets = chat_route(PERSON).targets(&direct(LID), &known());
        assert_eq!(targets.bots, bot_set(&["a"]));
    }

    #[test]
    fn lid_route_matches_same_person_by_phone() {
        let targets = chat_route(LID).targets(&direct(PERSON), &known());
        assert_eq!(targets.bots, bot_set(&["a"]));
    }

    #[test]
    fn unknown_lid_does_not_match_a_phone_rule() {
        let targets = chat_route(PERSON).targets(&direct(LID), &LidMap::default());
        assert_eq!(targets, Targets::default());
    }

    #[test]
    fn sender_lists_match_either_id() {
        for (listed, sender) in [(PERSON, LID), (LID, PERSON)] {
            let allow = Conditions {
                sender_allow: Some(BTreeSet::from([chat(listed)])),
                ..Conditions::default()
            };
            let block = Conditions {
                sender_block: BTreeSet::from([chat(listed)]),
                ..Conditions::default()
            };
            let rules = rules(
                vec![
                    route_with(1, ChatMatcher::AllGroups, allow, &["allowed"]),
                    route_with(2, ChatMatcher::AllGroups, block, &["unblocked"]),
                ],
                &bots(&["allowed", "unblocked"]),
            );
            let from_sender = Envelope {
                sender: Some(chat(sender)),
                ..envelope(Some(GROUP))
            };
            assert_eq!(
                rules.targets(&from_sender, &known()).bots,
                bot_set(&["allowed"]),
                "{listed}"
            );
        }
    }

    #[test]
    fn may_send_accepts_either_id() {
        for (granted, target) in [(PERSON, LID), (LID, PERSON)] {
            let grant = SendGrant {
                bot: bot_id("a"),
                account: account(),
                matcher: ChatMatcher::Chat(chat(granted)),
            };
            let rules = RuleSet::new(Vec::new(), vec![grant], Vec::new(), &bots(&["a"]));
            let may = |lids: &LidMap| rules.may_send(&bot_id("a"), &account(), &chat(target), lids);
            assert!(may(&known()), "{granted}");
            assert!(!may(&LidMap::default()), "{granted}");
        }
    }
}
