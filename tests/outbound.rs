#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/harness.rs"]
mod harness;
#[path = "support/held_provider.rs"]
mod held_provider;
#[path = "support/log_capture.rs"]
mod log_capture;
#[path = "support/raw_client.rs"]
mod raw_client;
#[path = "support/revocations.rs"]
mod revocations;

use std::future::{pending, ready};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};
use tower::ServiceExt;
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{Account, AccountId};
use zaporteiro::provider::Limits;
use zaporteiro::rules::ChatMatcher;

use fixtures::{
    GROUP, LID, OTHER_GROUP, OTHER_PHONE, PHONE, TOKEN, failing, refusing, success, wuzapi,
};
use harness::{Answer, BOUND, Harness, LIMITS, account, bot};
use held_provider::holding_answers;
use log_capture::{capture_logs, logged};
use raw_client::{Client, Server};

const API_LIMIT: usize = 64 * 1024 * 1024;
const COMMANDS: &str = "/v1/accounts/main/commands";

impl Harness {
    async fn start() -> Option<Self> {
        Self::answering(wuzapi).await
    }

    async fn granted() -> Option<Self> {
        let h = Self::start().await?;
        for chat in [GROUP, PHONE] {
            h.grant(chat).await;
        }
        h.reload().await;
        Some(h)
    }

    async fn call(
        &self,
        account: &str,
        authorization: Option<&str>,
        body: String,
    ) -> (StatusCode, String) {
        let mut request = Request::post(format!("/v1/accounts/{account}/commands"));
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        let request = request.body(Body::from(body)).unwrap();
        let response = timeout(BOUND, self.app.clone().oneshot(request))
            .await
            .expect("timed out: the command answer")
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    async fn send(&self, account: &str, command: Value) -> (StatusCode, Value) {
        let authorization = format!("Bearer {TOKEN}");
        let (status, body) = self
            .call(account, Some(&authorization), command.to_string())
            .await;
        (status, serde_json::from_str(&body).unwrap())
    }

    async fn succeeds(&self, command: Value) -> Value {
        let (status, body) = self.send("main", command).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn refused(&mut self, command: Value, status: StatusCode, code: &str) {
        let (actual, body) = self.send("main", command.clone()).await;
        assert_eq!(actual, status, "{command}: {body}");
        assert_eq!(body["code"], code, "{command}");
        self.saw_nothing();
    }

    async fn invalid(&mut self, command: Value) {
        self.refused(
            command,
            StatusCode::UNPROCESSABLE_ENTITY,
            "COMMAND_ERROR_CODE_INVALID",
        )
        .await;
    }

    async fn not_granted(&mut self, command: Value) {
        self.refused(
            command,
            StatusCode::FORBIDDEN,
            "COMMAND_ERROR_CODE_NOT_GRANTED",
        )
        .await;
    }
}

fn chat(id: &str) -> Value {
    json!({"id": id})
}

fn send_text(to: &str) -> Value {
    json!({"sendText": {"chat": chat(to), "text": "hello there"}})
}

const MEDIA_URL: &str = "https://mmg.whatsapp.net/v/t62/m?ccb=11-4&mms3=true";
const DIRECT_PATH: &str = "/v/t62/m?ccb=11-4";

fn media_ref(kind: &str) -> String {
    reference(kind, MEDIA_URL, DIRECT_PATH)
}

fn reference(kind: &str, url: &str, direct_path: &str) -> String {
    let reference = json!({
        "kind": kind,
        "body": {
            "Url": url,
            "DirectPath": direct_path,
            "MediaKey": "a2V5",
            "Mimetype": "image/png",
            "FileEncSHA256": "ZW5j",
            "FileSHA256": "c2hh",
            "FileLength": 5
        }
    });
    URL_SAFE_NO_PAD.encode(reference.to_string())
}

fn any_grant_commands() -> [Value; 4] {
    [
        json!({"listGroups": {}}),
        json!({"getUserInfo": {"chat": chat(OTHER_PHONE)}}),
        json!({"getAvatar": {"chat": chat(OTHER_GROUP)}}),
        json!({"downloadMedia": {"mediaRef": media_ref("image")}}),
    ]
}

#[tokio::test]
async fn missing_or_unknown_token_is_401() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let command = send_text(GROUP).to_string();
    let cases = [
        ("main", None, command.clone()),
        ("main", Some("Bearer unknown-token"), command.clone()),
        ("main", Some("Bearer "), command.clone()),
        ("main", Some("alpha-token"), command.clone()),
        ("main", Some("Basic alpha-token"), command.clone()),
        ("nowhere", None, command),
        ("main", None, "not json".to_owned()),
    ];
    let mut answers = Vec::new();

    for (account, authorization, body) in cases {
        answers.push(h.call(account, authorization, body).await);
    }

    for (status, body) in &answers {
        assert_eq!(*status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, &answers[0].1);
    }
    let error: Value = serde_json::from_str(&answers[0].1).unwrap();
    assert_eq!(error["code"], "COMMAND_ERROR_CODE_UNAUTHENTICATED");
    h.saw_nothing();
}

#[tokio::test]
async fn disabled_bot_is_401() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    h.store.upsert_bot(&bot("alpha", false)).await.unwrap();
    h.reload().await;

    h.refused(
        send_text(GROUP),
        StatusCode::UNAUTHORIZED,
        "COMMAND_ERROR_CODE_UNAUTHENTICATED",
    )
    .await;
}

#[tokio::test]
async fn unknown_or_disabled_account_is_404() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let off = Account {
        enabled: false,
        ..account("off", h.store.accounts().await.unwrap()[0].base_url.clone())
    };
    h.store.upsert_account(&off).await.unwrap();
    h.reload().await;

    for id in ["off", "nowhere"] {
        let (status, body) = h.send(id, send_text(GROUP)).await;

        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(body["code"], "COMMAND_ERROR_CODE_UNKNOWN_ACCOUNT");
    }
    h.saw_nothing();
}

