use std::time::Duration;

use axum::body::Bytes;
use reqwest::header::CONTENT_TYPE;
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Value, json};

use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::contract::v1::{self, MediaKind, ParticipantAction, PresenceState};
use crate::identity::LidPhone;
use crate::model::{Account, ChatId, mime_essence};
use crate::provider::gowa::Gowa;
use crate::provider::gowa::media_ref::MediaRef;
use crate::provider::http::{self, endpoint};
use crate::provider::{
    self, ExecuteError, MEDIA_LIMIT, MEDIA_TOO_LARGE, Member, ProviderError, chat_id, group_result,
    sender,
};

#[derive(Deserialize)]
struct Sent {
    message_id: String,
}

#[derive(Deserialize)]
struct GroupInfo {
    #[serde(default)]
    name: String,
    #[serde(default)]
    topic: String,
    #[serde(default)]
    is_locked: bool,
}

#[derive(Deserialize)]
struct Page<T> {
    data: Option<Vec<T>>,
}

#[derive(Deserialize)]
struct Group {
    jid: String,
    #[serde(default)]
    name: String,
    participants: Option<Vec<Participant>>,
}

#[derive(Deserialize)]
pub(super) struct Participant {
    jid: String,
    #[serde(default)]
    phone_number: String,
    #[serde(default)]
    lid: String,
    #[serde(default)]
    is_admin: bool,
    #[serde(default)]
    is_super_admin: bool,
}

#[derive(Deserialize)]
struct Changed {
    participant: String,
    status: String,
}

#[derive(Deserialize)]
struct Avatar {
    url: String,
}

#[derive(Deserialize)]
struct Stored {
    file_path: String,
    #[serde(default)]
    file_size: u64,
}

impl Gowa {
    pub(super) async fn run(
        &self,
        account: &Account,
        command: &Kind,
    ) -> Result<Outcome, ExecuteError> {
        match command {
            Kind::SendText(command) => self.send_text(account, command).await,
            Kind::SendMedia(command) => self.send_media(account, command).await,
            Kind::SendReaction(command) => self.send_reaction(account, command).await,
            Kind::SendPoll(command) => self.send_poll(account, command).await,
            Kind::EditMessage(command) => self.edit_message(account, command).await,
            Kind::DeleteMessage(command) => self.delete_message(account, command).await,
            Kind::PinMessage(command) => self.pin_message(account, command).await,
            Kind::SetPresence(command) => self.set_presence(account, command).await,
            Kind::GetGroupInfo(command) => self.group_info(account, command).await,
            Kind::ListGroups(_) => self.list_groups(account).await,
            Kind::UpdateParticipants(command) => self.update_participants(account, command).await,
            Kind::GetUserInfo(command) => self.user_info(account, command).await,
            Kind::GetAvatar(command) => self.avatar(account, command).await,
            Kind::DownloadMedia(command) => self.download_media(account, command).await,
        }
    }

    async fn post<T: DeserializeOwned>(
        &self,
        account: &Account,
        path: &[&str],
        body: Value,
        timeout: Duration,
    ) -> Result<T, ProviderError> {
        let request = self
            .client
            .post(endpoint(account, path)?)
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
        self.call(account, request, timeout).await
    }

    async fn act_on_message(
        &self,
        account: &Account,
        id: &str,
        action: &str,
        body: Value,
    ) -> Result<(), ProviderError> {
        let path = ["message", id, action];
        self.post::<IgnoredAny>(account, &path, body, self.limits.command)
            .await?;
        Ok(())
    }

    async fn send_text(
        &self,
        account: &Account,
        command: &v1::SendText,
    ) -> Result<Outcome, ExecuteError> {
        let mut body = json!({
            "phone": chat_id(&command.chat),
            "message": command.text
        });
        if !command.quoted_message_id.is_empty() {
            body["reply_message_id"] = command.quoted_message_id.as_str().into();
        }
        if !command.mentions.is_empty() {
            body["mentions"] = command.mentions.as_slice().into();
        }
        let path = ["send", "message"];
        // GOWA can spend 10 s looking up the people named in the text before it sends.
        let sent: Sent = self.post(account, &path, body, self.limits.slow).await?;
        Ok(Outcome::SendText(v1::send_text::Result {
            message_id: sent.message_id,
            timestamp: None,
        }))
    }

