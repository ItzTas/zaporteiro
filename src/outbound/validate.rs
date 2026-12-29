use std::collections::HashSet;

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
        Kind::SendPoll(command) => send_poll(command),
        Kind::EditMessage(command) => edit_message(command),
        Kind::DeleteMessage(command) => delete_message(command),
        Kind::PinMessage(command) => pin_message(command),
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

pub(super) fn canonical(id: &str) -> Checked<ChatId> {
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

fn people(ids: &[String]) -> Checked {
    ids.iter().try_for_each(|id| person(id))
}

fn target(to: &ChatId, message_id: &str, sender_id: &str, from_me: bool) -> Checked {
    if message_id.is_empty() {
        return Err("a target message is required");
    }
    if !sender_id.is_empty() {
        return person(sender_id);
    }
    if !from_me && to.kind() == ChatKind::Group {
        return Err("a target message in a group needs its sender");
    }
    Ok(())
}

fn send_text(command: &v1::SendText) -> Checked<Access> {
    let to = chat(&command.chat)?;
    if command.text.is_empty() {
        return Err("the text is empty");
    }
    quote(&command.quoted_message_id, &command.quoted_sender_id)?;
    people(&command.mentions)?;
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
    if !captioned && !command.mentions.is_empty() {
        return Err("only a media kind with a caption has mentions");
    }
    if kind != MediaKind::Video && command.gif {
        return Err("only a video plays as a gif");
    }
    people(&command.mentions)?;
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
    target(
        &to,
        &command.target_message_id,
        &command.target_sender_id,
        command.target_from_me,
    )?;
    if command.target_message_id.starts_with("me:") || command.emoji == "remove" {
        return Err("a reaction carries a marker reserved by the router");
    }
    Ok(Access::Chat(to))
}

fn send_poll(command: &v1::SendPoll) -> Checked<Access> {
    let to = chat(&command.chat)?;
    if command.question.is_empty() {
        return Err("the question is empty");
    }
    if command.options.len() < 2 {
        return Err("a poll needs at least two options");
    }
    if command.options.iter().any(String::is_empty) {
        return Err("a poll option is empty");
    }
    let distinct: HashSet<&String> = command.options.iter().collect();
    if distinct.len() < command.options.len() {
        return Err("two poll options are the same");
    }
    if command.max_answers as usize > command.options.len() {
        return Err("a poll cannot take more answers than it has options");
    }
    Ok(Access::Chat(to))
}

fn edit_message(command: &v1::EditMessage) -> Checked<Access> {
    let to = chat(&command.chat)?;
    if command.target_message_id.is_empty() {
        return Err("a target message is required");
    }
    if command.text.is_empty() {
        return Err("the text is empty");
    }
    people(&command.mentions)?;
    Ok(Access::Chat(to))
}

fn delete_message(command: &v1::DeleteMessage) -> Checked<Access> {
    let to = chat(&command.chat)?;
    target(
        &to,
        &command.target_message_id,
        &command.target_sender_id,
        command.target_from_me,
    )?;
    if !command.target_from_me && to.kind() != ChatKind::Group {
        return Err("only a group lets a message of somebody else be deleted");
    }
    Ok(Access::Chat(to))
}

fn pin_message(command: &v1::PinMessage) -> Checked<Access> {
    const DAY: u32 = 24 * 60 * 60;
    let to = chat(&command.chat)?;
    target(
        &to,
        &command.target_message_id,
        &command.target_sender_id,
        command.target_from_me,
    )?;
    if ![0, DAY, 7 * DAY, 30 * DAY].contains(&command.seconds) {
        return Err("a message is pinned for 1, 7 or 30 days, or unpinned with 0");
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
    people(&command.participant_ids)?;
    Ok(Access::Chat(to))
}

fn download_media(command: &v1::DownloadMedia) -> Checked<Access> {
    if command.media_ref.is_empty() {
        return Err("a media reference is required");
    }
    Ok(Access::Account)
}