#[tokio::test]
async fn unknown_account_is_404_before_its_body_is_read() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    let (status, body) = h
        .call("nowhere", Some("Bearer alpha-token"), "not json".to_owned())
        .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.contains("COMMAND_ERROR_CODE_UNKNOWN_ACCOUNT"));
    h.saw_nothing();
}

#[tokio::test]
async fn body_over_the_limit_is_413_for_a_bot_and_401_without_a_token() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let body = "x".repeat(64 * 1024 * 1024 + 1);

    let (without_token, _) = h.call("main", None, body.clone()).await;
    let (with_token, answer) = h.call("main", Some("Bearer alpha-token"), body).await;

    assert_eq!(without_token, StatusCode::UNAUTHORIZED);
    assert_eq!(with_token, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(answer.len() < 200);
    h.saw_nothing();
}

#[tokio::test]
async fn media_of_several_megabytes_is_accepted() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let data = "AAAA".repeat(1024 * 1024);

    h.succeeds(json!({"sendMedia": {
        "chat": chat(GROUP),
        "kind": "MEDIA_KIND_IMAGE",
        "mimeType": "image/png",
        "data": data
    }}))
    .await;

    let sent = h.posted("/chat/send/image");
    assert_eq!(sent["Image"], format!("data:image/png;base64,{data}"));
}

#[tokio::test]
async fn send_text_to_granted_group_reaches_wuzapi() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    let answer = h.succeeds(send_text(GROUP)).await;

    assert_eq!(
        answer,
        json!({"sendText": {"messageId": "3EB0SENT", "timestamp": "2023-11-14T22:13:20+00:00"}})
    );
    assert_eq!(
        h.posted("/chat/send/text"),
        json!({"Phone": GROUP, "Body": "hello there"})
    );
}

#[tokio::test]
async fn send_text_carries_the_quote_and_the_mentions() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    h.succeeds(json!({"sendText": {
        "chat": chat(GROUP),
        "text": "hello",
        "quotedMessageId": "3EB0QUOTED",
        "quotedSenderId": LID,
        "mentions": [PHONE, LID]
    }}))
    .await;

    assert_eq!(
        h.posted("/chat/send/text"),
        json!({
            "Phone": GROUP,
            "Body": "hello",
            "ContextInfo": {
                "StanzaID": "3EB0QUOTED",
                "Participant": LID,
                "MentionedJID": [PHONE, LID]
            }
        })
    );
}

#[tokio::test]
async fn send_text_to_ungranted_chat_is_not_granted() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    for to in [OTHER_GROUP, OTHER_PHONE, "900000000000000000@newsletter"] {
        h.not_granted(send_text(to)).await;
    }
}

#[tokio::test]
async fn every_command_on_a_chat_needs_a_grant_for_it() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let commands = [
        json!({"sendMedia": {
            "chat": chat(OTHER_GROUP),
            "kind": "MEDIA_KIND_IMAGE",
            "mimeType": "image/png",
            "data": "aGVsbG8="
        }}),
        json!({"sendReaction": {
            "chat": chat(OTHER_GROUP),
            "targetMessageId": "3EB0",
            "targetFromMe": true,
            "emoji": "+1"
        }}),
        json!({"sendPoll": {
            "chat": chat(OTHER_GROUP),
            "question": "Pizza?",
            "options": ["yes", "no"]
        }}),
        json!({"editMessage": {
            "chat": chat(OTHER_GROUP),
            "targetMessageId": "3EB0",
            "text": "hello"
        }}),
        json!({"deleteMessage": {
            "chat": chat(OTHER_GROUP),
            "targetMessageId": "3EB0",
            "targetFromMe": true
        }}),
        json!({"pinMessage": {
            "chat": chat(OTHER_GROUP),
            "targetMessageId": "3EB0",
            "targetFromMe": true
        }}),
        json!({"setPresence": {"chat": chat(OTHER_GROUP), "state": "PRESENCE_STATE_COMPOSING"}}),
        json!({"getGroupInfo": {"chat": chat(OTHER_GROUP)}}),
        json!({"updateParticipants": {
            "chat": chat(OTHER_GROUP),
            "action": "PARTICIPANT_ACTION_ADD",
            "participantIds": [PHONE]
        }}),
    ];

    for command in commands {
        h.not_granted(command).await;
    }
}

#[tokio::test]
async fn account_wide_commands_need_a_grant_on_the_account() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    h.reload().await;

    for command in any_grant_commands() {
        h.not_granted(command).await;
    }
}

#[tokio::test]
async fn grant_by_phone_covers_the_lid_and_back() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    let account = AccountId("main".to_owned());
    let other_lid = "100000000000001@lid";
    for (lid, phone) in [(LID, PHONE), (other_lid, OTHER_PHONE)] {
        let pair = LidPhone::new(lid, phone).unwrap();
        h.store.save_lid_phone(&account, &pair).await.unwrap();
    }
    h.grant(PHONE).await;
    h.grant(other_lid).await;
    h.reload().await;

    for to in [LID, OTHER_PHONE] {
        h.succeeds(send_text(to)).await;
        assert_eq!(h.posted("/chat/send/text")["Phone"], to);
    }
}