    async fn send_media(
        &self,
        account: &Account,
        command: &v1::SendMedia,
    ) -> Result<Outcome, ExecuteError> {
        let (route, form) = media_form(command)?;
        let request = self
            .client
            .post(endpoint(account, &["send", route])?)
            .multipart(form);
        let sent: Sent = self.call(account, request, self.limits.slow).await?;
        Ok(Outcome::SendMedia(v1::send_media::Result {
            message_id: sent.message_id,
            timestamp: None,
        }))
    }

    async fn send_reaction(
        &self,
        account: &Account,
        command: &v1::SendReaction,
    ) -> Result<Outcome, ExecuteError> {
        let body = json!({"phone": chat_id(&command.chat), "emoji": command.emoji});
        self.act_on_message(account, &command.target_message_id, "reaction", body)
            .await?;
        Ok(Outcome::SendReaction(v1::send_reaction::Result {}))
    }

    async fn send_poll(
        &self,
        account: &Account,
        command: &v1::SendPoll,
    ) -> Result<Outcome, ExecuteError> {
        let max_answer = match command.max_answers as usize {
            0 => command.options.len(),
            max => max,
        };
        let body = json!({
            "phone": chat_id(&command.chat),
            "question": command.question,
            "options": command.options,
            "max_answer": max_answer
        });
        let path = ["send", "poll"];
        let sent: Sent = self.post(account, &path, body, self.limits.command).await?;
        Ok(Outcome::SendPoll(v1::send_poll::Result {
            message_id: sent.message_id,
        }))
    }

    async fn edit_message(
        &self,
        account: &Account,
        command: &v1::EditMessage,
    ) -> Result<Outcome, ExecuteError> {
        let body = json!({
            "phone": chat_id(&command.chat),
            "message": command.text
        });
        self.act_on_message(account, &command.target_message_id, "update", body)
            .await?;
        Ok(Outcome::EditMessage(v1::edit_message::Result {}))
    }

    async fn delete_message(
        &self,
        account: &Account,
        command: &v1::DeleteMessage,
    ) -> Result<Outcome, ExecuteError> {
        let body = json!({"phone": chat_id(&command.chat)});
        self.act_on_message(account, &command.target_message_id, "revoke", body)
            .await?;
        Ok(Outcome::DeleteMessage(v1::delete_message::Result {}))
    }

    async fn pin_message(
        &self,
        account: &Account,
        command: &v1::PinMessage,
    ) -> Result<Outcome, ExecuteError> {
        let phone = chat_id(&command.chat);
        let (action, body) = match command.seconds {
            0 => ("unpin", json!({"phone": phone})),
            seconds => ("pin", json!({"phone": phone, "duration": seconds})),
        };
        self.act_on_message(account, &command.target_message_id, action, body)
            .await?;
        Ok(Outcome::PinMessage(v1::pin_message::Result {}))
    }

    async fn set_presence(
        &self,
        account: &Account,
        command: &v1::SetPresence,
    ) -> Result<Outcome, ExecuteError> {
        let action = match PresenceState::try_from(command.state) {
            Ok(PresenceState::Composing) => "start",
            Ok(PresenceState::Paused) => "stop",
            _ => return Err(ExecuteError::Invalid("the presence state is not supported")),
        };
        let body = json!({"phone": chat_id(&command.chat), "action": action});
        let path = ["send", "chat-presence"];
        self.post::<IgnoredAny>(account, &path, body, self.limits.command)
            .await?;
        Ok(Outcome::SetPresence(v1::set_presence::Result {}))
    }

    pub(super) async fn participants(
        &self,
        account: &Account,
        group: &str,
    ) -> Result<Vec<Participant>, ProviderError> {
        let path = ["group", "participants"];
        let query = [("group_id", group)];
        let page: Page<Participant> = self
            .get(account, &path, &query, self.limits.command)
            .await?;
        page.data.ok_or(ProviderError::InvalidResponse)
    }

