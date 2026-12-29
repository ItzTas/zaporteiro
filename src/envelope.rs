use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::contract::v1::{self, Event};
use crate::identity::LidPhone;
use crate::model::{AccountId, ChatId, ProviderKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Message,
    MessageEdit,
    MessageDelete,
    Reaction,
    PollVote,
    GroupChange,
    Presence,
    Receipt,
    Account,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountEventKind {
    Connected,
    Disconnected,
    LoggedOut,
    PairingRequired,
    HistorySync,
}

impl From<AccountEventKind> for v1::AccountEventKind {
    fn from(kind: AccountEventKind) -> Self {
        match kind {
            AccountEventKind::Connected => Self::Connected,
            AccountEventKind::Disconnected => Self::Disconnected,
            AccountEventKind::LoggedOut => Self::LoggedOut,
            AccountEventKind::PairingRequired => Self::PairingRequired,
            AccountEventKind::HistorySync => Self::HistorySync,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Envelope {
    pub account: AccountId,
    pub provider: ProviderKind,
    pub received_at: jiff::Timestamp,
    pub event: Event,
    pub kind: EventKind,
    pub account_kind: Option<AccountEventKind>,
    pub chat: Option<ChatId>,
    pub sender: Option<ChatId>,
    pub pairs: Vec<LidPhone>,
    pub text: Option<String>,
    pub from_me: bool,
    pub raw: Box<RawValue>,
}