#[tokio::test]
async fn chat_id_that_wuzapi_would_rewrite_is_invalid() {
    let Some(mut h) = Harness::start().await else {
        return;
    };
    for matcher in [ChatMatcher::AllGroups, ChatMatcher::AllDirect] {
        h.grant_matching(matcher).await;
    }
    h.reload().await;
    for id in [
        "+5500000000000@s.whatsapp.net",
        "5500000000000",
        "",
        "5500000000000:3@s.whatsapp.net",
        "5500000000000 @s.whatsapp.net",
        "5500000000000@c.us",
        "status@broadcast",
    ] {
        h.invalid(send_text(id)).await;
    }
    for id in ["5500000000000", GROUP, "900000000000000000@newsletter"] {
        for command in [
            json!({"sendText": {"chat": chat(GROUP), "text": "a", "mentions": [id]}}),
            json!({"sendText": {
                "chat": chat(GROUP),
                "text": "a",
                "quotedMessageId": "3EB0",
                "quotedSenderId": id
            }}),
            json!({"sendReaction": {
                "chat": chat(GROUP),
                "targetMessageId": "3EB0",
                "targetSenderId": id,
                "emoji": "+1"
            }}),
            json!({"updateParticipants": {
                "chat": chat(GROUP),
                "action": "PARTICIPANT_ACTION_ADD",
                "participantIds": [PHONE, id]
            }}),
            json!({"getUserInfo": {"chat": chat(id)}}),
        ] {
            h.invalid(command).await;
        }
    }
    h.invalid(json!({"getAvatar": {"chat": chat("5500000000000")}}))
        .await;
}

#[tokio::test]
async fn incomplete_commands_are_invalid() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let media = |kind: &str, mime_type: &str, data: &str, file_name: &str| {
        json!({"sendMedia": {
            "chat": chat(GROUP),
            "kind": kind,
            "mimeType": mime_type,
            "data": data,
            "fileName": file_name
        }})
    };
    let poll = |question: &str, options: &[&str], max_answers: u32| {
        json!({"sendPoll": {
            "chat": chat(GROUP),
            "question": question,
            "options": options,
            "maxAnswers": max_answers
        }})
    };
    let commands = [
        json!({}),
        json!({"sendText": {"text": "a"}}),
        json!({"sendText": {"chat": chat(GROUP), "text": ""}}),
        json!({"sendText": {"chat": chat(GROUP), "text": "a", "quotedMessageId": "3EB0"}}),
        json!({"sendText": {"chat": chat(GROUP), "text": "a", "quotedSenderId": PHONE}}),
        media("MEDIA_KIND_UNSPECIFIED", "image/png", "aGk=", ""),
        media("MEDIA_KIND_IMAGE", "image/png", "", ""),
        media("MEDIA_KIND_IMAGE", "", "aGk=", ""),
        media("MEDIA_KIND_IMAGE", "image", "aGk=", ""),
        media("MEDIA_KIND_IMAGE", "image/png,x", "aGk=", ""),
        media("MEDIA_KIND_IMAGE", "video/mp4", "aGk=", ""),
        media("MEDIA_KIND_VIDEO", "image/png", "aGk=", ""),
        media("MEDIA_KIND_AUDIO", "video/mp4", "aGk=", ""),
        media("MEDIA_KIND_VOICE_NOTE", "text/plain", "aGk=", ""),
        media("MEDIA_KIND_STICKER", "application/pdf", "aGk=", ""),
        media("MEDIA_KIND_DOCUMENT", "application/pdf", "aGk=", ""),
        json!({"sendReaction": {"chat": chat(PHONE), "emoji": "+1"}}),
        json!({"sendReaction": {"chat": chat(GROUP), "targetMessageId": "3EB0", "emoji": "+1"}}),
        poll("", &["yes", "no"], 1),
        poll("Pizza?", &["yes"], 1),
        poll("Pizza?", &["yes", ""], 1),
        poll("Pizza?", &["yes", "yes"], 1),
        poll("Pizza?", &["yes", "no"], 3),
        json!({"editMessage": {"chat": chat(GROUP), "text": "a"}}),
        json!({"editMessage": {"chat": chat(GROUP), "targetMessageId": "3EB0"}}),
        json!({"deleteMessage": {"chat": chat(GROUP), "targetFromMe": true}}),
        json!({"deleteMessage": {"chat": chat(GROUP), "targetMessageId": "3EB0"}}),
        json!({"deleteMessage": {
            "chat": chat(PHONE),
            "targetMessageId": "3EB0",
            "targetSenderId": PHONE
        }}),
        json!({"pinMessage": {"chat": chat(GROUP), "targetFromMe": true, "seconds": 86400}}),
        json!({"pinMessage": {"chat": chat(GROUP), "targetMessageId": "3EB0", "seconds": 86400}}),
        json!({"pinMessage": {
            "chat": chat(GROUP),
            "targetMessageId": "3EB0",
            "targetFromMe": true,
            "seconds": 3600
        }}),
        json!({"setPresence": {"chat": chat(GROUP)}}),
        json!({"setPresence": {"chat": chat(GROUP), "state": "PRESENCE_STATE_AVAILABLE"}}),
        json!({"setPresence": {"chat": chat(GROUP), "state": "PRESENCE_STATE_UNAVAILABLE"}}),
        json!({"setPresence": {"chat": chat(GROUP), "state": 99}}),
        json!({"getGroupInfo": {"chat": chat(PHONE)}}),
        json!({"updateParticipants": {"chat": chat(GROUP), "participantIds": [PHONE]}}),
        json!({"updateParticipants": {
            "chat": chat(GROUP),
            "action": "PARTICIPANT_ACTION_ADD"
        }}),
        json!({"downloadMedia": {}}),
        json!({"downloadMedia": {"mediaRef": "not base64"}}),
        json!({"downloadMedia": {"mediaRef": URL_SAFE_NO_PAD.encode("{}")}}),
        json!({"sendText": {"chat": chat(GROUP), "text": "a"}, "unknownField": true}),
    ];

    for command in commands {
        h.invalid(command).await;
    }
}