    async fn group_info(
        &self,
        account: &Account,
        command: &v1::GetGroupInfo,
    ) -> Result<Outcome, ExecuteError> {
        let id = chat_id(&command.chat);
        let path = ["group", "info"];
        let query = [("group_id", id)];
        let (group, participants): (GroupInfo, _) = tokio::try_join!(
            self.get(account, &path, &query, self.limits.command),
            self.participants(account, id)
        )?;
        let people = participants.into_iter().map(Into::into);
        let result = group_result(
            id.to_owned(),
            group.name,
            group.topic,
            group.is_locked,
            people,
        );
        Ok(Outcome::GetGroupInfo(result))
    }

    async fn list_groups(&self, account: &Account) -> Result<Outcome, ExecuteError> {
        let path = ["user", "my", "groups"];
        let query = [("participants", "true")];
        let page: Page<Group> = self.get(account, &path, &query, self.limits.slow).await?;
        let groups = page
            .data
            .into_iter()
            .flatten()
            .map(|group| {
                let people = group.participants.into_iter().flatten().map(Into::into);
                group_result(group.jid, group.name, String::new(), false, people)
            })
            .collect();
        Ok(Outcome::ListGroups(v1::list_groups::Result { groups }))
    }

    // GOWA only changes people named by their phone number.
    async fn phone_of(&self, account: &Account, person: &str) -> Result<String, ExecuteError> {
        if let Some(phone) = person.strip_suffix("@s.whatsapp.net") {
            return Ok(phone.to_owned());
        }
        let info = self.info(account, person, self.limits.command).await?;
        if info.resolved_phone.is_empty() {
            return Err(ExecuteError::Invalid(
                "the phone number of a participant is not known",
            ));
        }
        Ok(info.resolved_phone)
    }

    async fn update_participants(
        &self,
        account: &Account,
        command: &v1::UpdateParticipants,
    ) -> Result<Outcome, ExecuteError> {
        let action = match ParticipantAction::try_from(command.action) {
            Ok(ParticipantAction::Add) => None,
            Ok(ParticipantAction::Remove) => Some("remove"),
            Ok(ParticipantAction::Promote) => Some("promote"),
            Ok(ParticipantAction::Demote) => Some("demote"),
            _ => return Err(ExecuteError::Invalid("a participant action is required")),
        };
        let mut phones = Vec::with_capacity(command.participant_ids.len());
        for person in &command.participant_ids {
            phones.push(self.phone_of(account, person).await?);
        }
        let body = json!({"group_id": chat_id(&command.chat), "participants": phones});
        let path: Vec<&str> = ["group", "participants"]
            .into_iter()
            .chain(action)
            .collect();
        let changed: Vec<Changed> = self.post(account, &path, body, self.limits.command).await?;
        let participants = changed
            .into_iter()
            .map(|changed| v1::update_participants::Participant {
                id: changed.participant,
                refused: changed.status != "success",
            })
            .collect();
        Ok(Outcome::UpdateParticipants(
            v1::update_participants::Result { participants },
        ))
    }

    async fn user_info(
        &self,
        account: &Account,
        command: &v1::GetUserInfo,
    ) -> Result<Outcome, ExecuteError> {
        let id = chat_id(&command.chat);
        let info = self.info(account, id, self.limits.command).await?;
        let pair = [&info.resolved_lid, &phone_id(&info.resolved_phone)]
            .into_iter()
            .find_map(|other| LidPhone::new(id, other));
        let user = info
            .data
            .into_iter()
            .next()
            .ok_or(ProviderError::InvalidResponse)?;
        Ok(Outcome::GetUserInfo(v1::get_user_info::Result {
            sender: Some(sender(id, pair)),
            status: user.status,
        }))
    }

    async fn avatar(
        &self,
        account: &Account,
        command: &v1::GetAvatar,
    ) -> Result<Outcome, ExecuteError> {
        let query = [("phone", chat_id(&command.chat)), ("is_preview", "false")];
        let path = ["user", "avatar"];
        let avatar: Result<Avatar, _> = self.get(account, &path, &query, self.limits.command).await;
        let url = match avatar {
            Ok(avatar) => avatar.url,
            // GOWA answers 404 for a chat that has no picture, and 403 for a hidden one.
            Err(ProviderError::Status(404)) => String::new(),
            Err(error) => return Err(error.into()),
        };
        Ok(Outcome::GetAvatar(v1::get_avatar::Result { url }))
    }

