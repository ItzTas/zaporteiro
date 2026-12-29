use std::fmt::Display;

use jiff::Timestamp;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use crate::contract::v1::{self, event};
use crate::envelope::{AccountEventKind, Envelope, EventKind};
use crate::identity::{LidPhone, without_device};
use crate::model::{Account, ChatId, ChatKind};
use crate::provider::{WebhookError, sender};
use crate::timestamp::to_proto;

pub(super) type MediaRefs<'a> = &'a dyn Fn(&str, MediaType, &MediaContent) -> String;

const REVOKE: i32 = 0;
const MESSAGE_EDIT: i32 = 14;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum MediaType {
    Image,
    Video,
    Audio,
    Document,
    Sticker,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    Digits(u64),
    Text(String),
}

fn number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    match Number::deserialize(deserializer)? {
        Number::Digits(number) => Ok(number),
        Number::Text(text) => text.parse().map_err(D::Error::custom),
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ProtocolKind {
    Code(i32),
    Name(String),
}

fn protocol_kind<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    const OTHER: i32 = -1;
    Ok(match ProtocolKind::deserialize(deserializer)? {
        ProtocolKind::Code(code) => code,
        ProtocolKind::Name(name) => match name.as_str() {
            "REVOKE" => REVOKE,
            "MESSAGE_EDIT" => MESSAGE_EDIT,
            _ => OTHER,
        },
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct MessageEvent {
    pub(super) info: Info,
    pub(super) message: Option<Content>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct Info {
    #[serde(rename = "ID", default)]
    pub(super) id: String,
    pub(super) chat: String,
    #[serde(default)]
    pub(super) sender: String,
    #[serde(default)]
    pub(super) sender_alt: String,
    #[serde(default)]
    pub(super) is_from_me: bool,
    #[serde(default)]
    pub(super) push_name: String,
    #[serde(default)]
    pub(super) edit: String,
    pub(super) timestamp: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct Addresses {
    chat: Option<String>,
    sender: Option<String>,
    sender_alt: Option<String>,
    #[serde(rename = "SenderPN")]
    sender_pn: Option<String>,
    recipient_alt: Option<String>,
    is_from_me: Option<bool>,
}

impl Addresses {
    pub(super) fn pairs(self) -> Vec<LidPhone> {
        let own_recipient = self.is_from_me == Some(true);
        [
            (&self.sender, &self.sender_alt),
            (&self.sender, &self.sender_pn),
            (&self.chat, &self.recipient_alt.filter(|_| own_recipient)),
        ]
        .into_iter()
        .filter_map(|(one, other)| LidPhone::new(one.as_deref()?, other.as_deref()?))
        .collect()
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Content {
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
    #[serde(rename = "quotedMessage")]
    quoted_message: Option<Box<Content>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MediaContent {
    #[serde(rename = "URL", default)]
    pub(super) url: String,
    #[serde(default)]
    pub(super) direct_path: String,
    #[serde(default)]
    pub(super) media_key: String,
    #[serde(default)]
    pub(super) mimetype: String,
    #[serde(rename = "fileEncSHA256", default)]
    pub(super) file_enc_sha256: String,
    #[serde(rename = "fileSHA256", default)]
    pub(super) file_sha256: String,
    #[serde(default, deserialize_with = "number")]
    pub(super) file_length: u64,
    #[serde(default)]
    pub(super) caption: String,
    #[serde(default)]
    pub(super) file_name: String,
    #[serde(rename = "PTT", default)]
    pub(super) ptt: bool,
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
    #[serde(rename = "type", default, deserialize_with = "protocol_kind")]
    kind: i32,
    edited_message: Option<Box<Content>>,
}

#[derive(Deserialize)]
struct MessageKey {
    #[serde(rename = "ID", default)]
    id: String,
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
    fn to_proto(&self, media_type: MediaType, media_ref: String) -> v1::Media {
        v1::Media {
            kind: media_type.media_kind(self) as i32,
            mime_type: self.mimetype.clone(),
            caption: self.caption.clone(),
            file_name: self.file_name.clone(),
            size: self.file_length,
            media_ref,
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

pub(super) struct Parsed {
    pub(super) payload: event::Kind,
    pub(super) account_kind: Option<AccountEventKind>,
    pub(super) chat: Option<ChatId>,
    pub(super) sender: Option<v1::Sender>,
    pub(super) message_id: String,
    pub(super) timestamp: Option<Timestamp>,
    pub(super) from_me: bool,
    pub(super) text: Option<String>,
}

impl Parsed {
    pub(super) fn new(payload: event::Kind) -> Self {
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

    pub(super) fn account(kind: AccountEventKind) -> Self {
        Self {
            account_kind: Some(kind),
            ..Self::new(event::Kind::AccountEvent(v1::AccountEvent {
                kind: v1::AccountEventKind::from(kind) as i32,
            }))
        }
    }

    pub(super) fn other(event_type: &str, chat: Option<ChatId>) -> Self {
        Self {
            chat,
            ..Self::new(event::Kind::Other(v1::Other {
                r#type: event_type.to_owned(),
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

pub(super) fn unparseable(reason: impl Display) -> WebhookError {
    WebhookError::Unparseable(reason.to_string())
}

pub(super) fn invalid_json(error: serde_json::Error) -> WebhookError {
    unparseable(format!(
        "invalid JSON ({:?}) at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    ))
}

pub(super) fn required_chat(id: String) -> Result<ChatId, WebhookError> {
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

pub(super) fn sender_proto(phone_number_id: &str, id: &str, push_name: &str) -> Option<v1::Sender> {
    let chosen = [phone_number_id, id]
        .into_iter()
        .find(|id| !id.is_empty())?;
    let pair = LidPhone::new(phone_number_id, id);
    Some(v1::Sender {
        push_name: push_name.to_owned(),
        ..sender(&without_device(chosen), pair)
    })
}

pub(super) fn parse_time(text: Option<&str>) -> Option<Timestamp> {
    text?.parse().ok()
}

pub(super) fn parse_message(
    event_type: &str,
    event: MessageEvent,
    vote: Option<v1::PollVote>,
    media_refs: MediaRefs<'_>,
) -> Result<Parsed, WebhookError> {
    const NEWSLETTER_ADMIN_EDIT: &str = "3";
    let info = event.info;
    let content = event.message.unwrap_or_default().unwrap_album_child();
    let classified = classify(&content, &info.id, media_refs).or_else(|| poll_vote(vote?));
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
        None => Parsed::other(event_type, None),
    };
    with_info(parsed, info)
}

pub(super) fn with_info(mut parsed: Parsed, info: Info) -> Result<Parsed, WebhookError> {
    parsed.chat = Some(required_chat(info.chat)?);
    parsed.sender = sender_proto(&info.sender_alt, &info.sender, &info.push_name);
    parsed.message_id = info.id;
    parsed.timestamp = parse_time(info.timestamp.as_deref());
    parsed.from_me = info.is_from_me;
    Ok(parsed)
}

fn classify(
    content: &Content,
    id: &str,
    media_refs: MediaRefs<'_>,
) -> Option<(event::Kind, Option<String>)> {
    reaction(content)
        .or_else(|| protocol(content))
        .or_else(|| message(content, id, media_refs))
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

fn poll_vote(vote: v1::PollVote) -> Option<(event::Kind, Option<String>)> {
    (!vote.poll_message_id.is_empty()).then_some((event::Kind::PollVote(vote), None))
}

fn protocol(content: &Content) -> Option<(event::Kind, Option<String>)> {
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

fn message(
    content: &Content,
    id: &str,
    media_refs: MediaRefs<'_>,
) -> Option<(event::Kind, Option<String>)> {
    let media = content.media();
    if media.is_none() && !content.is_text() {
        return None;
    }
    let text = content.text();
    let context = content.context_info();
    let refer = |id: &str, (media_type, media): (MediaType, &MediaContent)| {
        media.to_proto(media_type, media_refs(id, media_type, media))
    };
    let quoted_media = context.and_then(|info| {
        let quoted = info.quoted_message.as_ref()?.media()?;
        Some(refer(&info.stanza_id, quoted))
    });
    let payload = event::Kind::Message(v1::Message {
        text: text.clone().unwrap_or_default(),
        quoted_message_id: context
            .map(|info| info.stanza_id.clone())
            .unwrap_or_default(),
        mentions: context
            .and_then(|info| info.mentioned_jid.clone())
            .unwrap_or_default(),
        media: media.map(|media| refer(id, media)),
        quoted_media,
    });
    Some((payload, text))
}

pub(super) fn envelope(
    account: &Account,
    received_at: Timestamp,
    parsed: Parsed,
    pairs: Vec<LidPhone>,
    raw: Box<RawValue>,
) -> Envelope {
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
    Envelope {
        account: account.id.clone(),
        provider: account.provider,
        received_at,
        event,
        kind,
        account_kind: parsed.account_kind,
        chat: parsed.chat,
        sender,
        pairs,
        text: parsed.text,
        from_me: parsed.from_me,
        raw,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const TARGET: &str = "3EB000000000000000AA";

    fn parsed(message: Value) -> Parsed {
        let event = json!({
            "Info": {"ID": "3EB000000000000000BB", "Chat": "120363000000000006@g.us"},
            "Message": message,
        });
        let event = serde_json::from_value(event).unwrap();
        parse_message("Message", event, None, &|id, _, _| format!("media of {id}")).unwrap()
    }

    fn message(content: Value) -> v1::Message {
        let event::Kind::Message(message) = parsed(content).payload else {
            panic!("the content is a message");
        };
        message
    }

    #[test]
    fn a_reply_carries_the_media_it_quotes() {
        let quoting = |quoted: Value| json!({"stanzaID": TARGET, "quotedMessage": quoted});
        let image = json!({"imageMessage": {"mimetype": "image/jpeg", "caption": "look"}});
        let text = json!({"conversation": "look"});
        let expected = v1::Media {
            kind: v1::MediaKind::Image as i32,
            mime_type: "image/jpeg".to_owned(),
            caption: "look".to_owned(),
            media_ref: format!("media of {TARGET}"),
            ..v1::Media::default()
        };

        for (kind, quoted, quoted_media) in [
            ("extendedTextMessage", &image, Some(expected.clone())),
            ("stickerMessage", &image, Some(expected)),
            ("extendedTextMessage", &text, None),
        ] {
            let reply = message(json!({kind: {"contextInfo": quoting(quoted.clone())}}));
            assert_eq!(reply.quoted_message_id, TARGET);
            assert_eq!(reply.quoted_media, quoted_media, "{kind}: {quoted}");
        }
    }

    #[test]
    fn a_file_size_is_read_from_a_number_or_from_text() {
        for size in [json!(2048), json!("2048")] {
            let media = message(json!({"imageMessage": {"fileLength": size}})).media;
            let media = media.unwrap();
            assert_eq!(media.size, 2048);
            assert_eq!(media.media_ref, "media of 3EB000000000000000BB");
        }
    }

    #[test]
    fn a_protocol_type_is_read_from_its_number_or_its_name() {
        let edited = json!({"conversation": "new text"});
        for (kind, name) in [
            (json!(0), EventKind::MessageDelete),
            (json!("REVOKE"), EventKind::MessageDelete),
            (json!(14), EventKind::MessageEdit),
            (json!("MESSAGE_EDIT"), EventKind::MessageEdit),
            (json!(3), EventKind::Other),
            (json!("EPHEMERAL_SETTING"), EventKind::Other),
        ] {
            let parsed = parsed(json!({"protocolMessage": {
                "key": {"ID": TARGET},
                "type": kind,
                "editedMessage": edited,
            }}));
            assert_eq!(parsed.event_kind(), name, "{kind}");
        }
    }
}