#[tokio::test]
async fn a_field_the_media_kind_does_not_have_is_invalid() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let cases = [
        ("MEDIA_KIND_AUDIO", "audio/mpeg", "caption"),
        ("MEDIA_KIND_VOICE_NOTE", "audio/ogg", "caption"),
        ("MEDIA_KIND_STICKER", "image/webp", "caption"),
        ("MEDIA_KIND_IMAGE", "image/png", "fileName"),
        ("MEDIA_KIND_VIDEO", "video/mp4", "fileName"),
        ("MEDIA_KIND_AUDIO", "audio/mpeg", "fileName"),
        ("MEDIA_KIND_VOICE_NOTE", "audio/ogg", "fileName"),
        ("MEDIA_KIND_STICKER", "image/webp", "fileName"),
        ("MEDIA_KIND_STICKER", "image/webp", "mentions"),
        ("MEDIA_KIND_IMAGE", "image/gif", "gif"),
    ];
    let values = json!({
        "caption": "extra",
        "fileName": "extra",
        "mentions": [PHONE],
        "gif": true
    });

    for (kind, mime_type, field) in cases {
        let mut media = json!({
            "chat": chat(GROUP),
            "kind": kind,
            "mimeType": mime_type,
            "data": "aGVsbG8="
        });
        media[field] = values[field].clone();

        h.invalid(json!({"sendMedia": media})).await;
    }
}

#[tokio::test]
async fn reaction_markers_of_wuzapi_are_invalid() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    for (target, emoji) in [("me:3EB0", "+1"), ("3EB0", "remove")] {
        h.invalid(json!({"sendReaction": {
            "chat": chat(PHONE),
            "targetMessageId": target,
            "emoji": emoji
        }}))
        .await;
    }
}

#[tokio::test]
async fn account_id_in_the_body_must_match_the_path() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let named = |account: &str| {
        let mut command = send_text(GROUP);
        command["accountId"] = account.into();
        command
    };

    h.invalid(named("other")).await;
    h.succeeds(named("main")).await;

    h.posted("/chat/send/text");
}

#[tokio::test]
async fn send_media_maps_each_kind() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let cases = [
        (
            "MEDIA_KIND_IMAGE",
            "image/png",
            "/chat/send/image",
            json!({
                "Phone": GROUP,
                "Image": "data:image/png;base64,aGVsbG8=",
                "MimeType": "image/png",
                "Caption": "look"
            }),
        ),
        (
            "MEDIA_KIND_VIDEO",
            "video/mp4",
            "/chat/send/video",
            json!({
                "Phone": GROUP,
                "Video": "data:video/mp4;base64,aGVsbG8=",
                "MimeType": "video/mp4",
                "Caption": "look"
            }),
        ),
        (
            "MEDIA_KIND_AUDIO",
            "audio/mpeg",
            "/chat/send/audio",
            json!({
                "Phone": GROUP,
                "Audio": "data:audio/mpeg;base64,aGVsbG8=",
                "MimeType": "audio/mpeg",
                "PTT": false
            }),
        ),
        (
            "MEDIA_KIND_VOICE_NOTE",
            "audio/ogg; codecs=opus",
            "/chat/send/audio",
            json!({
                "Phone": GROUP,
                "Audio": "data:audio/ogg;base64,aGVsbG8=",
                "MimeType": "audio/ogg; codecs=opus",
                "PTT": true
            }),
        ),
        (
            "MEDIA_KIND_DOCUMENT",
            "application/pdf",
            "/chat/send/document",
            json!({
                "Phone": GROUP,
                "Document": "data:application/octet-stream;base64,aGVsbG8=",
                "MimeType": "application/pdf",
                "FileName": "report.pdf",
                "Caption": "look"
            }),
        ),
        (
            "MEDIA_KIND_STICKER",
            "image/webp",
            "/chat/send/sticker",
            json!({
                "Phone": GROUP,
                "Sticker": "data:image/webp;base64,aGVsbG8=",
                "MimeType": "image/webp"
            }),
        ),
    ];

    for (kind, mime_type, path, expected) in cases {
        let mut media = json!({
            "chat": chat(GROUP),
            "kind": kind,
            "mimeType": mime_type,
            "data": "aGVsbG8="
        });
        for (field, sent_as) in [("caption", "Caption"), ("fileName", "FileName")] {
            if let Some(value) = expected.get(sent_as) {
                media[field] = value.clone();
            }
        }

        let answer = h.succeeds(json!({"sendMedia": media})).await;

        assert_eq!(answer["sendMedia"]["messageId"], "3EB0SENT", "{kind}");
        assert_eq!(h.posted(path), expected, "{kind}");
    }
}

#[tokio::test]
async fn send_media_carries_the_quote_and_the_mentions() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    h.succeeds(json!({"sendMedia": {
        "chat": chat(PHONE),
        "kind": "MEDIA_KIND_IMAGE",
        "mimeType": "image/png",
        "data": "aGVsbG8=",
        "quotedMessageId": "3EB0QUOTED",
        "quotedSenderId": PHONE,
        "mentions": [LID]
    }}))
    .await;

    assert_eq!(
        h.posted("/chat/send/image")["ContextInfo"],
        json!({"StanzaID": "3EB0QUOTED", "Participant": PHONE, "MentionedJID": [LID]})
    );
}

#[tokio::test]
async fn a_video_wuzapi_cannot_send_as_a_gif_is_unsupported() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    h.refused(
        json!({"sendMedia": {
            "chat": chat(GROUP),
            "kind": "MEDIA_KIND_VIDEO",
            "mimeType": "video/mp4",
            "data": "aGVsbG8=",
            "gif": true
        }}),
        StatusCode::UNPROCESSABLE_ENTITY,
        "COMMAND_ERROR_CODE_UNSUPPORTED_BY_PROVIDER",
    )
    .await;
}

