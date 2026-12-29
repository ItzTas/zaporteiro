use std::fmt::Display;

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::contract::v1::{self, event};
use crate::envelope::{AccountEventKind, Envelope, EventKind};
use crate::identity::{LidPhone, without_device};
use crate::model::{Account, ChatId, ChatKind, ProviderKind};
use crate::provider::WebhookError;
use crate::provider::wuzapi::media_ref::{DownloadBody, MediaRef, MediaType};
use crate::timestamp::to_proto;

const ACCOUNT_TYPES: [(&str, AccountEventKind); 5] = [
    ("Connected", AccountEventKind::Connected),
    ("Disconnected", AccountEventKind::Disconnected),
    ("LoggedOut", AccountEventKind::LoggedOut),
    ("QR", AccountEventKind::PairingRequired),
    ("HistorySync", AccountEventKind::HistorySync),
];

const MESSAGE_TYPE: &str = "Message";

#[derive(Deserialize)]
struct Webhook {
    #[serde(rename = "type")]
    kind: String,
    event: Option<Box<RawValue>>,
    #[serde(rename = "pollVote")]
    poll_vote: Option<PollVote>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollVote {
    #[serde(rename = "pollCreationMsgID", default)]
    poll_message_id: String,
    selected_options: Option<Vec<String>>,
    #[serde(rename = "selectedHashesB64")]
    selected_hashes: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MessageEvent {
    info: Info,
    message: Option<Content>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Info {
    #[serde(rename = "ID", default)]
    id: String,
    chat: String,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    sender_alt: String,
    #[serde(default)]
    is_from_me: bool,
    #[serde(default)]
    push_name: String,
    #[serde(default)]
    edit: String,
    timestamp: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UndecryptableEvent {
    info: Info,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Content {
    conversation: Option<String>,
    extended_text_message: Option<ExtendedText>,
    image_message: Option<MediaContent>,
    video_message: Option<MediaContent>,
    audio_message: Option<MediaContent>,
    document_message: Option<MediaContent>,
    sticker_message: Option<MediaContent>,
    audio_sticker_message: Option<AudioSticker>,
    associated_child_message: Option<AssociatedChild>,
    reaction_message: Option<ReactionContent>,
    protocol_message: Option<ProtocolContent>,
}

#[derive(Deserialize)]
struct AssociatedChild {
    message: Option<Box<Content>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtendedText {
    #[serde(default)]
    text: String,
    context_info: Option<ContextInfo>,
}

#[derive(Deserialize)]
struct ContextInfo {
    #[serde(rename = "stanzaID", default)]
    stanza_id: String,
    #[serde(rename = "mentionedJID")]
    mentioned_jid: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaContent {
    #[serde(rename = "URL", default)]
    url: String,
    #[serde(default)]
    direct_path: String,
    #[serde(default)]
    media_key: String,
    #[serde(default)]
    mimetype: String,
    #[serde(rename = "fileEncSHA256", default)]
    file_enc_sha256: String,
    #[serde(rename = "fileSHA256", default)]
    file_sha256: String,
    #[serde(default)]
    file_length: u64,
    #[serde(default)]
    caption: String,
    #[serde(default)]
    file_name: String,
    #[serde(rename = "PTT", default)]
    ptt: bool,
    context_info: Option<ContextInfo>,
}

#[derive(Deserialize)]
struct AudioSticker {
    message: Option<StickerWrapper>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StickerWrapper {
    sticker_message: Option<MediaContent>,
}

#[derive(Deserialize)]
struct ReactionContent {
    key: Option<MessageKey>,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProtocolContent {
    key: Option<MessageKey>,
    #[serde(rename = "type", default)]
    kind: i32,
    edited_message: Option<Box<Content>>,
}

#[derive(Deserialize)]
struct MessageKey {
    #[serde(rename = "ID", default)]
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ReceiptEvent {
    chat: String,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    sender_alt: String,
    #[serde(default)]
    is_from_me: bool,
    #[serde(rename = "MessageIDs")]
    message_ids: Option<Vec<String>>,
    #[serde(rename = "Type", default)]
    receipt_type: String,
    timestamp: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ChatPresenceEvent {
    chat: String,
    #[serde(default)]
    sender: String,
    #[serde(default)]
    sender_alt: String,
    #[serde(default)]
    is_from_me: bool,
    #[serde(default)]
    state: String,
    #[serde(default)]
    media: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GroupInfoEvent {
    #[serde(rename = "JID")]
    jid: String,
    sender: Option<String>,
    #[serde(rename = "SenderPN")]
    sender_pn: Option<String>,
    name: Option<GroupName>,
    topic: Option<GroupTopic>,
    join: Option<Vec<String>>,
    leave: Option<Vec<String>>,
    promote: Option<Vec<String>>,
    demote: Option<Vec<String>>,
    timestamp: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GroupName {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct GroupTopic {
    #[serde(default)]
    topic: String,
}

#[derive(Deserialize)]
struct ChatHint {
    #[serde(rename = "Chat")]
    chat: Option<String>,
    #[serde(rename = "JID")]
    jid: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct Addresses {
    chat: Option<String>,
    sender: Option<String>,
    sender_alt: Option<String>,
    #[serde(rename = "SenderPN")]
    sender_pn: Option<String>,
    recipient_alt: Option<String>,
    is_from_me: Option<bool>,
}

#[derive(Deserialize)]
struct AddressedEvent {
    #[serde(rename = "Info")]
    info: Option<Addresses>,
}

impl MediaType {
    fn media_kind(self, media: &MediaContent) -> v1::MediaKind {
        match self {
            MediaType::Image => v1::MediaKind::Image,
            MediaType::Video => v1::MediaKind::Video,
            MediaType::Audio if media.ptt => v1::MediaKind::VoiceNote,
            MediaType::Audio => v1::MediaKind::Audio,
            MediaType::Document => v1::MediaKind::Document,
            MediaType::Sticker => v1::MediaKind::Sticker,
        }
    }
}

impl MediaContent {
    fn to_proto(&self, media_type: MediaType) -> v1::Media {
        let reference = MediaRef {
            kind: media_type,
            body: DownloadBody {
                url: self.url.clone(),
                direct_path: self.direct_path.clone(),
                media_key: self.media_key.clone(),
                mimetype: self.mimetype.clone(),
                file_enc_sha256: self.file_enc_sha256.clone(),
                file_sha256: self.file_sha256.clone(),
                file_length: self.file_length,
            },
        };
        v1::Media {
            kind: media_type.media_kind(self) as i32,
            mime_type: self.mimetype.clone(),
            caption: self.caption.clone(),
            file_name: self.file_name.clone(),
            size: self.file_length,
            media_ref: reference.encode(),
        }
    }
}

impl Content {
    fn unwrap_album_child(mut self) -> Content {
        let child = self
            .associated_child_message
            .take()
            .and_then(|child| child.message);
        child.map_or(self, |child| *child)
    }

    fn media(&self) -> Option<(MediaType, &MediaContent)> {
        let audio_sticker = self
            .audio_sticker_message
            .as_ref()
            .and_then(|sticker| sticker.message.as_ref())
            .and_then(|wrapper| wrapper.sticker_message.as_ref());
        [
            (MediaType::Image, self.image_message.as_ref()),
            (MediaType::Video, self.video_message.as_ref()),
            (MediaType::Audio, self.audio_message.as_ref()),
            (MediaType::Document, self.document_message.as_ref()),
            (MediaType::Sticker, self.sticker_message.as_ref()),
            (MediaType::Sticker, audio_sticker),
        ]
        .into_iter()
        .find_map(|(media_type, media)| media.map(|media| (media_type, media)))
    }

    fn context_info(&self) -> Option<&ContextInfo> {
        let from_media = self
            .media()
            .and_then(|(_, media)| media.context_info.as_ref());
        let from_text = self
            .extended_text_message
            .as_ref()
            .and_then(|text| text.context_info.as_ref());
        from_text.or(from_media)
    }

    fn text(&self) -> Option<String> {
        let text = match (&self.conversation, &self.extended_text_message) {
            (Some(conversation), _) => conversation.as_str(),
            (None, Some(extended)) => extended.text.as_str(),
            (None, None) => self.media().map_or("", |(_, media)| media.caption.as_str()),
        };
        Some(text.to_owned()).filter(|text| !text.is_empty())
    }

    fn is_text(&self) -> bool {
        self.conversation.is_some() || self.extended_text_message.is_some()
    }
}

struct Parsed {
    payload: event::Kind,
    account_kind: Option<AccountEventKind>,
    chat: Option<ChatId>,
    sender: Option<v1::Sender>,
    message_id: String,
    timestamp: Option<Timestamp>,
    from_me: bool,
    text: Option<String>,
}

impl Parsed {
    fn new(payload: event::Kind) -> Self {
        Self {
            payload,
            account_kind: None,
            chat: None,
            sender: None,
            message_id: String::new(),
            timestamp: None,
            from_me: false,
            text: None,
        }
    }

    fn account(kind: AccountEventKind) -> Self {
        Self {
            account_kind: Some(kind),
            ..Self::new(event::Kind::AccountEvent(v1::AccountEvent {
                kind: v1::AccountEventKind::from(kind) as i32,
            }))
        }
    }

    fn other(wuzapi_type: &str, chat: Option<ChatId>) -> Self {
        Self {
            chat,
            ..Self::new(event::Kind::Other(v1::Other {
                r#type: wuzapi_type.to_owned(),
            }))
        }
    }

    fn event_kind(&self) -> EventKind {
        match self.payload {
            event::Kind::Message(_) => EventKind::Message,
            event::Kind::MessageEdit(_) => EventKind::MessageEdit,
            event::Kind::MessageDelete(_) => EventKind::MessageDelete,
            event::Kind::Reaction(_) => EventKind::Reaction,
            event::Kind::PollVote(_) => EventKind::PollVote,
            event::Kind::GroupChange(_) => EventKind::GroupChange,
            event::Kind::Presence(_) => EventKind::Presence,
            event::Kind::Receipt(_) => EventKind::Receipt,
            event::Kind::AccountEvent(_) => EventKind::Account,
            event::Kind::Other(_) => EventKind::Other,
        }
    }
}

fn unparseable(reason: impl Display) -> WebhookError {
    WebhookError::Unparseable(reason.to_string())
}

fn invalid_json(error: serde_json::Error) -> WebhookError {
    unparseable(format!(
        "invalid JSON ({:?}) at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    ))
}

pub(super) fn parse(
    account: &Account,
    body: &[u8],
    received_at: Timestamp,
) -> Result<Vec<Envelope>, WebhookError> {
    let text = std::str::from_utf8(body).map_err(unparseable)?;
    let raw = RawValue::from_string(text.to_owned()).map_err(invalid_json)?;
    let webhook: Webhook = serde_json::from_str(raw.get()).map_err(invalid_json)?;
    let parsed = parse_event(&webhook)?;
    let kind = parsed.event_kind();
    let timestamp = parsed.timestamp.unwrap_or(received_at);
    let sender = parsed
        .sender
        .as_ref()
        .map(|sender| ChatId(sender.id.clone()));
    let event = v1::Event {
        chat: parsed.chat.as_ref().map(chat_proto),
        sender: parsed.sender,
        message_id: parsed.message_id,
        timestamp: Some(to_proto(timestamp)),
        from_me: parsed.from_me,
        kind: Some(parsed.payload),
    };
    Ok(vec![Envelope {
        account: account.id.clone(),
        provider: ProviderKind::WuzApi,
        received_at,
        event,
        kind,
        account_kind: parsed.account_kind,
        chat: parsed.chat,
        sender,
        pairs: proven_pairs(webhook.event.as_deref()),
        text: parsed.text,
        from_me: parsed.from_me,
        raw,
    }])
}

fn parse_event(webhook: &Webhook) -> Result<Parsed, WebhookError> {
    let kind = webhook.kind.as_str();
    if let Some((_, account_kind)) = ACCOUNT_TYPES.iter().find(|(name, _)| *name == kind) {
        return Ok(Parsed::account(*account_kind));
    }
    let event = webhook.event.as_deref();
    match kind {
        MESSAGE_TYPE => parse_message(event_of::<MessageEvent>(event)?, webhook.poll_vote.as_ref()),
        "ReadReceipt" => parse_receipt(kind, event_of::<ReceiptEvent>(event)?),
        "ChatPresence" => parse_chat_presence(kind, event_of::<ChatPresenceEvent>(event)?),
        "UndecryptableMessage" => parse_undecryptable(kind, event_of::<UndecryptableEvent>(event)?),
        "GroupInfo" => parse_group_info(kind, event_of::<GroupInfoEvent>(event)?),
        _ => Ok(Parsed::other(kind, chat_hint(event))),
    }
}

fn event_of<T: for<'de> Deserialize<'de>>(event: Option<&RawValue>) -> Result<T, WebhookError> {
    let event = event.ok_or_else(|| unparseable("the webhook has no event"))?;
    serde_json::from_str(event.get()).map_err(invalid_json)
}

fn chat_hint(event: Option<&RawValue>) -> Option<ChatId> {
    let hint = serde_json::from_str::<ChatHint>(event?.get()).ok()?;
    [hint.chat, hint.jid]
        .into_iter()
        .flatten()
        .find(|id| !id.is_empty())
        .map(ChatId)
}

fn addresses(event: Option<&RawValue>) -> Option<Addresses> {
    let event = event?.get();
    let message = serde_json::from_str::<AddressedEvent>(event).ok()?;
    message.info.or_else(|| serde_json::from_str(event).ok())
}

fn proven_pairs(event: Option<&RawValue>) -> Vec<LidPhone> {
    let Some(addresses) = addresses(event) else {
        return Vec::new();
    };
    let own_recipient = addresses.is_from_me == Some(true);
    [
        (&addresses.sender, &addresses.sender_alt),
        (&addresses.sender, &addresses.sender_pn),
        (
            &addresses.chat,
            &addresses.recipient_alt.filter(|_| own_recipient),
        ),
    ]
    .into_iter()
    .filter_map(|(one, other)| LidPhone::new(one.as_deref()?, other.as_deref()?))
    .collect()
}

fn required_chat(id: String) -> Result<ChatId, WebhookError> {
    if id.is_empty() {
        return Err(unparseable("the event names no chat"));
    }
    Ok(ChatId(id))
}

fn chat_proto(chat: &ChatId) -> v1::Chat {
    let kind = match chat.kind() {
        ChatKind::Group => v1::ChatKind::Group,
        ChatKind::Direct => v1::ChatKind::Direct,
        ChatKind::Other => v1::ChatKind::Other,
    };
    v1::Chat {
        id: chat.0.clone(),
        kind: kind as i32,
    }
}

fn sender_proto(phone_number_id: &str, id: &str, push_name: &str) -> Option<v1::Sender> {
    let chosen = [phone_number_id, id]
        .into_iter()
        .find(|id| !id.is_empty())?;
    Some(v1::Sender {
        id: without_device(chosen),
        push_name: push_name.to_owned(),
    })
}

fn parse_time(text: Option<&str>) -> Option<Timestamp> {
    text?.parse().ok()
}

fn parse_message(event: MessageEvent, vote: Option<&PollVote>) -> Result<Parsed, WebhookError> {
    const NEWSLETTER_ADMIN_EDIT: &str = "3";
    let info = event.info;
    let content = event.message.unwrap_or_default().unwrap_album_child();
    let classified = classify(&content).or_else(|| poll_vote(vote?));
    let parsed = match classified {
        Some((event::Kind::Message(_), text)) if info.edit == NEWSLETTER_ADMIN_EDIT => Parsed {
            text: text.clone(),
            ..Parsed::new(event::Kind::MessageEdit(v1::MessageEdit {
                target_message_id: info.id.clone(),
                text: text.unwrap_or_default(),
            }))
        },
        Some((payload, text)) => Parsed {
            text,
            ..Parsed::new(payload)
        },
        None => Parsed::other(MESSAGE_TYPE, None),
    };
    with_info(parsed, info)
}

fn parse_undecryptable(
    wuzapi_type: &str,
    event: UndecryptableEvent,
) -> Result<Parsed, WebhookError> {
    with_info(Parsed::other(wuzapi_type, None), event.info)
}

fn with_info(mut parsed: Parsed, info: Info) -> Result<Parsed, WebhookError> {
    parsed.chat = Some(required_chat(info.chat)?);
    parsed.sender = sender_proto(&info.sender_alt, &info.sender, &info.push_name);
    parsed.message_id = info.id;
    parsed.timestamp = parse_time(info.timestamp.as_deref());
    parsed.from_me = info.is_from_me;
    Ok(parsed)
}

fn classify(content: &Content) -> Option<(event::Kind, Option<String>)> {
    reaction(content)
        .or_else(|| protocol(content))
        .or_else(|| message(content))
}

fn reaction(content: &Content) -> Option<(event::Kind, Option<String>)> {
    let reaction = content.reaction_message.as_ref()?;
    let target = reaction
        .key
        .as_ref()
        .map(|key| key.id.clone())
        .filter(|id| !id.is_empty())?;
    let payload = event::Kind::Reaction(v1::Reaction {
        target_message_id: target,
        emoji: reaction.text.clone(),
    });
    Some((payload, None))
}

fn poll_vote(vote: &PollVote) -> Option<(event::Kind, Option<String>)> {
    if vote.poll_message_id.is_empty() {
        return None;
    }
    let payload = event::Kind::PollVote(v1::PollVote {
        poll_message_id: vote.poll_message_id.clone(),
        options: vote.selected_options.clone().unwrap_or_default(),
        option_hashes: vote.selected_hashes.clone().unwrap_or_default(),
    });
    Some((payload, None))
}

fn protocol(content: &Content) -> Option<(event::Kind, Option<String>)> {
    const REVOKE: i32 = 0;
    const MESSAGE_EDIT: i32 = 14;
    let protocol = content.protocol_message.as_ref()?;
    let target = protocol
        .key
        .as_ref()
        .map(|key| key.id.clone())
        .filter(|id| !id.is_empty())?;
    match protocol.kind {
        REVOKE => {
            let payload = event::Kind::MessageDelete(v1::MessageDelete {
                target_message_id: target,
            });
            Some((payload, None))
        }
        MESSAGE_EDIT => {
            let text = protocol
                .edited_message
                .as_ref()
                .and_then(|edited| edited.text());
            let payload = event::Kind::MessageEdit(v1::MessageEdit {
                target_message_id: target,
                text: text.clone().unwrap_or_default(),
            });
            Some((payload, text))
        }
        _ => None,
    }
}

fn message(content: &Content) -> Option<(event::Kind, Option<String>)> {
    let media = content.media();
    if media.is_none() && !content.is_text() {
        return None;
    }
    let text = content.text();
    let context = content.context_info();
    let payload = event::Kind::Message(v1::Message {
        text: text.clone().unwrap_or_default(),
        quoted_message_id: context
            .map(|info| info.stanza_id.clone())
            .unwrap_or_default(),
        mentions: context
            .and_then(|info| info.mentioned_jid.clone())
            .unwrap_or_default(),
        media: media.map(|(media_type, media)| media.to_proto(media_type)),
    });
    Some((payload, text))
}

fn parse_receipt(wuzapi_type: &str, event: ReceiptEvent) -> Result<Parsed, WebhookError> {
    let chat = required_chat(event.chat)?;
    let kind = match event.receipt_type.as_str() {
        "" => v1::ReceiptKind::Delivered,
        "read" | "read-self" => v1::ReceiptKind::Read,
        "played" | "played-self" => v1::ReceiptKind::Played,
        _ => return Ok(Parsed::other(wuzapi_type, Some(chat))),
    };
    let message_ids = event
        .message_ids
        .unwrap_or_default()
        .into_iter()
        .filter(|id| !id.is_empty())
        .collect();
    let payload = event::Kind::Receipt(v1::Receipt {
        kind: kind as i32,
        message_ids,
    });
    Ok(Parsed {
        chat: Some(chat),
        sender: sender_proto(&event.sender_alt, &event.sender, ""),
        timestamp: parse_time(event.timestamp.as_deref()),
        from_me: event.is_from_me,
        ..Parsed::new(payload)
    })
}

fn parse_chat_presence(
    wuzapi_type: &str,
    event: ChatPresenceEvent,
) -> Result<Parsed, WebhookError> {
    let chat = required_chat(event.chat)?;
    let state = match (event.state.as_str(), event.media.as_str()) {
        ("composing", "audio") => v1::PresenceState::Recording,
        ("composing", _) => v1::PresenceState::Composing,
        ("paused", _) => v1::PresenceState::Paused,
        _ => return Ok(Parsed::other(wuzapi_type, Some(chat))),
    };
    let payload = event::Kind::Presence(v1::Presence {
        state: state as i32,
    });
    Ok(Parsed {
        chat: Some(chat),
        sender: sender_proto(&event.sender_alt, &event.sender, ""),
        from_me: event.is_from_me,
        ..Parsed::new(payload)
    })
}

fn parse_group_info(wuzapi_type: &str, event: GroupInfoEvent) -> Result<Parsed, WebhookError> {
    let chat = required_chat(event.jid)?;
    let change = v1::GroupChange {
        subject: event.name.map(|name| name.name).unwrap_or_default(),
        description: event.topic.map(|topic| topic.topic).unwrap_or_default(),
        added: event.join.unwrap_or_default(),
        removed: event.leave.unwrap_or_default(),
        promoted: event.promote.unwrap_or_default(),
        demoted: event.demote.unwrap_or_default(),
    };
    if change == v1::GroupChange::default() {
        return Ok(Parsed::other(wuzapi_type, Some(chat)));
    }
    Ok(Parsed {
        chat: Some(chat),
        sender: sender_proto(
            event.sender_pn.as_deref().unwrap_or_default(),
            event.sender.as_deref().unwrap_or_default(),
            "",
        ),
        timestamp: parse_time(event.timestamp.as_deref()),
        ..Parsed::new(event::Kind::GroupChange(change))
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    use axum::http::{HeaderMap, HeaderName, HeaderValue};
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::{Value, json};

    use super::*;
    use crate::crypto;
    use crate::provider::wuzapi::WuzApi;
    use crate::provider::{Limits, Provider};
    use crate::secret::Secret;

    const SECRET: &str = "fixture-secret";
    const GROUP: &str = "120363000000000006@g.us";

    #[derive(Deserialize)]
    struct Fixture {
        headers: BTreeMap<String, String>,
        body: String,
    }

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/wuzapi")
    }

    fn load(name: &str) -> Fixture {
        let path = fixture_dir().join(format!("{name}.json"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn account() -> Account {
        Account {
            id: crate::model::AccountId("main".to_owned()),
            provider: ProviderKind::WuzApi,
            base_url: reqwest::Url::parse("http://wuzapi.invalid").unwrap(),
            token: Secret::new("token".to_owned()),
            webhook_secret: Secret::new(SECRET.to_owned()),
            enabled: true,
        }
    }

    fn received_at() -> Timestamp {
        "2026-01-02T03:04:05Z".parse().unwrap()
    }

    fn signed(body: &str) -> HeaderMap {
        let signature = crypto::sign(&Secret::new(SECRET.to_owned()), body.as_bytes());
        HeaderMap::from_iter([(
            HeaderName::from_static("x-hmac-signature"),
            HeaderValue::from_str(&signature).unwrap(),
        )])
    }

    fn fixture_headers(fixture: &Fixture) -> HeaderMap {
        fixture
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                )
            })
            .collect()
    }

    fn wuzapi() -> WuzApi {
        let limits = Limits {
            command: Duration::from_secs(10),
            slow: Duration::from_secs(30),
            answer_bytes: 64 * 1024 * 1024,
        };
        WuzApi::new(reqwest::Client::new(), limits)
    }

    async fn deliver(headers: &HeaderMap, body: &str) -> Result<Vec<Envelope>, WebhookError> {
        wuzapi()
            .parse_webhook(&account(), headers, body.as_bytes(), received_at())
            .await
    }

    async fn parse_body(body: &str) -> Result<Envelope, WebhookError> {
        let mut envelopes = deliver(&signed(body), body).await?;
        assert_eq!(envelopes.len(), 1);
        Ok(envelopes.remove(0))
    }

    async fn parse_fixture(name: &str) -> Envelope {
        let fixture = load(name);
        let mut envelopes = deliver(&fixture_headers(&fixture), &fixture.body)
            .await
            .unwrap();
        assert_eq!(envelopes.len(), 1, "{name}");
        envelopes.remove(0)
    }

    async fn parse_edited(
        name: &str,
        edit: impl FnOnce(&mut Value),
    ) -> Result<Envelope, WebhookError> {
        let mut value: Value = serde_json::from_str(&load(name).body).unwrap();
        edit(&mut value);
        parse_body(&value.to_string()).await
    }

    fn message_of(envelope: &Envelope) -> &v1::Message {
        let Some(event::Kind::Message(message)) = &envelope.event.kind else {
            panic!("not a message: {:?}", envelope.kind);
        };
        message
    }

    fn media_of(envelope: &Envelope) -> &v1::Media {
        message_of(envelope)
            .media
            .as_ref()
            .expect("a media message")
    }

    fn decoded_ref(media: &v1::Media) -> Value {
        let bytes = URL_SAFE_NO_PAD.decode(&media.media_ref).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn utc(text: &str) -> i64 {
        text.parse::<Timestamp>().unwrap().as_second()
    }

    #[tokio::test]
    async fn a_flipped_byte_is_a_bad_signature() {
        let fixture = load("message-conversation-group-from-other");
        let flipped = fixture.body.replacen("sample", "samplf", 1);
        assert_ne!(flipped, fixture.body);
        let result = deliver(&fixture_headers(&fixture), &flipped).await;
        assert_eq!(result.unwrap_err(), WebhookError::BadSignature);
    }

    #[tokio::test]
    async fn a_missing_or_malformed_signature_is_a_bad_signature() {
        let fixture = load("connected");
        for headers in [
            HeaderMap::new(),
            HeaderMap::from_iter([(
                HeaderName::from_static("x-hmac-signature"),
                HeaderValue::from_static("not-hex"),
            )]),
        ] {
            let result = deliver(&headers, &fixture.body).await;
            assert_eq!(result.unwrap_err(), WebhookError::BadSignature);
        }
    }

    #[tokio::test]
    async fn the_signature_is_checked_against_the_account_secret() {
        let fixture = load("connected");
        let mut other = account();
        other.webhook_secret = Secret::new("other-secret".to_owned());
        let result = wuzapi()
            .parse_webhook(
                &other,
                &fixture_headers(&fixture),
                fixture.body.as_bytes(),
                received_at(),
            )
            .await;
        assert_eq!(result.unwrap_err(), WebhookError::BadSignature);
    }

    #[tokio::test]
    async fn form_encoded_body_is_unparseable() {
        let body = "jsonData=%7B%22type%22%3A%22Connected%22%7D&token=abc";
        let result = parse_body(body).await;
        assert!(matches!(result, Err(WebhookError::Unparseable(_))));
    }

    #[tokio::test]
    async fn body_without_a_type_is_unparseable() {
        let result = parse_body(r#"{"event":{}}"#).await;
        assert!(matches!(result, Err(WebhookError::Unparseable(_))));
    }

    #[tokio::test]
    async fn group_text_message() {
        let envelope = parse_fixture("message-conversation-group-from-other").await;
        assert_eq!(envelope.kind, EventKind::Message);
        assert_eq!(envelope.account_kind, None);
        assert_eq!(envelope.chat, Some(ChatId(GROUP.to_owned())));
        assert_eq!(
            envelope.sender,
            Some(ChatId("550000002033@s.whatsapp.net".to_owned()))
        );
        assert_eq!(envelope.text.as_deref(), Some("sample text 3917"));
        assert!(!envelope.from_me);
        assert_eq!(envelope.account, account().id);
        assert_eq!(envelope.provider, ProviderKind::WuzApi);
        assert_eq!(envelope.received_at, received_at());
        let event = &envelope.event;
        assert_eq!(event.message_id, "8A0A5D4CC232F1BB97CE6BDE84910C40");
        assert_eq!(
            event.chat,
            Some(v1::Chat {
                id: GROUP.to_owned(),
                kind: v1::ChatKind::Group as i32,
            })
        );
        assert_eq!(
            event.sender,
            Some(v1::Sender {
                id: "550000002033@s.whatsapp.net".to_owned(),
                push_name: "Fixture Name 2658".to_owned(),
            })
        );
        assert_eq!(
            event.timestamp.as_ref().map(|ts| ts.seconds),
            Some(utc("2026-12-21T20:50:08Z"))
        );
        assert!(!event.from_me);
        let message = message_of(&envelope);
        assert_eq!(message.text, "sample text 3917");
        assert_eq!(message.quoted_message_id, "");
        assert!(message.mentions.is_empty());
        assert_eq!(message.media, None);
    }

    #[tokio::test]
    async fn direct_text_message() {
        let envelope = parse_fixture("message-extended-text-direct-from-other").await;
        assert_eq!(envelope.kind, EventKind::Message);
        let chat = envelope.chat.unwrap();
        assert_eq!(chat, ChatId("100000000000001@lid".to_owned()));
        assert_eq!(chat.kind(), ChatKind::Direct);
        assert_eq!(
            envelope.event.chat.unwrap().kind,
            v1::ChatKind::Direct as i32
        );
        assert_eq!(envelope.text.as_deref(), Some("sample text 3959"));
        assert_eq!(
            envelope.sender,
            Some(ChatId("550000000003@s.whatsapp.net".to_owned()))
        );
        assert!(!envelope.from_me);
    }

    #[tokio::test]
    async fn reply_carries_the_quoted_message_id() {
        let envelope = parse_fixture("message-extended-text-reply-group-from-other").await;
        assert_eq!(envelope.kind, EventKind::Message);
        assert_eq!(
            message_of(&envelope).quoted_message_id,
            "4AD7348DEC99A7AB5A15"
        );
    }

    #[tokio::test]
    async fn mention_lists_the_mentioned_ids() {
        let envelope = parse_fixture("message-extended-text-mention-group-from-other").await;
        assert_eq!(
            message_of(&envelope).mentions,
            vec!["10000000002050@lid".to_owned()]
        );
    }

    #[tokio::test]
    async fn image_with_caption() {
        let envelope = parse_fixture("message-image-caption-group-from-other").await;
        assert_eq!(envelope.kind, EventKind::Message);
        assert_eq!(envelope.text.as_deref(), Some("sample text 4053"));
        let media = media_of(&envelope);
        assert_eq!(media.kind, v1::MediaKind::Image as i32);
        assert_eq!(media.caption, "sample text 4053");
        assert_eq!(media.mime_type, "image/jpeg");
        assert_eq!(media.size, 191953);
        assert!(!media.media_ref.is_empty());
        assert_eq!(message_of(&envelope).text, "sample text 4053");
    }

    #[tokio::test]
    async fn media_ref_holds_the_download_body() {
        let envelope = parse_fixture("message-image-caption-group-from-other").await;
        assert_eq!(
            decoded_ref(media_of(&envelope)),
            json!({
                "kind": "image",
                "body": {
                    "Url": "https://mmg.whatsapp.net/v/t62.fixture/4052?ccb=11-4",
                    "DirectPath": "/v/t62.fixture/4054?ccb=11-4",
                    "MediaKey": "0tTNsXKiuWPla2kovOnYghrTBzhK7I31hx1yCALRfOU=",
                    "Mimetype": "image/jpeg",
                    "FileEncSHA256": "+Z26iZq3S86TOdLxNNahqGJAaC1UqfafI85MOLZAOSI=",
                    "FileSHA256": "FIyugLTJlDBsqIJR70vW+8LPhE8pfLLQPfnyBIsOELU=",
                    "FileLength": 191953
                }
            })
        );
    }

    #[tokio::test]
    async fn media_kinds() {
        let cases = [
            (
                "message-image-group-from-other",
                v1::MediaKind::Image,
                "image",
            ),
            (
                "message-video-group-from-other",
                v1::MediaKind::Video,
                "video",
            ),
            (
                "message-audio-group-from-other",
                v1::MediaKind::VoiceNote,
                "audio",
            ),
            (
                "message-document-group-from-me",
                v1::MediaKind::Document,
                "document",
            ),
            (
                "message-sticker-group-from-other",
                v1::MediaKind::Sticker,
                "sticker",
            ),
            (
                "message-audio-sticker-group-from-other",
                v1::MediaKind::Sticker,
                "sticker",
            ),
        ];
        for (name, kind, download) in cases {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.kind, EventKind::Message, "{name}");
            assert_eq!(envelope.text, None, "{name}");
            let media = media_of(&envelope);
            assert_eq!(media.kind, kind as i32, "{name}");
            assert_eq!(decoded_ref(media)["kind"], download, "{name}");
            assert!(MediaRef::decode(&media.media_ref).is_some(), "{name}");
        }
    }

    #[tokio::test]
    async fn document_keeps_its_file_name() {
        let envelope = parse_fixture("message-document-group-from-me").await;
        let media = media_of(&envelope);
        assert_eq!(media.file_name, "sample text 3925");
        assert_eq!(media.mime_type, "text/markdown");
    }

    #[tokio::test]
    async fn audio_sticker_unwrapped_by_a_newer_wuzapi_is_still_a_sticker() {
        let envelope = parse_edited("message-audio-sticker-group-from-other", |body| {
            let message = &mut body["event"]["Message"];
            let sticker = message["audioStickerMessage"]["message"]["stickerMessage"].take();
            message
                .as_object_mut()
                .unwrap()
                .remove("audioStickerMessage");
            message["stickerMessage"] = sticker;
            body["event"]["IsAudioSticker"] = json!(true);
        })
        .await
        .unwrap();
        let media = media_of(&envelope);
        assert_eq!(media.kind, v1::MediaKind::Sticker as i32);
        assert_eq!(media.mime_type, "image/webp");
    }

    #[tokio::test]
    async fn reaction() {
        let envelope = parse_fixture("message-reaction-group-from-other").await;
        assert_eq!(envelope.kind, EventKind::Reaction);
        assert_eq!(envelope.chat, Some(ChatId(GROUP.to_owned())));
        assert_eq!(envelope.event.message_id, "1C01170A65CD7D9256F7");
        let Some(event::Kind::Reaction(reaction)) = &envelope.event.kind else {
            panic!("not a reaction");
        };
        assert_eq!(reaction.target_message_id, "CB8E11C47B30616A675C");
        assert_eq!(reaction.emoji, "\u{2705}");
    }

    #[tokio::test]
    async fn poll_vote() {
        let envelope = parse_fixture("message-poll-vote-direct-from-other").await;
        assert_eq!(envelope.kind, EventKind::PollVote);
        assert_eq!(
            envelope.chat,
            Some(ChatId("100000000000000@lid".to_owned()))
        );
        let Some(event::Kind::PollVote(vote)) = &envelope.event.kind else {
            panic!("not a poll vote");
        };
        assert_eq!(vote.poll_message_id, "3EB0A1B2C3D4E5F60718");
        assert_eq!(vote.options, ["Example option"]);
        assert_eq!(
            vote.option_hashes,
            ["0uOnF6JfvErZRJ6eF1eL7tW1hOul5erksCwCHaWM8mQ="]
        );
    }

    #[tokio::test]
    async fn a_poll_vote_wuzapi_could_not_decrypt_is_other() {
        let envelope = parse_edited("message-poll-vote-direct-from-other", |body| {
            body.as_object_mut().unwrap().remove("pollVote");
        })
        .await
        .unwrap();
        assert_eq!(envelope.kind, EventKind::Other);
    }

    #[tokio::test]
    async fn edit() {
        let envelope = parse_fixture("message-protocol-edit-group-from-other-edit-attr-1").await;
        assert_eq!(envelope.kind, EventKind::MessageEdit);
        assert_eq!(
            envelope.chat,
            Some(ChatId("120363000000002023@g.us".to_owned()))
        );
        assert_eq!(envelope.text.as_deref(), Some("sample text 4130"));
        let Some(event::Kind::MessageEdit(edit)) = &envelope.event.kind else {
            panic!("not an edit");
        };
        assert_eq!(edit.target_message_id, "1BCDC183B0F35A68D71A");
        assert_eq!(edit.text, "sample text 4130");
    }

    #[tokio::test]
    async fn delete() {
        for (name, target) in [
            (
                "message-protocol-revoke-group-from-other-edit-attr-7",
                "3214F5692BB653786C6918D99370E7F6",
            ),
            (
                "message-protocol-revoke-group-from-other-edit-attr-8",
                "97D51B4568D753A2A8F1",
            ),
        ] {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.kind, EventKind::MessageDelete, "{name}");
            assert_eq!(envelope.chat, Some(ChatId(GROUP.to_owned())), "{name}");
            assert_eq!(envelope.text, None, "{name}");
            let Some(event::Kind::MessageDelete(delete)) = &envelope.event.kind else {
                panic!("not a delete: {name}");
            };
            assert_eq!(delete.target_message_id, target, "{name}");
        }
    }

    #[tokio::test]
    async fn messages_from_the_account_are_from_me() {
        let envelope = parse_fixture("message-conversation-group-from-me").await;
        assert_eq!(envelope.kind, EventKind::Message);
        assert!(envelope.from_me);
        assert!(envelope.event.from_me);
    }

    #[tokio::test]
    async fn sender_prefers_phone_number_id() {
        let envelope = parse_fixture("message-conversation-group-from-other").await;
        assert_eq!(
            envelope.sender,
            Some(ChatId("550000002033@s.whatsapp.net".to_owned()))
        );
    }

    #[tokio::test]
    async fn sender_falls_back_to_the_lid_and_drops_the_device() {
        let from_me = parse_fixture("message-sender-key-distribution-group-from-me").await;
        assert_eq!(
            from_me.sender,
            Some(ChatId("10000000000002@lid".to_owned()))
        );
        let from_device = parse_fixture("message-image-group-from-other").await;
        assert_eq!(
            from_device.sender,
            Some(ChatId("550000002063@s.whatsapp.net".to_owned()))
        );
    }

    fn pair(lid: &str, phone: &str) -> LidPhone {
        LidPhone::new(lid, phone).unwrap()
    }

    #[tokio::test]
    async fn sender_alt_proves_a_pair_in_either_order_without_device_suffixes() {
        let expected = vec![pair("100000000000001@lid", "5500000000000@s.whatsapp.net")];
        let lid = "100000000000001:7@lid";
        let phone = "5500000000000:7@s.whatsapp.net";
        for (sender, alt) in [(lid, phone), (phone, lid)] {
            let info = json!({"Chat": GROUP, "Sender": sender, "SenderAlt": alt});
            let body = json!({"type": "Message", "event": {"Info": info}});
            let envelope = parse_body(&body.to_string()).await.unwrap();
            assert_eq!(envelope.pairs, expected, "{sender}");
        }
    }

    #[tokio::test]
    async fn recipient_alt_proves_the_pair_of_the_direct_chat_of_an_own_message() {
        let expected = vec![pair("100000000000001@lid", "5500000000000@s.whatsapp.net")];
        let lid = "100000000000001@lid";
        let phone = "5500000000000@s.whatsapp.net";
        for (chat, alt) in [(lid, phone), (phone, lid)] {
            for (from_me, pairs) in [(true, expected.clone()), (false, Vec::new())] {
                let info = json!({"Chat": chat, "RecipientAlt": alt, "IsFromMe": from_me});
                let body = json!({"type": "Message", "event": {"Info": info}});
                let envelope = parse_body(&body.to_string()).await.unwrap();
                assert_eq!(envelope.pairs, pairs, "{chat} {from_me}");
            }
        }
    }

    #[tokio::test]
    async fn fixtures_carry_the_pairs_their_events_prove() {
        let cases = [
            (
                "message-extended-text-direct-from-other",
                "100000000000001@lid",
                "550000000003@s.whatsapp.net",
            ),
            (
                "message-conversation-direct-from-me",
                "100000000002028@lid",
                "550000002029@s.whatsapp.net",
            ),
            (
                "message-image-group-from-other",
                "100000000001268@lid",
                "550000002063@s.whatsapp.net",
            ),
            (
                "group-info-join",
                "10000000000002@lid",
                "550000000011@s.whatsapp.net",
            ),
        ];
        for (name, lid, phone) in cases {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.pairs, [pair(lid, phone)], "{name}");
        }
    }

    #[tokio::test]
    async fn events_without_both_ids_prove_no_pair() {
        for name in [
            "message-conversation-group-from-me",
            "message-conversation-direct-from-other",
            "read-receipt-read",
            "connected",
        ] {
            assert!(parse_fixture(name).await.pairs.is_empty(), "{name}");
        }
    }

    #[tokio::test]
    async fn receipts_and_other_events_prove_pairs_too() {
        for kind in ["ReadReceipt", "ChatPresence"] {
            let event = json!({
                "Chat": GROUP,
                "Sender": "100000000000001@lid",
                "SenderAlt": "5500000000000@s.whatsapp.net",
            });
            let body = json!({"type": kind, "event": event});
            let envelope = parse_body(&body.to_string()).await.unwrap();
            assert_eq!(
                envelope.pairs,
                [pair("100000000000001@lid", "5500000000000@s.whatsapp.net")],
                "{kind}"
            );
        }
    }

    #[tokio::test]
    async fn content_without_a_canonical_shape_is_other_and_keeps_its_chat() {
        for name in [
            "message-sender-key-distribution-group-from-other",
            "message-group-from-other-edit-attr-1",
            "message-protocol-5-direct-from-me",
            "message-protocol-30-group-from-other",
            "message-album-group-from-other",
            "message-enc-reaction-group-from-other",
            "message-enc-event-response-group-from-other",
            "message-event-group-from-other",
            "message-secret-encrypted-group-from-other-edit-attr-1",
        ] {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.kind, EventKind::Other, "{name}");
            assert!(envelope.chat.is_some(), "{name}");
            assert_eq!(envelope.text, None, "{name}");
            let Some(event::Kind::Other(other)) = &envelope.event.kind else {
                panic!("not other: {name}");
            };
            assert_eq!(other.r#type, "Message", "{name}");
        }
    }

    #[tokio::test]
    async fn message_without_a_chat_is_unparseable() {
        for name in [
            "message-conversation-group-from-other",
            "message-reaction-group-from-other",
            "message-protocol-edit-group-from-other-edit-attr-1",
            "message-protocol-revoke-group-from-other-edit-attr-7",
            "message-sender-key-distribution-group-from-other",
        ] {
            let result = parse_edited(name, |body| body["event"]["Info"]["Chat"] = json!("")).await;
            assert!(
                matches!(result, Err(WebhookError::Unparseable(_))),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn participant_changes_and_subject_changes() {
        type Listed = fn(&v1::GroupChange) -> &Vec<String>;
        let cases: [(&str, &str, Listed); 4] = [
            ("group-info-join", "120363000000000008@g.us", |c| &c.added),
            ("group-info-leave", "120363000000000014@g.us", |c| {
                &c.removed
            }),
            ("group-info-promote", "120363000000000008@g.us", |c| {
                &c.promoted
            }),
            ("group-info-demote", "120363000000000008@g.us", |c| {
                &c.demoted
            }),
        ];
        for (name, chat, listed) in cases {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.kind, EventKind::GroupChange, "{name}");
            assert_eq!(envelope.chat, Some(ChatId(chat.to_owned())), "{name}");
            assert_eq!(
                envelope.sender,
                Some(ChatId("550000000011@s.whatsapp.net".to_owned())),
                "{name}"
            );
            let Some(event::Kind::GroupChange(change)) = &envelope.event.kind else {
                panic!("not a group change: {name}");
            };
            let listed = listed(change);
            assert_eq!(listed.len(), 1, "{name}");
            assert!(listed[0].ends_with("@lid"), "{name}");
        }
    }

    #[tokio::test]
    async fn group_name_and_topic_changes() {
        let name = parse_fixture("group-info-name").await;
        let Some(event::Kind::GroupChange(change)) = &name.event.kind else {
            panic!("not a group change");
        };
        assert_eq!(change.subject, "Fixture Name 52");
        assert!(change.added.is_empty());
        let topic = parse_fixture("group-info-topic").await;
        let Some(event::Kind::GroupChange(change)) = &topic.event.kind else {
            panic!("not a group change");
        };
        assert_eq!(change.description, "sample text 56");
        assert_eq!(change.subject, "");
    }

    #[tokio::test]
    async fn group_info_without_a_modelled_change_is_other_with_the_group() {
        let envelope = parse_edited("group-info-join", |body| {
            body["event"]["Join"] = Value::Null
        })
        .await
        .unwrap();
        assert_eq!(envelope.kind, EventKind::Other);
        assert_eq!(
            envelope.chat,
            Some(ChatId("120363000000000008@g.us".to_owned()))
        );
    }

    #[tokio::test]
    async fn receipts() {
        let cases = [
            (
                "read-receipt-delivered",
                v1::ReceiptKind::Delivered,
                0,
                false,
            ),
            ("read-receipt-read", v1::ReceiptKind::Read, 1, false),
            ("read-receipt-read-self", v1::ReceiptKind::Read, 4, true),
        ];
        for (name, kind, ids, from_me) in cases {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.kind, EventKind::Receipt, "{name}");
            assert!(envelope.chat.is_some(), "{name}");
            assert_eq!(envelope.from_me, from_me, "{name}");
            let Some(event::Kind::Receipt(receipt)) = &envelope.event.kind else {
                panic!("not a receipt: {name}");
            };
            assert_eq!(receipt.kind, kind as i32, "{name}");
            assert_eq!(receipt.message_ids.len(), ids, "{name}");
        }
    }

    fn presence_of(envelope: &Envelope) -> v1::PresenceState {
        let Some(event::Kind::Presence(presence)) = &envelope.event.kind else {
            panic!("not a presence: {:?}", envelope.kind);
        };
        presence.state()
    }

    #[tokio::test]
    async fn a_typing_notice_is_composing() {
        let envelope = parse_fixture("chat-presence").await;
        assert_eq!(envelope.kind, EventKind::Presence);
        assert_eq!(envelope.chat, Some(ChatId(GROUP.to_owned())));
        assert_eq!(
            envelope.sender,
            Some(ChatId("10000000000007@lid".to_owned()))
        );
        assert!(!envelope.from_me);
        assert_eq!(presence_of(&envelope), v1::PresenceState::Composing);
    }

    #[tokio::test]
    async fn composing_audio_is_recording() {
        let envelope = parse_edited("chat-presence", |body| {
            body["event"]["Media"] = json!("audio");
            body["event"]["SenderAlt"] = json!("5500000000000@s.whatsapp.net");
            body["event"]["IsFromMe"] = json!(true);
        })
        .await
        .unwrap();
        assert_eq!(presence_of(&envelope), v1::PresenceState::Recording);
        assert_eq!(
            envelope.sender,
            Some(ChatId("5500000000000@s.whatsapp.net".to_owned()))
        );
        assert!(envelope.from_me);
    }

    #[tokio::test]
    async fn a_paused_notice_is_paused() {
        let envelope = parse_edited("chat-presence", |body| {
            body["event"]["State"] = json!("paused");
        })
        .await
        .unwrap();
        assert_eq!(presence_of(&envelope), v1::PresenceState::Paused);
    }

    #[tokio::test]
    async fn an_unknown_presence_state_is_other_with_its_chat() {
        let envelope = parse_edited("chat-presence", |body| {
            body["event"]["State"] = json!("thinking");
        })
        .await
        .unwrap();
        assert_eq!(envelope.kind, EventKind::Other);
        assert_eq!(envelope.chat, Some(ChatId(GROUP.to_owned())));
    }

    #[tokio::test]
    async fn history_sync_is_an_account_event() {
        let cases = [
            (
                "history-sync",
                AccountEventKind::HistorySync,
                v1::AccountEventKind::HistorySync,
            ),
            (
                "connected",
                AccountEventKind::Connected,
                v1::AccountEventKind::Connected,
            ),
            (
                "logged-out",
                AccountEventKind::LoggedOut,
                v1::AccountEventKind::LoggedOut,
            ),
            (
                "qr",
                AccountEventKind::PairingRequired,
                v1::AccountEventKind::PairingRequired,
            ),
        ];
        for (name, account_kind, proto_kind) in cases {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.kind, EventKind::Account, "{name}");
            assert_eq!(envelope.account_kind, Some(account_kind), "{name}");
            assert_eq!(envelope.chat, None, "{name}");
            assert_eq!(envelope.sender, None, "{name}");
            assert_eq!(envelope.text, None, "{name}");
            assert_eq!(envelope.event.chat, None, "{name}");
            let Some(event::Kind::AccountEvent(account_event)) = &envelope.event.kind else {
                panic!("not an account event: {name}");
            };
            assert_eq!(account_event.kind, proto_kind as i32, "{name}");
            assert_eq!(
                envelope.event.timestamp.as_ref().map(|ts| ts.seconds),
                Some(received_at().as_second()),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn disconnected_is_an_account_event() {
        let envelope = parse_edited("connected", |body| body["type"] = json!("Disconnected"))
            .await
            .unwrap();
        assert_eq!(envelope.kind, EventKind::Account);
        assert_eq!(envelope.account_kind, Some(AccountEventKind::Disconnected));
    }

    #[tokio::test]
    async fn unmapped_types_are_other_with_the_chat_when_the_event_names_one() {
        let cases = [
            ("call-offer", "CallOffer", None, None, false),
            ("pair-success", "PairSuccess", None, None, false),
            (
                "offline-sync-completed",
                "OfflineSyncCompleted",
                None,
                None,
                false,
            ),
            (
                "undecryptable-message",
                "UndecryptableMessage",
                Some("10000000002077@lid"),
                Some("10000000000002@lid"),
                true,
            ),
            (
                "joined-group",
                "JoinedGroup",
                Some("120363000000000008@g.us"),
                None,
                false,
            ),
        ];
        for (name, wuzapi_type, chat, sender, from_me) in cases {
            let envelope = parse_fixture(name).await;
            assert_eq!(envelope.kind, EventKind::Other, "{name}");
            assert_eq!(envelope.account_kind, None, "{name}");
            assert_eq!(
                envelope.chat,
                chat.map(|id| ChatId(id.to_owned())),
                "{name}"
            );
            assert_eq!(
                envelope.sender,
                sender.map(|id| ChatId(id.to_owned())),
                "{name}"
            );
            assert_eq!(envelope.from_me, from_me, "{name}");
            let Some(event::Kind::Other(other)) = &envelope.event.kind else {
                panic!("not other: {name}");
            };
            assert_eq!(other.r#type, wuzapi_type, "{name}");
        }
    }

    #[tokio::test]
    async fn unknown_type_becomes_other_with_raw() {
        let body = load("connected")
            .body
            .replace("\"type\":\"Connected\"", "\"type\":\"BrandNewThing\"");
        assert!(body.contains("BrandNewThing"));
        let envelope = parse_body(&body).await.unwrap();
        assert_eq!(envelope.kind, EventKind::Other);
        assert_eq!(envelope.chat, None);
        let Some(event::Kind::Other(other)) = &envelope.event.kind else {
            panic!("not other");
        };
        assert_eq!(other.r#type, "BrandNewThing");
        assert_eq!(envelope.raw.get(), body);
    }

    #[tokio::test]
    async fn raw_is_the_whole_body() {
        let original = load("message-conversation-group-from-other").body;
        let body = format!(
            "{},\"pollVote\":{{\"selectedOptions\":[\"a\"]}}}}",
            original.strip_suffix('}').unwrap()
        );
        let envelope = parse_body(&body).await.unwrap();
        assert_eq!(envelope.raw.get(), body);
        let raw: Value = serde_json::from_str(envelope.raw.get()).unwrap();
        assert_eq!(raw["type"], "Message");
        assert_eq!(raw["pollVote"]["selectedOptions"], json!(["a"]));
        assert!(raw["event"]["Info"].is_object());
    }

    #[tokio::test]
    async fn every_fixture_verifies_and_keeps_its_whole_body_as_raw() {
        let mut checked = 0;
        for entry in std::fs::read_dir(fixture_dir()).unwrap() {
            let path = entry.unwrap().path();
            let fixture: Fixture = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let mut envelopes = deliver(&fixture_headers(&fixture), &fixture.body)
                .await
                .unwrap_or_else(|error| panic!("{}: {error:?}", path.display()));
            assert_eq!(
                envelopes.remove(0).raw.get(),
                fixture.body,
                "{}",
                path.display()
            );
            checked += 1;
        }
        assert_eq!(checked, 82);
    }

    #[tokio::test]
    async fn group_info_without_a_sender_still_parses() {
        let envelope = parse_edited("group-info-join", |body| {
            body["event"]["Sender"] = Value::Null;
            body["event"]["SenderPN"] = Value::Null;
        })
        .await
        .unwrap();
        assert_eq!(envelope.kind, EventKind::GroupChange);
        assert_eq!(envelope.sender, None);
        assert_eq!(envelope.event.sender, None);
    }

    #[tokio::test]
    async fn album_child_is_a_media_message() {
        let envelope = parse_fixture("message-associated-child-group-from-other").await;
        assert_eq!(envelope.kind, EventKind::Message);
        assert_eq!(envelope.chat, Some(ChatId(GROUP.to_owned())));
        let media = media_of(&envelope);
        assert_eq!(media.kind, v1::MediaKind::Image as i32);
        let reference = decoded_ref(media);
        assert_eq!(reference["kind"], "image");
        assert!(
            reference["body"]["MediaKey"]
                .as_str()
                .is_some_and(|key| !key.is_empty())
        );
    }

    #[tokio::test]
    async fn newsletter_admin_edit_is_an_edit_of_the_original_id() {
        let envelope = parse_fixture("message-image-caption-direct-from-other-edit-attr-3").await;
        assert_eq!(envelope.kind, EventKind::MessageEdit);
        assert_eq!(
            envelope.chat,
            Some(ChatId("900000000000002061@newsletter".to_owned()))
        );
        assert_eq!(envelope.text.as_deref(), Some("sample text 4041"));
        let Some(event::Kind::MessageEdit(edit)) = &envelope.event.kind else {
            panic!("not an edit");
        };
        assert_eq!(edit.target_message_id, "DF0F39ECFCA635B465ECC4");
        assert_eq!(edit.text, "sample text 4041");
    }

    #[tokio::test]
    async fn reaction_without_a_target_is_other() {
        let envelope = parse_edited("message-reaction-group-from-other", |body| {
            body["event"]["Message"]["reactionMessage"]["key"]["ID"] = json!("");
        })
        .await
        .unwrap();
        assert_eq!(envelope.kind, EventKind::Other);
        assert_eq!(envelope.chat, Some(ChatId(GROUP.to_owned())));
    }

    #[tokio::test]
    async fn unparseable_reason_does_not_quote_the_body() {
        let result = parse_edited("message-conversation-group-from-other", |body| {
            body["event"]["Info"]["IsFromMe"] = json!("distinctive-secret-text");
        })
        .await;
        let Err(WebhookError::Unparseable(reason)) = result else {
            panic!("expected Unparseable");
        };
        assert!(!reason.contains("distinctive-secret-text"), "{reason}");
        assert!(reason.contains("line"), "{reason}");
    }
}
