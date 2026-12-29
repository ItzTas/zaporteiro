use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::contract::v1::{self, event};
use crate::envelope::{AccountEventKind, Envelope};
use crate::identity::LidPhone;
use crate::model::{Account, ChatId};
use crate::provider::WebhookError;
use crate::provider::gowa::media_ref::MediaRef;
use crate::provider::whatsmeow::{
    Addresses, Content, Info, MediaContent, MediaType, MessageEvent, Parsed, envelope,
    invalid_json, parse_message, parse_time, required_chat, sender_proto, unparseable,
};

const ACCOUNT_EVENTS: [(&str, AccountEventKind); 3] = [
    ("device.connected", AccountEventKind::Connected),
    ("device.disconnected", AccountEventKind::Disconnected),
    ("device.logged_out", AccountEventKind::LoggedOut),
];

#[derive(Deserialize)]
struct Webhook {
    event: String,
    #[serde(default)]
    device_id: String,
    #[serde(default)]
    device_jid: String,
    timestamp: Option<String>,
    payload: Box<RawValue>,
}

#[derive(Deserialize)]
struct MessagePayload {
    raw: Option<RawMessage>,
    poll: Option<Poll>,
}

#[derive(Deserialize)]
struct RawMessage {
    info: Info,
    message: Option<Content>,
}