#[tokio::test]
async fn send_reaction_names_the_author_of_the_target() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let cases = [
        (
            json!({
                "chat": chat(GROUP),
                "targetMessageId": "3EB0",
                "targetSenderId": LID,
                "emoji": "+1"
            }),
            json!({"Phone": GROUP, "Id": "3EB0", "Participant": LID, "Body": "+1"}),
        ),
        (
            json!({
                "chat": chat(GROUP),
                "targetMessageId": "3EB0",
                "targetSenderId": LID,
                "targetFromMe": true,
                "emoji": "+1"
            }),
            json!({"Phone": GROUP, "Id": "me:3EB0", "Body": "+1"}),
        ),
        (
            json!({
                "chat": chat(PHONE),
                "targetMessageId": "3EB0",
                "targetSenderId": PHONE,
                "emoji": "+1"
            }),
            json!({"Phone": PHONE, "Id": "3EB0", "Body": "+1"}),
        ),
        (
            json!({"chat": chat(PHONE), "targetMessageId": "3EB0"}),
            json!({"Phone": PHONE, "Id": "3EB0", "Body": "remove"}),
        ),
    ];

    for (reaction, expected) in cases {
        let answer = h.succeeds(json!({"sendReaction": reaction})).await;

        assert_eq!(answer, json!({"sendReaction": {}}));
        assert_eq!(h.posted("/chat/react"), expected);
    }
}

#[tokio::test]
async fn send_poll_carries_the_options_and_how_many_a_person_may_pick() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    for max_answers in [0, 1, 2] {
        let answer = h
            .succeeds(json!({"sendPoll": {
                "chat": chat(GROUP),
                "question": "Pizza?",
                "options": ["yes", "no"],
                "maxAnswers": max_answers
            }}))
            .await;

        assert_eq!(answer, json!({"sendPoll": {"messageId": "3EB0SENT"}}));
        assert_eq!(
            h.posted("/chat/send/poll"),
            json!({
                "group": GROUP,
                "header": "Pizza?",
                "options": ["yes", "no"],
                "selectableCount": max_answers
            })
        );
    }
}

#[tokio::test]
async fn edit_message_replaces_the_text_and_the_mentions() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    let answer = h
        .succeeds(json!({"editMessage": {
            "chat": chat(GROUP),
            "targetMessageId": "3EB0",
            "text": "hello",
            "mentions": [LID]
        }}))
        .await;

    assert_eq!(answer, json!({"editMessage": {}}));
    assert_eq!(
        h.posted("/chat/send/edit"),
        json!({
            "Phone": GROUP,
            "Id": "3EB0",
            "Body": "hello",
            "ContextInfo": {"MentionedJID": [LID]}
        })
    );
}

#[tokio::test]
async fn delete_message_names_the_author_unless_it_is_the_account() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let cases = [
        (
            json!({"chat": chat(GROUP), "targetMessageId": "3EB0", "targetSenderId": LID}),
            json!({"Phone": GROUP, "Id": "3EB0", "SenderJID": LID}),
        ),
        (
            json!({"chat": chat(GROUP), "targetMessageId": "3EB0", "targetFromMe": true}),
            json!({"Phone": GROUP, "Id": "3EB0"}),
        ),
        (
            json!({"chat": chat(PHONE), "targetMessageId": "3EB0", "targetFromMe": true}),
            json!({"Phone": PHONE, "Id": "3EB0"}),
        ),
    ];

    for (deletion, expected) in cases {
        let answer = h.succeeds(json!({"deleteMessage": deletion})).await;

        assert_eq!(answer, json!({"deleteMessage": {}}));
        assert_eq!(h.posted("/chat/delete"), expected);
    }
}

#[tokio::test]
async fn pin_message_pins_for_a_time_and_unpins_without_one() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let cases = [
        (
            json!({
                "chat": chat(GROUP),
                "targetMessageId": "3EB0",
                "targetSenderId": LID,
                "seconds": 604800
            }),
            json!({
                "pinInChatMessage": {
                    "key": {"remoteJID": GROUP, "fromMe": false, "ID": "3EB0", "participant": LID},
                    "type": "PIN_FOR_ALL"
                },
                "messageContextInfo": {"messageAddOnDurationInSecs": 604800}
            }),
        ),
        (
            json!({"chat": chat(GROUP), "targetMessageId": "3EB0", "targetFromMe": true}),
            json!({"pinInChatMessage": {
                "key": {"remoteJID": GROUP, "fromMe": true, "ID": "3EB0"},
                "type": "UNPIN_FOR_ALL"
            }}),
        ),
        (
            json!({"chat": chat(PHONE), "targetMessageId": "3EB0", "targetSenderId": PHONE}),
            json!({"pinInChatMessage": {
                "key": {"remoteJID": PHONE, "fromMe": false, "ID": "3EB0"},
                "type": "UNPIN_FOR_ALL"
            }}),
        ),
    ];

    for (pin, expected) in cases {
        let answer = h.succeeds(json!({"pinMessage": &pin})).await;

        assert_eq!(answer, json!({"pinMessage": {}}));
        let mut sent = h.posted("/chat/send/raw");
        let sent_at = sent["Message"]["pinInChatMessage"]
            .as_object_mut()
            .unwrap()
            .remove("senderTimestampMS");
        assert!(sent_at.is_some_and(|at| at.as_i64().is_some_and(|at| at > 0)));
        assert_eq!(
            sent,
            json!({"Phone": pin["chat"]["id"], "Message": expected})
        );
    }
}

#[tokio::test]
async fn set_presence_maps_each_chat_state() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let cases = [
        ("PRESENCE_STATE_COMPOSING", "composing", ""),
        ("PRESENCE_STATE_RECORDING", "composing", "audio"),
        ("PRESENCE_STATE_PAUSED", "paused", ""),
    ];

    for (state, sent, media) in cases {
        let answer = h
            .succeeds(json!({"setPresence": {"chat": chat(GROUP), "state": state}}))
            .await;

        assert_eq!(answer, json!({"setPresence": {}}));
        assert_eq!(
            h.posted("/chat/presence"),
            json!({"Phone": GROUP, "State": sent, "Media": media}),
            "{state}"
        );
    }
}

