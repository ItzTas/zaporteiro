use std::collections::BTreeSet;

use jiff::Timestamp;

use crate::envelope::{Envelope, EventKind};
use crate::identity::LidMap;
use crate::model::{AccountId, BotId, ChatId, ChatKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectPermission {
    pub bot: BotId,
    pub account: AccountId,
    pub group: ChatId,
    pub minutes: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectSession {
    pub bot: BotId,
    pub account: AccountId,
    pub name: String,
    pub group: ChatId,
    pub people: BTreeSet<ChatId>,
    pub opened_at: Timestamp,
    pub expires_at: Timestamp,
}

impl DirectSession {
    fn covers(&self, account: &AccountId, chat: &ChatId, lids: &LidMap, now: Timestamp) -> bool {
        self.account == *account
            && now < self.expires_at
            && self
                .people
                .iter()
                .any(|person| lids.same_person(person, chat))
    }
}

#[derive(Debug, Default)]
pub struct DirectAccess {
    permissions: Vec<DirectPermission>,
    sessions: Vec<DirectSession>,
}

impl DirectAccess {
    pub fn new(permissions: Vec<DirectPermission>, sessions: Vec<DirectSession>) -> Self {
        Self {
            permissions,
            sessions,
        }
    }

    pub fn permits(&self, bot: &BotId, account: &AccountId, group: &ChatId) -> bool {
        self.permissions.iter().any(|permission| {
            permission.bot == *bot && permission.account == *account && permission.group == *group
        })
    }

    pub fn may_send(
        &self,
        bot: &BotId,
        account: &AccountId,
        chat: &ChatId,
        lids: &LidMap,
        now: Timestamp,
    ) -> bool {
        self.sessions
            .iter()
            .any(|session| session.bot == *bot && session.covers(account, chat, lids, now))
    }

    pub fn receivers<'a>(
        &'a self,
        env: &'a Envelope,
        lids: &'a LidMap,
        now: Timestamp,
    ) -> impl Iterator<Item = &'a BotId> {
        written_by_the_other_side(env, lids)
            .into_iter()
            .flat_map(move |chat| {
                self.sessions
                    .iter()
                    .filter(move |session| session.covers(&env.account, chat, lids, now))
                    .map(|session| &session.bot)
            })
    }
}

fn written_by_the_other_side<'a>(env: &'a Envelope, lids: &LidMap) -> Option<&'a ChatId> {
    let chat = env
        .chat
        .as_ref()
        .filter(|chat| chat.kind() == ChatKind::Direct)?;
    let sender = env.sender.as_ref()?;
    let kept = matches!(env.kind, EventKind::Message | EventKind::PollVote);
    (kept && lids.same_person(chat, sender)).then_some(chat)
}

#[cfg(test)]
mod tests {
    use jiff::SignedDuration;
    use serde_json::value::RawValue;

    use super::*;
    use crate::identity::LidPhone;
    use crate::model::ProviderKind;

    const GROUP: &str = "120363000000000000@g.us";
    const PLAYER: &str = "5500000000000@s.whatsapp.net";
    const PLAYER_LID: &str = "100000000000000@lid";
    const OWNER: &str = "5500000000001@s.whatsapp.net";
    const STRANGER: &str = "5500000000002@s.whatsapp.net";

    fn chat(id: &str) -> ChatId {
        ChatId(id.to_owned())
    }

    fn account(id: &str) -> AccountId {
        AccountId(id.to_owned())
    }

    fn bot(id: &str) -> BotId {
        BotId(id.to_owned())
    }

    fn after(minutes: i64) -> Timestamp {
        Timestamp::UNIX_EPOCH + SignedDuration::from_mins(minutes)
    }

    fn access() -> DirectAccess {
        let session = DirectSession {
            bot: bot("alpha"),
            account: account("main"),
            name: "night".to_owned(),
            group: chat(GROUP),
            people: [chat(PLAYER), chat(OWNER)].into(),
            opened_at: after(0),
            expires_at: after(120),
        };
        DirectAccess::new(Vec::new(), vec![session])
    }

    fn known() -> LidMap {
        let mut lids = LidMap::default();
        lids.learn(&LidPhone::new(PLAYER_LID, PLAYER).unwrap());
        lids
    }

    fn message(chat_id: &str, sender: &str) -> Envelope {
        Envelope {
            account: account("main"),
            provider: ProviderKind::WuzApi,
            received_at: Timestamp::UNIX_EPOCH,
            event: Default::default(),
            kind: EventKind::Message,
            account_kind: None,
            chat: Some(chat(chat_id)),
            sender: Some(chat(sender)),
            pairs: Vec::new(),
            text: None,
            from_me: sender == OWNER,
            raw: RawValue::from_string("{}".to_owned()).unwrap(),
        }
    }

    fn received(envelope: &Envelope, lids: &LidMap, now: Timestamp) -> bool {
        access().receivers(envelope, lids, now).eq([&bot("alpha")])
    }

    #[test]
    fn a_player_reaches_the_bot_in_private_under_either_id() {
        assert!(received(
            &message(PLAYER, PLAYER),
            &LidMap::default(),
            after(1)
        ));
        assert!(received(
            &message(PLAYER_LID, PLAYER_LID),
            &known(),
            after(1)
        ));
        assert!(received(&message(PLAYER_LID, PLAYER), &known(), after(1)));
    }

    #[test]
    fn only_what_a_player_writes_reaches_the_bot() {
        let from_the_owner = message(PLAYER, OWNER);
        let owner_playing = message(OWNER, OWNER);

        assert!(!received(&from_the_owner, &known(), after(1)));
        assert!(received(&owner_playing, &known(), after(1)));
    }

    #[test]
    fn nothing_else_reaches_the_bot() {
        let in_the_group = message(GROUP, PLAYER);
        let stranger = message(STRANGER, STRANGER);
        let on_another_account = Envelope {
            account: account("backup"),
            ..message(PLAYER, PLAYER)
        };
        let edit = Envelope {
            kind: EventKind::MessageEdit,
            ..message(PLAYER, PLAYER)
        };

        for envelope in [in_the_group, stranger, on_another_account, edit] {
            assert!(!received(&envelope, &known(), after(1)), "{envelope:?}");
        }
    }

    #[test]
    fn a_session_covers_nobody_from_its_end_on() {
        let envelope = message(PLAYER, PLAYER);
        let sends = |now| {
            access().may_send(
                &bot("alpha"),
                &account("main"),
                &chat(PLAYER),
                &known(),
                now,
            )
        };
        let last = after(120) - SignedDuration::from_secs(1);

        assert!(received(&envelope, &known(), last));
        assert!(sends(last));
        assert!(!received(&envelope, &known(), after(120)));
        assert!(!sends(after(120)));
    }

    #[test]
    fn a_bot_writes_only_to_the_players_of_its_own_session() {
        let sends = |by: &str, on: &str, to: &str| {
            access().may_send(&bot(by), &account(on), &chat(to), &known(), after(1))
        };

        assert!(sends("alpha", "main", PLAYER));
        assert!(sends("alpha", "main", PLAYER_LID));
        assert!(!sends("beta", "main", PLAYER));
        assert!(!sends("alpha", "backup", PLAYER));
        assert!(!sends("alpha", "main", STRANGER));
        assert!(!sends("alpha", "main", GROUP));
    }
}
