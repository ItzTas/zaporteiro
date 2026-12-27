use crate::contract::v1::command::Kind;
use crate::contract::v1::{self, MediaKind, ParticipantAction, PresenceState};
use crate::model::{ChatId, ChatKind, mime_essence};

pub(super) enum Access {
    Chat(ChatId),
    Account,
}

type Checked<T = ()> = Result<T, &'static str>;

pub(super) fn access(command: &Kind) -> Checked<Access> {
    match command {
        Kind::SendText(command) => send_text(command),
        Kind::SendMedia(command) => send_media(command),
        Kind::SendReaction(command) => send_reaction(command),
        Kind::SetPresence(command) => set_presence(command),
        Kind::GetGroupInfo(command) => group(&command.chat).map(Access::Chat),
        Kind::ListGroups(_) => Ok(Access::Account),
        Kind::UpdateParticipants(command) => update_participants(command),
        Kind::GetUserInfo(command) => {
            person(&chat(&command.chat)?.0)?;
            Ok(Access::Account)
        }
        Kind::GetAvatar(command) => {
            chat(&command.chat)?;
            Ok(Access::Account)
        }
        Kind::DownloadMedia(command) => download_media(command),
    }
}

fn canonical(id: &str) -> Checked<ChatId> {
    let id = ChatId(id.to_owned());
    if !id.is_canonical() {
        return Err("a chat id is not complete and canonical");
    }
    Ok(id)
}

fn chat(chat: &Option<v1::Chat>) -> Checked<ChatId> {
    canonical(&chat.as_ref().ok_or("a chat is required")?.id)
}

fn group(of: &Option<v1::Chat>) -> Checked<ChatId> {
    let id = chat(of)?;
    if id.kind() != ChatKind::Group {
        return Err("the chat is not a group");
    }
    Ok(id)
}

fn person(id: &str) -> Checked {
    if canonical(id)?.kind() != ChatKind::Direct {
        return Err("an id does not name a person");
    }
    Ok(())
}

fn quote(message_id: &str, sender_id: &str) -> Checked {
    if message_id.is_empty() && sender_id.is_empty() {
        return Ok(());
    }
    if message_id.is_empty() || sender_id.is_empty() {
        return Err("a quote needs both the message id and its sender");
    }
    person(sender_id)
}

fn send_text(command: &v1::SendText) -> Checked<Access> {
    let to = chat(&command.chat)?;
    if command.text.is_empty() {
        return Err("the text is empty");
    }
    quote(&command.quoted_message_id, &command.quoted_sender_id)?;
    for mention in &command.mentions {
        person(mention)?;
    }
    Ok(Access::Chat(to))
}

fn send_media(command: &v1::SendMedia) -> Checked<Access> {
    let to = chat(&command.chat)?;
    let kind = MediaKind::try_from(command.kind).unwrap_or_default();
    if kind == MediaKind::Unspecified {
        return Err("a media kind is required");
    }
    if command.data.is_empty() {
        return Err("the media data is empty");
    }
    if !mime_type_fits(kind, &command.mime_type) {
        return Err("the mime type does not fit the media kind");
    }
    if kind == MediaKind::Document && command.file_name.is_empty() {
        return Err("a document needs a file name");
    }
    if kind != MediaKind::Document && !command.file_name.is_empty() {
        return Err("only a document has a file name");
    }
    let captioned = matches!(
        kind,
        MediaKind::Image | MediaKind::Video | MediaKind::Document
    );
    if !captioned && !command.caption.is_empty() {
        return Err("this media kind has no caption");
    }
    quote(&command.quoted_message_id, &command.quoted_sender_id)?;
    Ok(Access::Chat(to))
}

fn mime_type_fits(kind: MediaKind, mime_type: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&byte))
    };
    let Some((top, sub)) = mime_essence(mime_type).split_once('/') else {
        return false;
    };
    if !token(top) || !token(sub) {
        return false;
    }
    match kind {
        MediaKind::Image => top == "image",
        MediaKind::Video => top == "video",
        MediaKind::Audio | MediaKind::VoiceNote => top == "audio",
        MediaKind::Sticker => top == "image" || top == "video",
        MediaKind::Document => true,
        MediaKind::Unspecified => false,
    }
}

fn send_reaction(command: &v1::SendReaction) -> Checked<Access> {
    let to = chat(&command.chat)?;
    if command.target_message_id.is_empty() {
        return Err("a target message is required");
    }
    if command.target_message_id.starts_with("me:") || command.emoji == "remove" {
        return Err("a reaction carries a marker reserved by the router");
    }
    if !command.target_sender_id.is_empty() {
        person(&command.target_sender_id)?;
    }
    let author_unknown = command.target_sender_id.is_empty() && !command.target_from_me;
    if author_unknown && to.kind() == ChatKind::Group {
        return Err("a reaction in a group needs the sender of the target");
    }
    Ok(Access::Chat(to))
}

fn set_presence(command: &v1::SetPresence) -> Checked<Access> {
    let to = chat(&command.chat)?;
    match PresenceState::try_from(command.state) {
        Ok(PresenceState::Composing | PresenceState::Recording | PresenceState::Paused) => {
            Ok(Access::Chat(to))
        }
        _ => Err("the presence state is not one a chat can show"),
    }
}

fn update_participants(command: &v1::UpdateParticipants) -> Checked<Access> {
    let to = group(&command.chat)?;
    let action = ParticipantAction::try_from(command.action).unwrap_or_default();
    if action == ParticipantAction::Unspecified {
        return Err("a participant action is required");
    }
    if command.participant_ids.is_empty() {
        return Err("no participant was named");
    }
    for participant in &command.participant_ids {
        person(participant)?;
    }
    Ok(Access::Chat(to))
}

fn download_media(command: &v1::DownloadMedia) -> Checked<Access> {
    if command.chat.is_some() {
        chat(&command.chat)?;
    }
    if command.media_ref.is_empty() {
        return Err("a media reference is required");
    }
    Ok(Access::Account)
}
