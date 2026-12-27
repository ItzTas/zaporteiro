use crate::model::{ChatId, ChatKind};
use crate::rules::ChatMatcher;

use super::input::Choice;
use super::people::{self, Resolved, Typed};

const MATCHERS: [(&str, &str); 4] = [
    ("chat", "One chat"),
    ("all_groups", "All groups"),
    ("all_direct", "All direct chats"),
    ("account", "Account events"),
];

#[derive(Default)]
pub(super) struct ChatChoice {
    matcher: String,
    pub(super) chat: String,
    pub(super) chat_typed: String,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct ChoiceErrors {
    pub(super) matcher: Option<String>,
    pub(super) chat: Option<String>,
    pub(super) chat_typed: Option<String>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Chosen {
    Chat(Typed),
    Fixed(ChatMatcher),
}

impl ChatChoice {
    pub(super) fn one_chat() -> Self {
        Self {
            matcher: "chat".to_owned(),
            ..Self::default()
        }
    }

    pub(super) fn of(matcher: &ChatMatcher) -> Self {
        let mut choice = Self::default();
        let name = match matcher {
            ChatMatcher::Chat(chat) => {
                choice.show(chat);
                "chat"
            }
            ChatMatcher::AllGroups => "all_groups",
            ChatMatcher::AllDirect => "all_direct",
            ChatMatcher::Account => "account",
        };
        choice.matcher = name.to_owned();
        choice
    }

    fn show(&mut self, chat: &ChatId) {
        match chat.kind() {
            ChatKind::Group => self.chat = chat.0.clone(),
            ChatKind::Direct | ChatKind::Other => self.chat_typed = chat.0.clone(),
        }
    }

    pub(super) fn take(&mut self, name: &str, value: String) {
        match name {
            "matcher" => self.matcher = value,
            "chat" => self.chat = value,
            "chat_typed" => self.chat_typed = value,
            _ => {}
        }
    }

    pub(super) fn matchers(&self, account_events: bool) -> Vec<Choice> {
        MATCHERS
            .into_iter()
            .filter(|(value, _)| account_events || *value != "account")
            .map(|(value, label)| Choice {
                value,
                label,
                chosen: self.matcher == value,
            })
            .collect()
    }

    pub(super) fn is_account(&self) -> bool {
        self.matcher == "account"
    }

    pub(super) fn names_chats(&self) -> bool {
        matches!(self.matcher.as_str(), "chat" | "all_groups" | "all_direct")
    }

    pub(super) fn check(&self, account_events: bool) -> Result<Chosen, ChoiceErrors> {
        match self.matcher.as_str() {
            "chat" => self.one(),
            "all_groups" => Ok(Chosen::Fixed(ChatMatcher::AllGroups)),
            "all_direct" => Ok(Chosen::Fixed(ChatMatcher::AllDirect)),
            "account" if account_events => Ok(Chosen::Fixed(ChatMatcher::Account)),
            _ => Err(ChoiceErrors {
                matcher: Some("Choose which chats from the list.".to_owned()),
                ..ChoiceErrors::default()
            }),
        }
    }

    fn one(&self) -> Result<Chosen, ChoiceErrors> {
        let mut errors = ChoiceErrors::default();
        let (field, problem) = match (self.chat.as_str(), self.chat_typed.trim()) {
            ("", "") => (
                &mut errors.chat_typed,
                "Choose a group, or type a phone number or a complete id.",
            ),
            ("", text) => match people::typed(text) {
                Some(typed) => return Ok(Chosen::Chat(typed)),
                None => (
                    &mut errors.chat_typed,
                    "Type a phone number of 8 to 15 digits, or a complete id such as \
                     120363000000000000@g.us.",
                ),
            },
            (group, "") => {
                let id = ChatId(group.to_owned());
                if id.is_canonical() {
                    return Ok(Chosen::Chat(Typed::Id(id)));
                }
                (&mut errors.chat, "Choose a group from the list.")
            }
            _ => (
                &mut errors.chat_typed,
                "Choose a group or type a chat, not both.",
            ),
        };
        *field = Some(problem.to_owned());
        Err(errors)
    }
}

impl Chosen {
    pub(super) fn number(&self) -> Option<&str> {
        match self {
            Chosen::Chat(Typed::Number(number)) => Some(number),
            Chosen::Chat(Typed::Id(_)) | Chosen::Fixed(_) => None,
        }
    }

    pub(super) fn matcher(self, resolved: &Resolved) -> Result<ChatMatcher, String> {
        match self {
            Chosen::Fixed(matcher) => Ok(matcher),
            Chosen::Chat(typed) => resolved.id(&typed).map(ChatMatcher::Chat),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_events_are_a_choice_only_when_offered() {
        let mut choice = ChatChoice::one_chat();
        choice.take("matcher", "account".to_owned());

        assert_eq!(choice.check(true), Ok(Chosen::Fixed(ChatMatcher::Account)));
        assert!(choice.check(false).unwrap_err().matcher.is_some());
        assert_eq!(choice.matchers(true).len(), 4);
        let offered = choice.matchers(false);
        assert!(offered.iter().all(|choice| choice.value != "account"));
    }
}