#[tokio::test]
async fn get_group_info_reads_the_group() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    let answer = h
        .succeeds(json!({"getGroupInfo": {"chat": chat(GROUP)}}))
        .await;

    assert_eq!(answer, json!({"getGroupInfo": group_result(GROUP)}));
    let request = h.received(Method::GET, "/group/info");
    assert_eq!(
        request.uri().query(),
        Some("groupJID=120363000000000000%40g.us")
    );
}

#[tokio::test]
async fn list_groups_is_filtered_to_granted_chats() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    let answer = h.succeeds(json!({"listGroups": {}})).await;

    assert_eq!(
        answer,
        json!({"listGroups": {"groups": [group_result(GROUP)]}})
    );
    h.received(Method::GET, "/group/list");
}

#[tokio::test]
async fn list_groups_of_an_account_in_no_group_is_empty() {
    let Some(mut h) = Harness::answering(|_, _| success(json!({"Groups": null}))).await else {
        return;
    };
    h.grant(GROUP).await;
    h.reload().await;

    let answer = h.succeeds(json!({"listGroups": {}})).await;

    assert_eq!(answer, json!({"listGroups": {}}));
    h.received(Method::GET, "/group/list");
}

#[tokio::test]
async fn update_participants_maps_each_action() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let cases = [
        ("PARTICIPANT_ACTION_ADD", "add"),
        ("PARTICIPANT_ACTION_REMOVE", "remove"),
        ("PARTICIPANT_ACTION_PROMOTE", "promote"),
        ("PARTICIPANT_ACTION_DEMOTE", "demote"),
    ];

    for (action, sent) in cases {
        let answer = h
            .succeeds(json!({"updateParticipants": {
                "chat": chat(GROUP),
                "action": action,
                "participantIds": [PHONE, LID]
            }}))
            .await;

        assert_eq!(answer, json!({"updateParticipants": {}}));
        assert_eq!(
            h.posted("/group/updateparticipants"),
            json!({"GroupJID": GROUP, "Phone": [PHONE, LID], "Action": sent})
        );
    }
}

#[tokio::test]
async fn get_user_info_reads_the_status() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    let answer = h
        .succeeds(json!({"getUserInfo": {"chat": chat(PHONE)}}))
        .await;

    assert_eq!(
        answer,
        json!({"getUserInfo": {"sender": {"id": PHONE, "lid": LID}, "status": "Busy"}})
    );
    assert_eq!(h.posted("/user/info"), json!({"Phone": [PHONE]}));
}

#[tokio::test]
async fn get_avatar_returns_the_picture_url() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    let answer = h
        .succeeds(json!({"getAvatar": {"chat": chat(PHONE)}}))
        .await;

    assert_eq!(
        answer,
        json!({"getAvatar": {"url": "https://pps.invalid/a.jpg"}})
    );
    assert_eq!(
        h.posted("/user/avatar"),
        json!({"Phone": PHONE, "Preview": false})
    );
}

#[tokio::test]
async fn download_media_sends_the_reference_to_the_route_of_its_kind() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    for kind in ["image", "video", "audio", "document", "sticker"] {
        let answer = h
            .succeeds(json!({"downloadMedia": {"mediaRef": media_ref(kind)}}))
            .await;

        assert_eq!(
            answer,
            json!({"downloadMedia": {"mimeType": "image/png", "data": "aGVsbG8="}})
        );
        assert_eq!(
            h.posted(&format!("/chat/download{kind}")),
            json!({
                "Url": MEDIA_URL,
                "DirectPath": DIRECT_PATH,
                "MediaKey": "a2V5",
                "Mimetype": "image/png",
                "FileEncSHA256": "ZW5j",
                "FileSHA256": "c2hh",
                "FileLength": 5
            })
        );
    }
}

#[tokio::test]
async fn download_media_accepts_a_reference_without_a_url_or_from_a_whatsapp_host() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    for url in [
        "",
        "https://whatsapp.net/m",
        "https://a.whatsapp.net",
        "https://media.cdn.whatsapp.net/m",
    ] {
        let media_ref = reference("image", url, DIRECT_PATH);

        h.succeeds(json!({"downloadMedia": {"mediaRef": media_ref}}))
            .await;

        assert_eq!(h.posted("/chat/downloadimage")["Url"], url);
    }
}

#[tokio::test]
async fn forged_media_reference_is_invalid() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };
    let urls = [
        "https://whatsapp.net.example.com/x",
        "https://evilwhatsapp.net/x",
        "https://user@internal/x",
        "https://user@mmg.whatsapp.net/x",
        "https://:secret@mmg.whatsapp.net/x",
        "https://mmg.whatsapp.net:8443/x",
        "https://mmg.whatsapp.net:443/x",
        "https://internal\\@mmg.whatsapp.net/x",
        "http://mmg.whatsapp.net/x",
        "http://127.0.0.1/x",
        "//mmg.whatsapp.net/x",
        "file:///etc/hostname",
        "/x",
    ];
    let direct_paths = ["", "//host/x", "host/x", "@host/x", "https://host/x"];
    let forged = urls
        .map(|url| reference("image", url, DIRECT_PATH))
        .into_iter()
        .chain(direct_paths.map(|path| reference("image", MEDIA_URL, path)));

    for media_ref in forged {
        h.invalid(json!({"downloadMedia": {"mediaRef": media_ref}}))
            .await;
    }
}

fn group_result(id: &str) -> Value {
    json!({
        "chat": {"id": id, "kind": "CHAT_KIND_GROUP"},
        "subject": "Team",
        "description": "Plans",
        "participants": [
            {"id": PHONE, "lid": LID},
            {"id": "100000000000001@lid"},
            {"id": OTHER_PHONE}
        ],
        "adminIds": [PHONE, OTHER_PHONE],
        "superAdminIds": [OTHER_PHONE],
        "locked": true
    })
}

fn unreadable(path: &str, body: &str) -> (StatusCode, String) {
    (StatusCode::OK, failing(path, body).1)
}