    async fn download_media(
        &self,
        account: &Account,
        command: &v1::DownloadMedia,
    ) -> Result<Outcome, ExecuteError> {
        let media = MediaRef::decode(&command.media_ref, &account.webhook_secret)
            .ok_or(ExecuteError::Invalid("the media reference is not valid"))?;
        let path = ["message", &media.message_id, "download"];
        let query = [("phone", media.chat.as_str())];
        let stored: Stored = self.get(account, &path, &query, self.limits.slow).await?;
        if stored.file_size > MEDIA_LIMIT {
            return Err(ExecuteError::Invalid(MEDIA_TOO_LARGE));
        }
        let (mime_type, data) = self.stored_file(account, &stored.file_path).await?;
        Ok(Outcome::DownloadMedia(v1::download_media::Result {
            mime_type,
            data: data.into(),
        }))
    }

    // The answer also has a full URL, whose host is whatever GOWA believes its own address to be.
    async fn stored_file(
        &self,
        account: &Account,
        file_path: &str,
    ) -> Result<(String, Bytes), ProviderError> {
        let path: Vec<&str> = file_path.split('/').collect();
        if path[0] != "statics" || path.iter().any(|part| ["", ".", ".."].contains(part)) {
            return Err(ProviderError::InvalidResponse);
        }
        let request = self.client.get(endpoint(account, &path)?);
        let response = self.send(account, request, self.limits.slow).await?;
        let mime_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let data = http::read(response, self.limits.answer_bytes).await?;
        Ok((mime_type, data))
    }
}

impl From<Participant> for Member {
    fn from(participant: Participant) -> Self {
        let phone = phone_id(&participant.phone_number);
        let pair = [&participant.lid, &participant.jid]
            .into_iter()
            .find_map(|lid| LidPhone::new(lid, &phone));
        Self {
            id: ChatId(participant.jid),
            pair,
        }
    }
}

impl From<Participant> for provider::Participant {
    fn from(participant: Participant) -> Self {
        Self {
            admin: participant.is_admin,
            super_admin: participant.is_super_admin,
            member: participant.into(),
        }
    }
}

fn phone_id(number: &str) -> String {
    format!("{number}@s.whatsapp.net")
}

fn media_form(command: &v1::SendMedia) -> Result<(&'static str, Form), ExecuteError> {
    let kind = MediaKind::try_from(command.kind).unwrap_or_default();
    let (route, option) = match kind {
        MediaKind::Image => ("image", Some(("compress", false))),
        MediaKind::Video => ("video", Some(("gif_playback", command.gif))),
        MediaKind::Audio => ("audio", Some(("ptt", false))),
        MediaKind::VoiceNote => ("audio", Some(("ptt", true))),
        MediaKind::Document => ("file", None),
        MediaKind::Sticker => ("sticker", None),
        MediaKind::Unspecified => {
            return Err(ExecuteError::Invalid("a media kind is required"));
        }
    };
    let essence = mime_essence(&command.mime_type);
    let file = Part::bytes(command.data.clone())
        .file_name(file_name(command, essence))
        .mime_str(essence)
        .map_err(|_| ExecuteError::Invalid("the mime type is not valid"))?;
    let mut form = Form::new()
        .text("phone", chat_id(&command.chat).to_owned())
        .part(route, file);
    if let Some((name, value)) = option {
        form = form.text(name, value.to_string());
    }
    if !command.caption.is_empty() {
        form = form.text("caption", command.caption.clone());
    }
    if !command.quoted_message_id.is_empty() {
        form = form.text("reply_message_id", command.quoted_message_id.clone());
    }
    for mention in &command.mentions {
        form = form.text("mentions", mention.clone());
    }
    Ok((route, form))
}

// GOWA reads the type of an audio from the extension of its file name.
fn file_name(command: &v1::SendMedia, essence: &str) -> String {
    const AUDIO_EXTENSIONS: [(&str, &str); 2] = [("mpeg", "mp3"), ("mp4", "m4a")];
    if !command.file_name.is_empty() {
        return command.file_name.clone();
    }
    let (top, sub) = essence.split_once('/').unwrap_or_default();
    let extension = AUDIO_EXTENSIONS
        .iter()
        .find(|(name, _)| top == "audio" && *name == sub)
        .map_or(sub, |(_, extension)| extension);
    format!("{top}.{extension}")
}