#[derive(Deserialize)]
struct Poll {
    #[serde(default)]
    poll_id: String,
    selected_options: Option<Vec<String>>,
    selected_option_hashes: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ReceiptPayload {
    #[serde(default)]
    ids: Vec<String>,
    chat_id: String,
    from: String,
    receipt_type: String,
}

#[derive(Deserialize)]
struct ChatPresencePayload {
    chat_id: String,
    from: String,
    state: String,
    #[serde(default)]
    media: String,
}

#[derive(Deserialize)]
struct ParticipantsPayload {
    chat_id: String,
    #[serde(rename = "type")]
    action: String,
    jids: Vec<String>,
}

#[derive(Deserialize)]
struct GroupInfoPayload {
    chat_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    topic: String,
    #[serde(default)]
    changed_by: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Known {
    chat_id: Option<String>,
    chat_lid: Option<String>,
    from: Option<String>,
    from_lid: Option<String>,
    raw: Option<KnownRaw>,
}

#[derive(Deserialize)]
struct KnownRaw {
    info: Addresses,
}

pub(super) fn parse(
    account: &Account,
    body: &[u8],
    received_at: Timestamp,
) -> Result<Vec<Envelope>, WebhookError> {
    let text = std::str::from_utf8(body).map_err(unparseable)?;
    let raw = RawValue::from_string(text.to_owned()).map_err(invalid_json)?;
    let webhook: Webhook = serde_json::from_str(raw.get()).map_err(invalid_json)?;
    // One GOWA can hold several devices and send the events of all of them to the same address.
    if webhook.device_id != account.id.0 {
        return Err(unparseable(
            "the event is not from the device of this account",
        ));
    }
    let parsed = parse_event(account, &webhook)?;
    let known: Known = serde_json::from_str(webhook.payload.get()).unwrap_or_default();
    Ok(vec![envelope(
        account,
        received_at,
        parsed,
        known.pairs(),
        raw,
    )])
}

impl Known {
    fn pairs(self) -> Vec<LidPhone> {
        let pair = |lid: &Option<String>, phone: &Option<String>| {
            LidPhone::new(lid.as_deref()?, phone.as_deref()?)
        };
        let resolved = [
            pair(&self.from_lid, &self.from),
            pair(&self.chat_lid, &self.chat_id),
        ];
        let named = self.raw.map_or_else(Vec::new, |raw| raw.info.pairs());
        resolved.into_iter().flatten().chain(named).collect()
    }
}

fn parse_event(account: &Account, webhook: &Webhook) -> Result<Parsed, WebhookError> {
    let kind = webhook.event.as_str();
    if let Some((_, account_kind)) = ACCOUNT_EVENTS.iter().find(|(name, _)| *name == kind) {
        return Ok(Parsed {
            timestamp: parse_time(webhook.timestamp.as_deref()),
            ..Parsed::account(*account_kind)
        });
    }
    match kind {
        "message" | "message.reaction" | "message.revoked" | "message.edited" => {
            parse_whatsapp_message(account, kind, payload_of(webhook)?)
        }
        "message.ack" => parse_receipt(webhook, payload_of(webhook)?),
        "chat_presence" => parse_chat_presence(webhook, payload_of(webhook)?),
        "group.participants" => parse_participants(webhook, payload_of(webhook)?),
        "group.info" => parse_group_info(webhook, payload_of(webhook)?),
        _ => Ok(other(webhook)),
    }
}

fn payload_of<T: for<'de> Deserialize<'de>>(webhook: &Webhook) -> Result<T, WebhookError> {
    serde_json::from_str(webhook.payload.get()).map_err(invalid_json)
}

fn other(webhook: &Webhook) -> Parsed {
    let known: Known = serde_json::from_str(webhook.payload.get()).unwrap_or_default();
    let chat = known.chat_id.filter(|id| !id.is_empty()).map(ChatId);
    Parsed {
        timestamp: parse_time(webhook.timestamp.as_deref()),
        ..Parsed::other(&webhook.event, chat)
    }
}

fn parse_whatsapp_message(
    account: &Account,
    kind: &str,
    payload: MessagePayload,
) -> Result<Parsed, WebhookError> {
    let raw = payload.raw.ok_or_else(|| {
        unparseable("the message has no raw content, set WHATSAPP_WEBHOOK_INCLUDE_RAW=true in GOWA")
    })?;
    let vote = payload.poll.map(poll_vote).transpose()?.flatten();
    let chat = raw.info.chat.clone();
    let media_ref = |id: &str, _: MediaType, _: &MediaContent| {
        let media = MediaRef {
            chat: chat.clone(),
            message_id: id.to_owned(),
        };
        media.encode(&account.webhook_secret)
    };
    let event = MessageEvent {
        info: raw.info,
        message: raw.message,
    };
    parse_message(kind, event, vote, &media_ref)
}

fn poll_vote(poll: Poll) -> Result<Option<v1::PollVote>, WebhookError> {
    // Only a vote that GOWA could decrypt lists what was selected.
    let Some(hashes) = poll.selected_option_hashes else {
        return Ok(None);
    };
    let option_hashes: Result<Vec<String>, _> = hashes
        .iter()
        .map(|hash| hex::decode(hash).map(|bytes| STANDARD.encode(bytes)))
        .collect();
    Ok(Some(v1::PollVote {
        poll_message_id: poll.poll_id,
        options: poll.selected_options.unwrap_or_default(),
        option_hashes: option_hashes.map_err(unparseable)?,
    }))
}

fn parse_receipt(webhook: &Webhook, payload: ReceiptPayload) -> Result<Parsed, WebhookError> {
    let chat = required_chat(payload.chat_id)?;
    let kind = match payload.receipt_type.as_str() {
        "delivered" => v1::ReceiptKind::Delivered,
        "read" | "read-self" => v1::ReceiptKind::Read,
        "played" | "played-self" => v1::ReceiptKind::Played,
        _ => return Ok(other(webhook)),
    };
    Ok(Parsed {
        chat: Some(chat),
        ..by(
            webhook,
            &payload.from,
            event::Kind::Receipt(v1::Receipt {
                kind: kind as i32,
                message_ids: payload.ids,
            }),
        )
    })
}

fn parse_chat_presence(
    webhook: &Webhook,
    payload: ChatPresencePayload,
) -> Result<Parsed, WebhookError> {
    let chat = required_chat(payload.chat_id)?;
    let state = match (payload.state.as_str(), payload.media.as_str()) {
        ("composing", "audio") => v1::PresenceState::Recording,
        ("composing", _) => v1::PresenceState::Composing,
        ("paused", _) => v1::PresenceState::Paused,
        _ => return Ok(other(webhook)),
    };
    let presence = event::Kind::Presence(v1::Presence {
        state: state as i32,
    });
    Ok(Parsed {
        chat: Some(chat),
        ..by(webhook, &payload.from, presence)
    })
}

fn parse_participants(
    webhook: &Webhook,
    payload: ParticipantsPayload,
) -> Result<Parsed, WebhookError> {
    let chat = required_chat(payload.chat_id)?;
    let mut change = v1::GroupChange::default();
    let affected = match payload.action.as_str() {
        "join" => &mut change.added,
        "leave" => &mut change.removed,
        "promote" => &mut change.promoted,
        "demote" => &mut change.demoted,
        _ => return Ok(other(webhook)),
    };
    *affected = payload.jids;
    Ok(Parsed {
        chat: Some(chat),
        ..by(webhook, "", event::Kind::GroupChange(change))
    })
}

fn parse_group_info(webhook: &Webhook, payload: GroupInfoPayload) -> Result<Parsed, WebhookError> {
    let chat = required_chat(payload.chat_id)?;
    let change = v1::GroupChange {
        subject: payload.name,
        description: payload.topic,
        ..v1::GroupChange::default()
    };
    if change == v1::GroupChange::default() {
        return Ok(other(webhook));
    }
    Ok(Parsed {
        chat: Some(chat),
        ..by(
            webhook,
            &payload.changed_by,
            event::Kind::GroupChange(change),
        )
    })
}

fn by(webhook: &Webhook, person: &str, payload: event::Kind) -> Parsed {
    Parsed {
        sender: sender_proto(person, "", ""),
        timestamp: parse_time(webhook.timestamp.as_deref()),
        from_me: !person.is_empty() && person == webhook.device_jid,
        ..Parsed::new(payload)
    }
}