#[tokio::test]
async fn provider_error_is_502_without_token_in_body() {
    capture_logs();
    let cases: [(Answer, &str, &str); 4] = [
        (failing, "PROVIDER_REFUSED", "status 500"),
        (refusing, "PROVIDER_REFUSED", "status 400"),
        (
            |_, _| (StatusCode::CONFLICT, "leaked".to_owned()),
            "PROVIDER_ERROR",
            "status 409",
        ),
        (unreadable, "PROVIDER_ERROR", "invalid response"),
    ];

    for (answer, code, class) in cases {
        let Some(mut h) = Harness::answering(answer).await else {
            return;
        };
        h.grant(PHONE).await;
        h.reload().await;

        let (status, body) = h.send("main", send_text(PHONE)).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            body,
            json!({
                "code": format!("COMMAND_ERROR_CODE_{code}"),
                "message": format!("the provider call failed: {class}")
            })
        );
        h.posted("/chat/send/text");
    }
    let logs = logged();
    let lines: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("command"))
        .collect();
    assert_eq!(lines.len(), 4, "{logs}");
    for line in lines {
        assert!(line.contains("WARN"), "{line}");
        for field in ["bot=alpha", "account=main", "command=\"send_text\""] {
            assert!(line.contains(field), "{line}");
        }
    }
    for secret in [
        "leaked",
        "provider-token",
        "alpha-token",
        "550000000000",
        "hello there",
        "127.0.0.1",
    ] {
        assert!(!logs.contains(secret), "{secret}: {logs}");
    }
}

#[tokio::test]
async fn wuzapi_that_never_answers_is_502_with_the_timeout_class() {
    let short = Duration::from_millis(500);
    let long = BOUND * 2;
    let media = json!({"sendMedia": {
        "chat": chat(GROUP),
        "kind": "MEDIA_KIND_IMAGE",
        "mimeType": "image/png",
        "data": "aGVsbG8="
    }});
    let cases = [
        (
            short,
            long,
            send_text(GROUP),
            Method::POST,
            "/chat/send/text",
        ),
        (long, short, media, Method::POST, "/chat/send/image"),
        (
            long,
            short,
            json!({"listGroups": {}}),
            Method::GET,
            "/group/list",
        ),
    ];

    for (command, slow, body, method, path) in cases {
        let limits = Limits {
            command,
            slow,
            ..LIMITS
        };
        let never = |_: &str, _: &str| pending();
        let Some(mut h) = Harness::serving(never, limits).await else {
            return;
        };
        h.grant(GROUP).await;
        h.reload().await;

        let (status, answer) = h.send("main", body).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
        assert_eq!(answer["message"], "the provider call failed: timeout");
        h.received(method, path);
    }
}

fn failing_presence(path: &str, body: &str) -> (StatusCode, String) {
    if path == "/api/chat/presence" {
        return failing(path, body);
    }
    wuzapi(path, body)
}

#[tokio::test]
async fn a_command_logs_one_line_without_ids_text_or_token() {
    capture_logs();
    let Some(h) = Harness::answering(failing_presence).await else {
        return;
    };
    h.grant(GROUP).await;
    h.reload().await;
    let presence = json!({"setPresence": {
        "chat": chat(GROUP),
        "state": "PRESENCE_STATE_COMPOSING"
    }});
    let cases = [
        (send_text(GROUP), "INFO", "send_text", "ok"),
        (
            send_text(OTHER_GROUP),
            "WARN",
            "send_text",
            "the bot is not granted to send there",
        ),
        (
            presence,
            "WARN",
            "set_presence",
            "the provider call failed: status 500",
        ),
    ];

    for (body, level, command, outcome) in cases {
        let before = logged().len();

        h.send("main", body).await;

        let logs = logged();
        let lines: Vec<&str> = logs[before..]
            .lines()
            .filter(|line| line.contains("command"))
            .collect();
        let [line] = lines[..] else {
            panic!("expected one line for {command}: {lines:?}");
        };
        assert!(line.contains(level), "{line}");
        for field in [
            "bot=alpha".to_owned(),
            "account=main".to_owned(),
            format!("command=\"{command}\""),
            outcome.to_owned(),
        ] {
            assert!(line.contains(&field), "{field}: {line}");
        }
        for secret in ["120363", "hello there", "alpha-token", "provider-token"] {
            assert!(!line.contains(secret), "{secret}: {line}");
        }
    }
}

async fn holding_provider() -> Option<(Harness, Server, Arc<Semaphore>)> {
    let (h, release) = holding_answers().await?;
    h.grant(GROUP).await;
    h.reload().await;
    let server = Server::start(h.app.clone()).await;
    tokio::time::pause();
    Some((h, server, release))
}

async fn command_client(server: Server, length: Option<usize>) -> Client {
    let authorization = format!("Bearer {TOKEN}");
    let headers = [("authorization", authorization.as_str())];
    server.post(COMMANDS, &headers, length).await
}

async fn command_waiting_for_its_body() -> Option<(Harness, Client)> {
    let h = Harness::granted().await?;
    let server = Server::start(h.app.clone()).await;
    let mut client = command_client(server, None).await;
    client.admitted().await;
    Some((h, client))
}

async fn refused_once_its_body_arrives(
    (mut h, mut client): (Harness, Client),
    status: u16,
    code: &str,
) {
    h.reload().await;

    client.finish(&send_text(GROUP).to_string()).await;

    let (actual, body) = client.answer().await;
    assert_eq!(actual, status, "{body}");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["code"], code);
    h.saw_nothing();
}

#[tokio::test]
async fn a_bot_disabled_while_its_command_arrives_is_401() {
    let Some((h, client)) = command_waiting_for_its_body().await else {
        return;
    };

    h.disable_bot().await;

    let code = "COMMAND_ERROR_CODE_UNAUTHENTICATED";
    refused_once_its_body_arrives((h, client), 401, code).await;
}

