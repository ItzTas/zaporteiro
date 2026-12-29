use std::collections::HashMap;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jiff::Timestamp;
use reqwest::Url;
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Map, Value, json};

use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::contract::v1::{self, MediaKind, ParticipantAction, PresenceState};
use crate::identity::{LidPhone, without_device};
use crate::model::{Account, ChatId, ChatKind, mime_essence};
use crate::provider::wuzapi::media_ref::{MediaRef, download_route};
use crate::provider::wuzapi::{MEDIA_LIMIT, MEDIA_TOO_LARGE, WuzApi, endpoint};
use crate::provider::{ExecuteError, Member, ProviderError};
use crate::timestamp::to_proto;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Sent {
    id: String,
    timestamp: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PollSent {
    id: String,
}

#[derive(Deserialize)]
struct Group {
    #[serde(rename = "JID")]
    jid: String,
    #[serde(rename = "Name", default)]
    name: String,
    #[serde(rename = "Topic", default)]
    topic: String,
    #[serde(rename = "Participants")]
    participants: Option<Vec<Participant>>,
}

#[derive(Deserialize)]
struct Participant {
    #[serde(rename = "JID")]
    jid: String,
    #[serde(rename = "PhoneNumber", default)]
    phone_number: String,
    #[serde(rename = "LID", default)]
    lid: String,
    #[serde(rename = "IsAdmin", default)]
    is_admin: bool,
    #[serde(rename = "IsSuperAdmin", default)]
    is_super_admin: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Groups {
    groups: Option<Vec<Group>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Users {
    users: HashMap<String, User>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct User {
    #[serde(default)]
    status: String,
}

#[derive(Deserialize)]
struct Avatar {
    url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Download {
    mimetype: String,
    data: String,
}

impl WuzApi {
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

    async fn get<T: DeserializeOwned>(
        &self,
        account: &Account,
        url: Url,
    ) -> Result<T, ProviderError> {
        self.call(account, self.client.get(url), self.limits.command)
            .await
    }

    async fn send_text(
        &self,
        account: &Account,
        command: &v1::SendText,
    ) -> Result<Outcome, ExecuteError> {
        let mut body = json!({"Phone": chat_id(&command.chat), "Body": command.text});
        add_context_info(
            &mut body,
            &command.quoted_message_id,
            &command.quoted_sender_id,
            &command.mentions,
        );
        let sent: Sent = self
            .post(
                account,
                &["chat", "send", "text"],
                body,
                self.limits.command,
            )
            .await?;
        Ok(Outcome::SendText(v1::send_text::Result {
            timestamp: Some(sent_at(sent.timestamp)?),
            message_id: sent.id,
        }))
    }

    async fn send_media(
        &self,
        account: &Account,
        command: &v1::SendMedia,
    ) -> Result<Outcome, ExecuteError> {
        let (route, body) = media_request(command)?;
        let sent: Sent = self
            .post(account, &["chat", "send", route], body, self.limits.slow)
            .await?;
        Ok(Outcome::SendMedia(v1::send_media::Result {
            timestamp: Some(sent_at(sent.timestamp)?),
            message_id: sent.id,
        }))
    }

    async fn send_reaction(
        &self,
        account: &Account,
        command: &v1::SendReaction,
    ) -> Result<Outcome, ExecuteError> {
        let emoji = match command.emoji.as_str() {
            "" => "remove",
            emoji => emoji,
        };
        let target = &command.target_message_id;
        let mut body = json!({"Phone": chat_id(&command.chat), "Id": target, "Body": emoji});
        if command.target_from_me {
            body["Id"] = format!("me:{target}").into();
        }
        if names_author(chat_id(&command.chat), command.target_from_me) {
            body["Participant"] = command.target_sender_id.as_str().into();
        }
        self.post::<IgnoredAny>(account, &["chat", "react"], body, self.limits.command)
            .await?;
        Ok(Outcome::SendReaction(v1::send_reaction::Result {}))
    }

    async fn send_poll(
        &self,
        account: &Account,
        command: &v1::SendPoll,
    ) -> Result<Outcome, ExecuteError> {
        let body = json!({
            "group": chat_id(&command.chat),
            "header": command.question,
            "options": command.options,
            "selectableCount": command.max_answers
        });
        let path = ["chat", "send", "poll"];
        let sent: PollSent = self.post(account, &path, body, self.limits.command).await?;
        Ok(Outcome::SendPoll(v1::send_poll::Result {
            message_id: sent.id,
        }))
    }

    async fn edit_message(
        &self,
        account: &Account,
        command: &v1::EditMessage,
    ) -> Result<Outcome, ExecuteError> {
        let mut body = json!({
            "Phone": chat_id(&command.chat),
            "Id": command.target_message_id,
            "Body": command.text
        });
        add_context_info(&mut body, "", "", &command.mentions);
        let path = ["chat", "send", "edit"];
        self.post::<IgnoredAny>(account, &path, body, self.limits.command)
            .await?;
        Ok(Outcome::EditMessage(v1::edit_message::Result {}))
    }

    async fn delete_message(
        &self,
        account: &Account,
        command: &v1::DeleteMessage,
    ) -> Result<Outcome, ExecuteError> {
        let mut body = json!({
            "Phone": chat_id(&command.chat),
            "Id": command.target_message_id
        });
        if !command.target_from_me {
            body["SenderJID"] = command.target_sender_id.as_str().into();
        }
        self.post::<IgnoredAny>(account, &["chat", "delete"], body, self.limits.command)
            .await?;
        Ok(Outcome::DeleteMessage(v1::delete_message::Result {}))
    }

    async fn pin_message(
        &self,
        account: &Account,
        command: &v1::PinMessage,
    ) -> Result<Outcome, ExecuteError> {
        let chat = chat_id(&command.chat);
        let mut key = json!({
            "remoteJID": chat,
            "fromMe": command.target_from_me,
            "ID": command.target_message_id
        });
        if names_author(chat, command.target_from_me) {
            key["participant"] = command.target_sender_id.as_str().into();
        }
        let mut message = json!({"pinInChatMessage": {
            "key": key,
            "type": "UNPIN_FOR_ALL",
            "senderTimestampMS": Timestamp::now().as_millisecond()
        }});
        if command.seconds > 0 {
            message["pinInChatMessage"]["type"] = "PIN_FOR_ALL".into();
            message["messageContextInfo"] = json!({"messageAddOnDurationInSecs": command.seconds});
        }
        let body = json!({"Phone": chat, "Message": message});
        let path = ["chat", "send", "raw"];
        self.post::<IgnoredAny>(account, &path, body, self.limits.command)
            .await?;
        Ok(Outcome::PinMessage(v1::pin_message::Result {}))
    }

    async fn set_presence(
        &self,
        account: &Account,
        command: &v1::SetPresence,
    ) -> Result<Outcome, ExecuteError> {
        let (state, media) = match PresenceState::try_from(command.state) {
            Ok(PresenceState::Composing) => ("composing", ""),
            Ok(PresenceState::Recording) => ("composing", "audio"),
            Ok(PresenceState::Paused) => ("paused", ""),
            _ => return Err(ExecuteError::Invalid("the presence state is not supported")),
        };
        let body = json!({"Phone": chat_id(&command.chat), "State": state, "Media": media});
        self.post::<IgnoredAny>(account, &["chat", "presence"], body, self.limits.command)
            .await?;
        Ok(Outcome::SetPresence(v1::set_presence::Result {}))
    }

    async fn group_info(
        &self,
        account: &Account,
        command: &v1::GetGroupInfo,
    ) -> Result<Outcome, ExecuteError> {
        let group = self.group(account, chat_id(&command.chat)).await?;
        Ok(Outcome::GetGroupInfo(group.into()))
    }

    async fn group(&self, account: &Account, id: &str) -> Result<Group, ProviderError> {
        let mut url = endpoint(account, &["group", "info"])?;
        url.query_pairs_mut().append_pair("groupJID", id);
        self.get(account, url).await
    }

    pub(super) async fn members_of(
        &self,
        account: &Account,
        group: &ChatId,
    ) -> Result<Vec<Member>, ProviderError> {
        let group = self.group(account, &group.0).await?;
        let participants = group.participants.into_iter().flatten();
        Ok(participants.map(Member::from).collect())
    }

    async fn list_groups(&self, account: &Account) -> Result<Outcome, ExecuteError> {
        let url = endpoint(account, &["group", "list"])?;
        // WuzAPI's first list after a start stores the ids of every member, which can take over 10 s.
        let answer: Groups = self
            .call(account, self.client.get(url), self.limits.slow)
            .await?;
        Ok(Outcome::ListGroups(v1::list_groups::Result {
            groups: answer
                .groups
                .into_iter()
                .flatten()
                .map(Into::into)
                .collect(),
        }))
    }

    async fn update_participants(
        &self,
        account: &Account,
        command: &v1::UpdateParticipants,
    ) -> Result<Outcome, ExecuteError> {
        let action = match ParticipantAction::try_from(command.action) {
            Ok(ParticipantAction::Add) => "add",
            Ok(ParticipantAction::Remove) => "remove",
            Ok(ParticipantAction::Promote) => "promote",
            Ok(ParticipantAction::Demote) => "demote",
            _ => return Err(ExecuteError::Invalid("a participant action is required")),
        };
        let body = json!({
            "GroupJID": chat_id(&command.chat),
            "Phone": command.participant_ids,
            "Action": action
        });
        let path = ["group", "updateparticipants"];
        self.post::<IgnoredAny>(account, &path, body, self.limits.command)
            .await?;
        Ok(Outcome::UpdateParticipants(
            v1::update_participants::Result::default(),
        ))
    }

    async fn user_info(
        &self,
        account: &Account,
        command: &v1::GetUserInfo,
    ) -> Result<Outcome, ExecuteError> {
        let id = chat_id(&command.chat);
        let body = json!({"Phone": [id]});
        let answer: Users = self
            .post(account, &["user", "info"], body, self.limits.command)
            .await?;
        let user = answer
            .users
            .into_values()
            .next()
            .ok_or(ProviderError::InvalidResponse)?;
        Ok(Outcome::GetUserInfo(v1::get_user_info::Result {
            sender: Some(sender(id.to_owned())),
            status: user.status,
        }))
    }

    async fn avatar(
        &self,
        account: &Account,
        command: &v1::GetAvatar,
    ) -> Result<Outcome, ExecuteError> {
        let body = json!({"Phone": chat_id(&command.chat), "Preview": false});
        let avatar: Avatar = self
            .post(account, &["user", "avatar"], body, self.limits.command)
            .await?;
        Ok(Outcome::GetAvatar(v1::get_avatar::Result {
            url: avatar.url,
        }))
    }

    async fn download_media(
        &self,
        account: &Account,
        command: &v1::DownloadMedia,
    ) -> Result<Outcome, ExecuteError> {
        let reference = MediaRef::decode(&command.media_ref)
            .ok_or(ExecuteError::Invalid("the media reference is not valid"))?;
        if reference.body.file_length > MEDIA_LIMIT {
            return Err(ExecuteError::Invalid(MEDIA_TOO_LARGE));
        }
        let body =
            serde_json::to_value(&reference.body).expect("serializing strings and numbers works");
        let path = ["chat", download_route(reference.kind)];
        let download: Download = self.post(account, &path, body, self.limits.slow).await?;
        let data = data_url_bytes(&download.data).ok_or(ProviderError::InvalidResponse)?;
        Ok(Outcome::DownloadMedia(v1::download_media::Result {
            mime_type: download.mimetype,
            data,
        }))
    }
}

impl From<Participant> for Member {
    fn from(participant: Participant) -> Self {
        let Participant {
            jid,
            phone_number,
            lid,
            ..
        } = participant;
        Self {
            id: ChatId(without_device(&jid)),
            pair: LidPhone::new(&jid, &phone_number).or_else(|| LidPhone::new(&jid, &lid)),
        }
    }
}

impl From<Group> for v1::get_group_info::Result {
    fn from(group: Group) -> Self {
        let participants: Vec<(String, bool)> = group
            .participants
            .into_iter()
            .flatten()
            .map(|participant| {
                let id = match participant.phone_number.as_str() {
                    "" => &participant.jid,
                    phone => phone,
                };
                let admin = participant.is_admin || participant.is_super_admin;
                (without_device(id), admin)
            })
            .collect();
        let admin_ids = participants
            .iter()
            .filter(|(_, admin)| *admin)
            .map(|(id, _)| id.clone())
            .collect();
        Self {
            chat: Some(v1::Chat {
                id: group.jid,
                kind: v1::ChatKind::Group as i32,
            }),
            subject: group.name,
            description: group.topic,
            participants: participants.into_iter().map(|(id, _)| sender(id)).collect(),
            admin_ids,
        }
    }
}

fn sender(id: String) -> v1::Sender {
    v1::Sender {
        id,
        push_name: String::new(),
    }
}

fn chat_id(chat: &Option<v1::Chat>) -> &str {
    chat.as_ref().map_or("", |chat| &chat.id)
}

fn names_author(chat: &str, from_me: bool) -> bool {
    !from_me && ChatId(chat.to_owned()).kind() == ChatKind::Group
}

fn add_context_info(body: &mut Value, quoted_id: &str, quoted_sender: &str, mentions: &[String]) {
    let mut context = Map::new();
    if !quoted_id.is_empty() {
        context.insert("StanzaID".to_owned(), quoted_id.into());
        context.insert("Participant".to_owned(), quoted_sender.into());
    }
    if !mentions.is_empty() {
        context.insert("MentionedJID".to_owned(), mentions.into());
    }
    if !context.is_empty() {
        body["ContextInfo"] = context.into();
    }
}

fn media_request(command: &v1::SendMedia) -> Result<(&'static str, Value), ExecuteError> {
    let kind = MediaKind::try_from(command.kind).unwrap_or_default();
    let (route, field) = match kind {
        MediaKind::Image => ("image", "Image"),
        MediaKind::Video => ("video", "Video"),
        MediaKind::Audio | MediaKind::VoiceNote => ("audio", "Audio"),
        MediaKind::Document => ("document", "Document"),
        MediaKind::Sticker => ("sticker", "Sticker"),
        MediaKind::Unspecified => {
            return Err(ExecuteError::Invalid("a media kind is required"));
        }
    };
    let essence = mime_essence(&command.mime_type);
    let data_type = match kind {
        MediaKind::Document => "application/octet-stream",
        _ => essence,
    };
    let data = format!("data:{data_type};base64,{}", STANDARD.encode(&command.data));
    let mut body = json!({"Phone": chat_id(&command.chat), "MimeType": command.mime_type});
    body[field] = data.into();
    match kind {
        MediaKind::Image | MediaKind::Video => body["Caption"] = command.caption.as_str().into(),
        MediaKind::Document => {
            body["Caption"] = command.caption.as_str().into();
            body["FileName"] = command.file_name.as_str().into();
        }
        MediaKind::Audio => body["PTT"] = false.into(),
        MediaKind::VoiceNote => body["PTT"] = true.into(),
        MediaKind::Sticker => body["MimeType"] = essence.into(),
        MediaKind::Unspecified => {}
    }
    add_context_info(
        &mut body,
        &command.quoted_message_id,
        &command.quoted_sender_id,
        &command.mentions,
    );
    Ok((route, body))
}

fn sent_at(seconds: i64) -> Result<pbjson_types::Timestamp, ProviderError> {
    Timestamp::from_second(seconds)
        .map(to_proto)
        .map_err(|_| ProviderError::InvalidResponse)
}

fn data_url_bytes(url: &str) -> Option<Vec<u8>> {
    let (header, payload) = url.rsplit_once(',')?;
    if !header.starts_with("data:") || !header.ends_with(";base64") {
        return None;
    }
    STANDARD.decode(payload).ok()
}