#[tokio::test]
async fn a_token_rotated_while_its_command_arrives_is_401() {
    let Some((h, client)) = command_waiting_for_its_body().await else {
        return;
    };

    h.rotate_token().await;

    let code = "COMMAND_ERROR_CODE_UNAUTHENTICATED";
    refused_once_its_body_arrives((h, client), 401, code).await;
}

#[tokio::test]
async fn a_grant_removed_while_its_command_arrives_is_403() {
    let Some((h, client)) = command_waiting_for_its_body().await else {
        return;
    };

    h.remove_grant(GROUP).await;

    let code = "COMMAND_ERROR_CODE_NOT_GRANTED";
    refused_once_its_body_arrives((h, client), 403, code).await;
}

#[tokio::test]
async fn an_account_disabled_while_its_command_arrives_is_404() {
    let Some((h, client)) = command_waiting_for_its_body().await else {
        return;
    };

    h.disable_account().await;

    let code = "COMMAND_ERROR_CODE_UNKNOWN_ACCOUNT";
    refused_once_its_body_arrives((h, client), 404, code).await;
}

#[tokio::test]
async fn a_command_logs_the_bot_when_it_is_refused_after_its_body() {
    capture_logs();
    let Some((h, client)) = command_waiting_for_its_body().await else {
        return;
    };

    h.disable_bot().await;
    let code = "COMMAND_ERROR_CODE_UNAUTHENTICATED";
    refused_once_its_body_arrives((h, client), 401, code).await;

    let logs = logged();
    let line = logs
        .lines()
        .find(|line| line.contains("command refused"))
        .unwrap_or_else(|| panic!("no refusal in {logs}"));
    assert!(line.contains("bot=alpha"), "{line}");
}

#[tokio::test]
async fn a_command_holds_the_length_of_its_body_until_the_provider_answers() {
    let Some((_h, server, release)) = holding_provider().await else {
        return;
    };
    let body = send_text(GROUP).to_string();
    let mut first = command_client(server, None).await;
    first.admitted().await;
    first.finish(&body).await;
    let mut second = command_client(server, Some(API_LIMIT - body.len() + 1)).await;
    second.waiting().await;

    release.add_permits(1);

    assert_eq!(first.answer().await.0, 200);
    second.admitted().await;
}

#[tokio::test]
async fn a_chunked_command_at_the_provider_leaves_the_rest_of_the_budget() {
    let Some((_h, server, release)) = holding_provider().await else {
        return;
    };
    let body = send_text(GROUP).to_string();
    let mut first = command_client(server, None).await;
    first.admitted().await;
    first.finish(&body).await;

    let mut second = command_client(server, Some(API_LIMIT - body.len())).await;

    second.admitted().await;
    release.add_permits(1);
    assert_eq!(first.answer().await.0, 200);
}

#[tokio::test]
async fn a_client_that_leaves_during_the_provider_call_gives_its_reservation_back() {
    let Some((_h, server, _release)) = holding_provider().await else {
        return;
    };
    let mut first = command_client(server, None).await;
    first.admitted().await;
    first.finish(&send_text(GROUP).to_string()).await;
    let mut second = command_client(server, Some(API_LIMIT)).await;
    second.waiting().await;
    let start = Instant::now();

    drop(first);

    second.admitted().await;
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test]
async fn command_refusals_do_not_wait_for_the_budget() {
    let Some(h) = Harness::granted().await else {
        return;
    };
    let server = Server::start(h.app.clone()).await;
    tokio::time::pause();
    let mut holder = command_client(server, Some(API_LIMIT)).await;
    holder.admitted().await;
    let authorization = format!("Bearer {TOKEN}");
    let token = [("authorization", authorization.as_str())];
    let wrong = [("authorization", "Bearer unknown-token")];
    let cases = [
        (COMMANDS, wrong, 1, 401, "UNAUTHENTICATED"),
        (
            "/v1/accounts/nowhere/commands",
            token,
            1,
            404,
            "UNKNOWN_ACCOUNT",
        ),
        (COMMANDS, token, API_LIMIT + 1, 413, "INVALID"),
    ];

    for (path, headers, length, status, code) in cases {
        let mut client = server.post(path, &headers, Some(length)).await;

        let (actual, body) = client.answer().await;

        assert_eq!(actual, status, "{body}");
        let error: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(error["code"], format!("COMMAND_ERROR_CODE_{code}"));
    }
}

#[tokio::test]
async fn stalled_command_body_is_408_with_the_error_and_frees_the_budget() {
    let Some(h) = Harness::granted().await else {
        return;
    };
    let server = Server::start(h.app.clone()).await;
    tokio::time::pause();
    let start = Instant::now();
    let mut stalled = command_client(server, Some(API_LIMIT)).await;
    stalled.admitted().await;
    stalled.finish("{").await;
    let mut second = command_client(server, Some(1)).await;
    second.waiting().await;

    let (status, body) = stalled.answer().await;

    assert_eq!(status, 408, "{body}");
    assert_eq!(start.elapsed().as_secs(), 30);
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["code"], "COMMAND_ERROR_CODE_INVALID");
    assert_eq!(error["message"], "the request body could not be read");
    second.admitted().await;
}

#[tokio::test]
async fn command_answer_over_the_limit_is_502() {
    let limits = Limits {
        answer_bytes: 64,
        ..LIMITS
    };
    let long = |_: &str, _: &str| ready(success(json!({"Id": "x".repeat(64)})));
    let Some(mut h) = Harness::serving(long, limits).await else {
        return;
    };
    h.grant(GROUP).await;
    h.reload().await;

    let (status, answer) = h.send("main", send_text(GROUP)).await;

    assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer}");
    assert_eq!(answer["code"], "COMMAND_ERROR_CODE_PROVIDER_ERROR");
    assert_eq!(
        answer["message"],
        "the provider call failed: response too large"
    );
    h.posted("/chat/send/text");
}
