#[path = "support/db.rs"]
mod db;
#[path = "support/fake_wuzapi_server.rs"]
mod fake_wuzapi_server;
#[path = "support/log_capture.rs"]
mod log_capture;

use std::future::{Future, Ready, pending, ready};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::app::{AppState, router};
use zaporteiro::crypto::hash_token;
use zaporteiro::delivery::Deliveries;
use zaporteiro::delivery::http::HttpDelivery;
use zaporteiro::delivery::queue::{Dispatcher, QueueSettings};
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{Account, AccountId, Bot, BotId, ChatId, Format, ProviderKind};
use zaporteiro::provider::Providers;
use zaporteiro::provider::wuzapi::Timeouts;
use zaporteiro::rules::{ChatMatcher, RawOperation, RawPermission, SendGrant};
use zaporteiro::secret::Secret;
use zaporteiro::store::Store;
use zaporteiro::timestamp::system_clock;

use db::TestDb;
use fake_wuzapi_server::FakeWuzApiServer;
use log_capture::{capture_logs, logged};

const BOUND: Duration = Duration::from_secs(10);
const TIMEOUTS: Timeouts = Timeouts {
    command: BOUND,
    media: BOUND,
};
const GROUP: &str = "120363000000000000@g.us";
const OTHER_GROUP: &str = "120363000000000001@g.us";
const PHONE: &str = "5500000000000@s.whatsapp.net";
const OTHER_PHONE: &str = "5500000000001@s.whatsapp.net";
const LID: &str = "100000000000000@lid";
const TOKEN: &str = "alpha-token";

type Answer = fn(&str, &str) -> (StatusCode, String);

fn success(data: Value) -> (StatusCode, String) {
    let body = json!({"code": 200, "success": true, "data": data});
    (StatusCode::OK, body.to_string())
}

fn group(id: &str) -> Value {
    json!({
        "JID": id,
        "Name": "Team",
        "Topic": "Plans",
        "Participants": [
            {
                "JID": "100000000000000@lid",
                "PhoneNumber": "5500000000000@s.whatsapp.net",
                "LID": "100000000000000@lid",
                "IsAdmin": true,
                "IsSuperAdmin": false
            },
            {
                "JID": "100000000000001:4@lid",
                "PhoneNumber": "",
                "LID": "100000000000001@lid",
                "IsAdmin": false,
                "IsSuperAdmin": false
            },
            {
                "JID": "5500000000001@s.whatsapp.net",
                "PhoneNumber": "5500000000001@s.whatsapp.net",
                "LID": "",
                "IsAdmin": false,
                "IsSuperAdmin": true
            }
        ]
    })
}

fn group_result(id: &str) -> Value {
    json!({
        "chat": {"id": id, "kind": "CHAT_KIND_GROUP"},
        "subject": "Team",
        "description": "Plans",
        "participants": [
            {"id": PHONE},
            {"id": "100000000000001@lid"},
            {"id": OTHER_PHONE}
        ],
        "adminIds": [PHONE, OTHER_PHONE]
    })
}

fn reacted(body: &str) -> (StatusCode, String) {
    let request: Value = serde_json::from_str(body).unwrap();
    let target = request["Id"].as_str().unwrap();
    let id = target.strip_prefix("me:").unwrap_or(target);
    success(json!({"Details": "Sent", "Timestamp": 1700000000, "Id": id}))
}

fn wuzapi(path: &str, body: &str) -> (StatusCode, String) {
    match path {
        "/api/group/info" => success(group(GROUP)),
        "/api/group/list" => success(json!({"Groups": [group(GROUP), group(OTHER_GROUP)]})),
        "/api/user/info" => success(json!({"Users": {PHONE: {"Status": "Busy"}}})),
        "/api/user/avatar" => success(json!({"url": "https://pps.invalid/a.jpg", "id": "1"})),
        path if path.starts_with("/api/chat/download") => success(json!({
            "Mimetype": "image/png",
            "Data": "data:image/png;base64,aGVsbG8="
        })),
        "/api/chat/react" => reacted(body),
        path if path.starts_with("/api/chat/send") => {
            success(json!({"Details": "Sent", "Timestamp": 1700000000, "Id": "3EB0SENT"}))
        }
        _ => success(json!({"Details": "Done"})),
    }
}

fn account(id: &str, base_url: Url) -> Account {
    Account {
        id: AccountId(id.to_owned()),
        provider: ProviderKind::WuzApi,
        base_url,
        token: Secret::new("provider-token".to_owned()),
        webhook_secret: Secret::new("fixture-secret".to_owned()),
        enabled: true,
    }
}

fn bot(id: &str, enabled: bool) -> Bot {
    Bot {
        id: BotId(id.to_owned()),
        name: format!("{id} bot"),
        delivery: None,
        format: Format::Canonical,
        token_hash: hash_token(&format!("{id}-token")),
        signing_secret: Secret::new(format!("{id}-signing")),
        enabled,
    }
}

struct Harness {
    _db: TestDb,
    store: Arc<Store>,
    state: AppState,
    app: Router,
    base_url: Url,
    requests: UnboundedReceiver<Request<String>>,
}

impl Harness {
    async fn start() -> Option<Self> {
        Self::answering(wuzapi).await
    }

    async fn answering(answer: Answer) -> Option<Self> {
        let respond = move |path: &str, body: &str| -> Ready<(StatusCode, String)> {
            ready(answer(path, body))
        };
        Self::serving(respond, TIMEOUTS).await
    }

    async fn serving<A>(
        respond: impl Fn(&str, &str) -> A + Send + Sync + 'static,
        timeouts: Timeouts,
    ) -> Option<Self>
    where
        A: Future<Output = (StatusCode, String)> + Send + 'static,
    {
        let db = TestDb::create().await?;
        let store = Arc::new(db.store().await);
        let (base_url, requests) = FakeWuzApiServer::start(respond).await;
        store
            .upsert_account(&account("main", base_url.clone()))
            .await
            .unwrap();
        store.upsert_bot(&bot("alpha", true)).await.unwrap();
        let clock = system_clock();
        let dispatcher = Dispatcher::new(
            store.clone(),
            Deliveries::new(HttpDelivery::new(reqwest::Client::new(), BOUND)),
            clock.clone(),
            QueueSettings::default(),
        );
        let state = AppState::new(
            store.clone(),
            dispatcher,
            Providers::new(reqwest::Client::new(), timeouts),
            clock,
        );
        let app = router(state.clone());
        Some(Self {
            _db: db,
            store,
            state,
            app,
            base_url,
            requests,
        })
    }

    async fn granted() -> Option<Self> {
        let h = Self::start().await?;
        for chat in [GROUP, PHONE] {
            h.grant(chat).await;
        }
        h.reload().await;
        Some(h)
    }

    async fn grant(&self, chat: &str) {
        self.grant_matching(ChatMatcher::Chat(ChatId(chat.to_owned())))
            .await;
    }

    async fn grant_matching(&self, matcher: ChatMatcher) {
        self.store
            .insert_grant(&SendGrant {
                bot: BotId("alpha".to_owned()),
                account: AccountId("main".to_owned()),
                matcher,
            })
            .await
            .unwrap();
    }

    async fn reload(&self) {
        timeout(BOUND, self.state.reload())
            .await
            .expect("timed out: the reload")
            .unwrap();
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

    fn saw_nothing(&mut self) {
        assert!(
            self.requests.try_recv().is_err(),
            "WuzAPI received an unexpected request"
        );
    }

    fn received(&mut self, method: Method, path: &str) -> Request<String> {
        let request = self.requests.try_recv().expect("WuzAPI received a request");
        assert_eq!(request.method(), method);
        assert_eq!(request.uri().path(), format!("/api{path}"));
        assert_eq!(request.headers()["token"], "provider-token");
        self.saw_nothing();
        request
    }

    fn posted(&mut self, path: &str) -> Value {
        let request = self.received(Method::POST, path);
        assert_eq!(request.headers()["content-type"], "application/json");
        serde_json::from_str(request.body()).unwrap()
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
        ..account("off", h.base_url.clone())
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
    h.invalid(json!({"downloadMedia": {"chat": chat("1"), "mediaRef": media_ref("image")}}))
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
async fn caption_or_file_name_on_a_kind_without_one_is_invalid() {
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
    ];

    for (kind, mime_type, field) in cases {
        let mut media = json!({
            "chat": chat(GROUP),
            "kind": kind,
            "mimeType": mime_type,
            "data": "aGVsbG8="
        });
        media[field] = "extra".into();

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
async fn send_media_carries_the_quote() {
    let Some(mut h) = Harness::granted().await else {
        return;
    };

    h.succeeds(json!({"sendMedia": {
        "chat": chat(PHONE),
        "kind": "MEDIA_KIND_IMAGE",
        "mimeType": "image/png",
        "data": "aGVsbG8=",
        "quotedMessageId": "3EB0QUOTED",
        "quotedSenderId": PHONE
    }}))
    .await;

    assert_eq!(
        h.posted("/chat/send/image")["ContextInfo"],
        json!({"StanzaID": "3EB0QUOTED", "Participant": PHONE})
    );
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
        json!({"getUserInfo": {"sender": {"id": PHONE}, "status": "Busy"}})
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
            .succeeds(json!({"downloadMedia": {
                "chat": chat(GROUP),
                "messageId": "3EB0",
                "mediaRef": media_ref(kind)
            }}))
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

fn failing(_path: &str, _body: &str) -> (StatusCode, String) {
    let error = "leaked provider-token 5500000000000 hello there";
    let body = json!({"code": 500, "success": false, "error": error});
    (StatusCode::INTERNAL_SERVER_ERROR, body.to_string())
}

fn refusing(path: &str, body: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, failing(path, body).1)
}

fn unreadable(path: &str, body: &str) -> (StatusCode, String) {
    (StatusCode::OK, failing(path, body).1)
}

#[tokio::test]
async fn provider_error_is_502_without_token_in_body() {
    capture_logs();
    let cases: [(Answer, &str); 3] = [
        (failing, "status 500"),
        (refusing, "status 400"),
        (unreadable, "invalid response"),
    ];

    for (answer, class) in cases {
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
                "code": "COMMAND_ERROR_CODE_PROVIDER_ERROR",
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
    assert_eq!(lines.len(), 3, "{logs}");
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
        (short, long, send_text(GROUP), "/chat/send/text"),
        (long, short, media, "/chat/send/image"),
    ];

    for (command, media, body, path) in cases {
        let timeouts = Timeouts { command, media };
        let never = |_: &str, _: &str| pending();
        let Some(mut h) = Harness::serving(never, timeouts).await else {
            return;
        };
        h.grant(GROUP).await;
        h.reload().await;

        let (status, answer) = h.send("main", body).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY, "{path}");
        assert_eq!(answer["message"], "the provider call failed: timeout");
        h.posted(path);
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

const SEND_TEXT: &str = "POST /chat/send/text";

const CHAT_OPERATIONS: [(&str, &str); 16] = [
    ("POST /chat/send/raw", "Phone"),
    (SEND_TEXT, "Phone"),
    ("POST /chat/send/image", "Phone"),
    ("POST /chat/send/audio", "Phone"),
    ("POST /chat/send/video", "Phone"),
    ("POST /chat/send/document", "Phone"),
    ("POST /chat/send/sticker", "Phone"),
    ("POST /chat/send/contact", "Phone"),
    ("POST /chat/send/edit", "Phone"),
    ("POST /chat/react", "Phone"),
    ("POST /chat/presence", "Phone"),
    ("POST /chat/delete", "Phone"),
    ("POST /chat/send/poll", "group"),
    ("POST /chat/pin", "Chat"),
    ("POST /group/updateparticipants", "GroupJID"),
    ("GET /group/info", "groupJID"),
];

const NO_CHAT_OPERATIONS: [&str; 11] = [
    "GET /group/list",
    "POST /user/info",
    "POST /user/avatar",
    "POST /chat/downloadimage",
    "POST /chat/downloadvideo",
    "POST /chat/downloadaudio",
    "POST /chat/downloaddocument",
    "POST /chat/downloadsticker",
    "GET /session/status",
    "GET /user/lid/{jid}",
    "GET /user/contacts",
];

struct RawAnswer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl RawAnswer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

fn status_data() -> Value {
    json!({
        "id": "1",
        "name": "main",
        "connected": true,
        "loggedIn": true,
        "token": "provider-token",
        "jid": "5500000000000.0:1@s.whatsapp.net",
        "webhook": "http://router.invalid/webhooks/main",
        "qrcode": "data:image/png;base64,cXI=",
        "publicKey": {"challenge": "Y2hhbGxlbmdl"},
        "proxy_url": "http://user:password@proxy.invalid",
        "proxy_config": {"proxy_url": "http://user:password@proxy.invalid"},
        "s3_config": {"bucket": "private"},
        "addedLater": "provider-token"
    })
}

fn raw_wuzapi(path: &str, body: &str) -> (StatusCode, String) {
    match path {
        "/api/session/status" => success(status_data()),
        _ => wuzapi(path, body),
    }
}

fn chat_request(operation: &str, field: &str, chat: &str) -> (Method, String, String) {
    let (method, path) = operation.split_once(' ').unwrap();
    let method: Method = method.parse().unwrap();
    if method == Method::GET {
        let target = format!("{path}?{field}={chat}");
        return (method, target, String::new());
    }
    let mut body = json!({"Body": "hello there", "Id": "3EB0"});
    body[field] = chat.into();
    (method, path.to_owned(), body.to_string())
}

impl Harness {
    async fn raw_started(answer: Answer) -> Option<Self> {
        let h = Self::answering(answer).await?;
        for chat in [GROUP, PHONE] {
            h.grant(chat).await;
        }
        Some(h)
    }

    async fn permitted(operations: &[&str]) -> Option<Self> {
        let h = Self::raw_started(raw_wuzapi).await?;
        h.permit(operations).await;
        Some(h)
    }

    async fn permit(&self, operations: &[&str]) {
        self.store
            .set_raw_permission(&RawPermission {
                bot: BotId("alpha".to_owned()),
                account: AccountId("main".to_owned()),
                operations: operations
                    .iter()
                    .map(|operation| RawOperation((*operation).to_owned()))
                    .collect(),
            })
            .await
            .unwrap();
        self.reload().await;
    }

    async fn dispatch(&self, request: axum::http::Request<Body>) -> RawAnswer {
        let response = timeout(BOUND, self.app.clone().oneshot(request))
            .await
            .expect("timed out: the raw answer")
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        RawAnswer {
            status,
            headers,
            body,
        }
    }

    async fn raw(&self, method: Method, target: &str, body: &str) -> RawAnswer {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(format!("/v1/accounts/main/raw{target}"))
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.dispatch(request).await
    }

    async fn raw_post(&self, path: &str, body: &str) -> RawAnswer {
        self.raw(Method::POST, path, body).await
    }

    async fn raw_get(&self, target: &str) -> RawAnswer {
        self.raw(Method::GET, target, "").await
    }

    async fn raw_refused(
        &mut self,
        (method, target, body): (Method, &str, &str),
        status: StatusCode,
        code: &str,
    ) {
        let answer = self.raw(method.clone(), target, body).await;
        assert_eq!(
            answer.status, status,
            "{method} {target} {body}: {}",
            answer.body
        );
        assert_eq!(answer.json()["code"], code, "{method} {target} {body}");
        self.saw_nothing();
    }

    async fn raw_not_granted(&mut self, method: Method, target: &str, body: &str) {
        self.raw_refused(
            (method, target, body),
            StatusCode::FORBIDDEN,
            "COMMAND_ERROR_CODE_NOT_GRANTED",
        )
        .await;
    }

    async fn raw_invalid(&mut self, method: Method, target: &str, body: &str) {
        self.raw_refused(
            (method, target, body),
            StatusCode::UNPROCESSABLE_ENTITY,
            "COMMAND_ERROR_CODE_INVALID",
        )
        .await;
    }
}

#[tokio::test]
async fn raw_to_ungranted_chat_is_refused() {
    let Some(mut h) = Harness::permitted(&[SEND_TEXT]).await else {
        return;
    };

    for to in [OTHER_GROUP, OTHER_PHONE, "900000000000000000@newsletter"] {
        let body = json!({"Phone": to, "Body": "hello there"}).to_string();

        h.raw_not_granted(Method::POST, "/chat/send/text", &body)
            .await;
    }
}

#[tokio::test]
async fn every_raw_chat_operation_needs_a_grant_for_its_chat() {
    let names = CHAT_OPERATIONS.map(|(operation, _)| operation);
    let Some(mut h) = Harness::permitted(&names).await else {
        return;
    };

    for (operation, field) in CHAT_OPERATIONS {
        let (method, target, body) = chat_request(operation, field, OTHER_GROUP);
        h.raw_not_granted(method, &target, &body).await;

        let (method, target, body) = chat_request(operation, field, GROUP);
        let answer = h.raw(method.clone(), &target, &body).await;

        assert_eq!(
            answer.status,
            StatusCode::OK,
            "{operation}: {}",
            answer.body
        );
        let path = target.split('?').next().unwrap();
        assert_eq!(h.received(method, path).body(), &body, "{operation}");
    }
}

#[tokio::test]
async fn raw_unknown_path_is_refused() {
    let mut names: Vec<&str> = CHAT_OPERATIONS.map(|(operation, _)| operation).to_vec();
    names.extend(NO_CHAT_OPERATIONS);
    names.extend([
        "POST /group/leave",
        "POST /session/logout",
        "GET /chat/send/text",
        "HEAD /group/list",
    ]);
    let Some(mut h) = Harness::permitted(&names).await else {
        return;
    };
    let body = json!({"Phone": GROUP, "GroupJID": GROUP}).to_string();
    let cases = [
        (Method::POST, "/group/leave"),
        (Method::POST, "/session/logout"),
        (Method::GET, "/chat/send/text"),
        (Method::PUT, "/chat/send/text"),
        (Method::DELETE, "/chat/send/text"),
        (Method::POST, "/group/list"),
        (Method::POST, "/Chat/send/text"),
        (Method::POST, "/chat/send/text/"),
        (Method::POST, "/chat//send/text"),
        (Method::POST, "//chat/send/text"),
        (Method::POST, "/chat/send/%74ext"),
        (Method::POST, "/chat/send%2Ftext"),
        (Method::POST, "/chat/send/%2e%2e/send/text"),
        (Method::POST, "/chat/x/../send/text"),
        (Method::POST, "/chat/send/%ff"),
        (Method::GET, "/user/lid/"),
        (Method::GET, "/user/lid/5500000000000@s.whatsapp.net/more"),
        (Method::GET, "/user%2Flid/5500000000000@s.whatsapp.net"),
    ];

    for (method, target) in cases {
        h.raw_not_granted(method, target, &body).await;
    }
    let head = h.raw(Method::HEAD, "/group/list", "").await;
    assert_eq!(head.status, StatusCode::FORBIDDEN);
    h.saw_nothing();
}

#[tokio::test]
async fn raw_operation_without_permission_is_refused() {
    let Some(mut h) = Harness::permitted(&["POST /chat/send/image"]).await else {
        return;
    };
    let body = json!({"Phone": GROUP, "Body": "hello there"}).to_string();

    h.raw_not_granted(Method::POST, "/chat/send/text", &body)
        .await;
    h.permit(&[SEND_TEXT]).await;
    let answer = h.raw_post("/chat/send/text", &body).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(h.posted("/chat/send/text")["Phone"], GROUP);
}

#[tokio::test]
async fn no_chat_lookup_needs_its_permission() {
    let Some(mut h) = Harness::answering(raw_wuzapi).await else {
        return;
    };
    h.reload().await;

    for operation in NO_CHAT_OPERATIONS {
        let (method, path) = operation.split_once(' ').unwrap();
        let method: Method = method.parse().unwrap();
        let path = path.replace("{jid}", PHONE);
        h.permit(&[]).await;
        h.raw_not_granted(method.clone(), &path, "").await;

        h.permit(&[operation]).await;
        let answer = h.raw(method.clone(), &path, "").await;

        assert_eq!(
            answer.status,
            StatusCode::OK,
            "{operation}: {}",
            answer.body
        );
        let request = h.received(method, &path);
        assert!(
            request.headers().get("content-type").is_none(),
            "{operation}"
        );
        assert_eq!(request.body(), "", "{operation}");
    }
}

#[tokio::test]
async fn raw_send_raw_passes_body_untouched() {
    let Some(mut h) = Harness::permitted(&["POST /chat/send/raw"]).await else {
        return;
    };
    let body = format!(
        "  {{ \"Message\" : {{\"conversation\":\"a\\u00e9\", \"Phone\": 1}},\n \"\\u0050hone\":\"{GROUP}\", \"x\":1.50e+1 }}\n"
    );

    let answer = h.raw_post("/chat/send/raw", &body).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let expected = wuzapi("/api/chat/send/raw", &body);
    assert_eq!(answer.body, expected.1);
    assert_eq!(answer.headers["content-type"], "text/plain; charset=utf-8");
    let request = h.received(Method::POST, "/chat/send/raw");
    assert_eq!(request.body(), &body);
    assert_eq!(request.headers()["content-type"], "application/json");
}

#[tokio::test]
async fn raw_body_with_a_second_chat_field_is_invalid() {
    let Some(mut h) = Harness::permitted(&[SEND_TEXT]).await else {
        return;
    };
    let granted = format!("\"Phone\":\"{GROUP}\"");
    let cases = [
        format!("{{{granted},\"phone\":\"{OTHER_GROUP}\"}}"),
        format!("{{\"PHONE\":\"{OTHER_GROUP}\",{granted}}}"),
        format!("{{{granted},\"Phone\":\"{OTHER_GROUP}\"}}"),
        format!("{{\"Phone\":\"{OTHER_GROUP}\",{granted}}}"),
        format!("{{{granted},{granted}}}"),
        format!("{{{granted},\"\\u0050hone\":\"{OTHER_GROUP}\"}}"),
        format!("{{{granted},\"\\u0070HONE\":\"{OTHER_GROUP}\"}}"),
        format!("{{\"phone\":\"{GROUP}\"}}"),
    ];

    for body in cases {
        h.raw_invalid(Method::POST, "/chat/send/text", &body).await;
    }
}

#[tokio::test]
async fn raw_body_that_is_not_one_object_with_a_chat_string_is_invalid() {
    let Some(mut h) = Harness::permitted(&[SEND_TEXT]).await else {
        return;
    };
    let object = format!("{{\"Phone\":\"{GROUP}\"}}");
    let cases = [
        String::new(),
        format!("{object}{{\"Phone\":\"{OTHER_GROUP}\"}}"),
        format!("{object} x"),
        format!("{object},"),
        format!("[{object}]"),
        format!("\"{GROUP}\""),
        "null".to_owned(),
        "{}".to_owned(),
        format!("{{\"Phone\":\"{GROUP}\""),
        format!("{{\"Phone\":[\"{GROUP}\"]}}"),
        "{\"Phone\":null}".to_owned(),
        "{\"Phone\":5500000000000}".to_owned(),
        format!("{{\"Phone\":{object}}}"),
        "{\"Phone\":[0,0,0]}".to_owned(),
        format!("{{\"Phone\":{{\"$serde_json::private::RawValue\":\"\\\"{GROUP}\\\"\"}}}}"),
        format!("{{\"Body\":\"{GROUP}\"}}"),
    ];

    for body in cases {
        h.raw_invalid(Method::POST, "/chat/send/text", &body).await;
    }
}

#[tokio::test]
async fn bare_phone_is_invalid() {
    let Some(mut h) = Harness::permitted(&[SEND_TEXT]).await else {
        return;
    };
    for matcher in [ChatMatcher::AllGroups, ChatMatcher::AllDirect] {
        h.grant_matching(matcher).await;
    }
    h.reload().await;

    for to in [
        "5500000000000",
        "+5500000000000",
        "+5500000000000@s.whatsapp.net",
        "5500000000000:3@s.whatsapp.net",
        "5500000000000@s.whatsapp.net ",
        "5500000000000@@s.whatsapp.net",
        "5500000000000@c.us",
        "",
    ] {
        let body = json!({"Phone": to}).to_string();

        h.raw_invalid(Method::POST, "/chat/send/text", &body).await;
    }
}

#[tokio::test]
async fn raw_query_with_a_second_chat_parameter_is_invalid() {
    let Some(mut h) = Harness::permitted(&["GET /group/info"]).await else {
        return;
    };
    let cases = [
        format!("?groupJID={GROUP}&groupJID={OTHER_GROUP}"),
        format!("?groupJID={OTHER_GROUP}&groupJID={GROUP}"),
        format!("?groupJID={GROUP}&groupjid={OTHER_GROUP}"),
        format!("?groupJID={GROUP}&group%4AID={OTHER_GROUP}"),
        format!("?groupjid={GROUP}"),
        format!("?groupJID={GROUP};x=1"),
        "?groupJID=".to_owned(),
        "?groupJID=120363000000000000".to_owned(),
        "?other=1".to_owned(),
        String::new(),
    ];

    for query in cases {
        h.raw_invalid(Method::GET, &format!("/group/info{query}"), "")
            .await;
    }
}

#[tokio::test]
async fn raw_get_forwards_method_and_query() {
    let Some(mut h) = Harness::permitted(&["GET /group/info"]).await else {
        return;
    };
    let query = "extra=a+b%20c&group%4AID=120363000000000000%40g.us&token=not-the-account&x";

    let answer = h.raw_get(&format!("/group/info?{query}")).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.body, success(group(GROUP)).1);
    let request = h.received(Method::GET, "/group/info");
    assert_eq!(request.uri().query(), Some(query));
    assert_eq!(request.body(), "");
}

#[tokio::test]
async fn lid_lookup_takes_one_canonical_id_decoded_once() {
    let Some(mut h) = Harness::permitted(&["GET /user/lid/{jid}"]).await else {
        return;
    };

    for jid in [PHONE, "5500000000000%40s.whatsapp.net", LID] {
        let answer = h.raw_get(&format!("/user/lid/{jid}")).await;

        assert_eq!(answer.status, StatusCode::OK, "{jid}: {}", answer.body);
        h.received(
            Method::GET,
            &format!("/user/lid/{}", jid.replace("%40", "@")),
        );
    }
    for jid in [
        "5500000000000",
        "5500000000000%2540s.whatsapp.net",
        "5500000000000@s.whatsapp.net%2F..",
        "%2e%2e",
        "..",
        "5500000000000%4",
        "5500000000000%zz",
    ] {
        h.raw_invalid(Method::GET, &format!("/user/lid/{jid}"), "")
            .await;
    }
    h.raw_invalid(Method::GET, "/user/lid/%ff@lid", "").await;
}

#[tokio::test]
async fn raw_grant_by_phone_covers_the_lid() {
    let Some(mut h) = Harness::permitted(&[SEND_TEXT]).await else {
        return;
    };
    let pair = LidPhone::new(LID, PHONE).unwrap();
    h.store
        .save_lid_phone(&AccountId("main".to_owned()), &pair)
        .await
        .unwrap();
    h.reload().await;

    let answer = h
        .raw_post("/chat/send/text", &json!({"Phone": LID}).to_string())
        .await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(h.posted("/chat/send/text")["Phone"], LID);
}

#[tokio::test]
async fn poll_to_person_needs_direct_grant() {
    let Some(mut h) = Harness::answering(raw_wuzapi).await else {
        return;
    };
    h.grant_matching(ChatMatcher::AllGroups).await;
    h.permit(&["POST /chat/send/poll"]).await;
    let body = json!({"group": OTHER_PHONE, "header": "h", "options": ["a", "b"]}).to_string();

    h.raw_not_granted(Method::POST, "/chat/send/poll", &body)
        .await;
    h.grant_matching(ChatMatcher::AllDirect).await;
    h.reload().await;
    let answer = h.raw_post("/chat/send/poll", &body).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(h.posted("/chat/send/poll")["group"], OTHER_PHONE);
}

#[tokio::test]
async fn raw_request_headers_are_not_forwarded() {
    let Some(mut h) = Harness::permitted(&[SEND_TEXT]).await else {
        return;
    };
    let body = json!({"Phone": GROUP}).to_string();
    let request = axum::http::Request::post("/v1/accounts/main/raw/chat/send/text")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("token", "another-token")
        .header("content-type", "text/plain")
        .header("cookie", "a=b")
        .header("x-forwarded-for", "192.0.2.1")
        .body(Body::from(body))
        .unwrap();

    let answer = h.dispatch(request).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let request = h.received(Method::POST, "/chat/send/text");
    let mut names: Vec<&str> = request.headers().keys().map(|name| name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["accept", "content-length", "content-type", "host", "token"]
    );
    assert_eq!(request.headers()["content-type"], "application/json");
    assert_eq!(request.headers().get_all("token").iter().count(), 1);
}

#[tokio::test]
async fn raw_checks_the_token_account_and_permission_before_the_body() {
    let Some(mut h) = Harness::permitted(&[]).await else {
        return;
    };
    let body = "x".repeat(64 * 1024 * 1024 + 1);
    let unauthenticated = |uri: &str| {
        axum::http::Request::post(uri.to_owned())
            .body(Body::empty())
            .unwrap()
    };
    let mut answers = Vec::new();
    for uri in [
        "/v1/accounts/main/raw/chat/send/text",
        "/v1/accounts/nowhere/raw/chat/send/text",
        "/v1/accounts/main/raw/session/logout",
        "/v1/accounts/%ff/raw/%ff",
    ] {
        answers.push(h.dispatch(unauthenticated(uri)).await);
    }
    for answer in &answers {
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
        assert_eq!(answer.body, answers[0].body);
    }

    let nowhere = axum::http::Request::post("/v1/accounts/nowhere/raw/session/logout")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::from(body.clone()))
        .unwrap();
    let nowhere = h.dispatch(nowhere).await;
    for uri in [
        "/v1/accounts/nowhere/raw/%ff",
        "/v1/accounts/%ff/raw/chat/send/text",
        "/v1/accounts/%6Dain/raw/chat/send/text",
    ] {
        let request = axum::http::Request::post(uri)
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::empty())
            .unwrap();
        let answer = h.dispatch(request).await;

        assert_eq!(
            answer.status,
            StatusCode::NOT_FOUND,
            "{uri}: {}",
            answer.body
        );
        assert_eq!(
            answer.json()["code"],
            "COMMAND_ERROR_CODE_UNKNOWN_ACCOUNT",
            "{uri}"
        );
    }
    let unlisted = h.raw_post("/session/logout", &body).await;
    let unpermitted = h.raw_post("/chat/send/text", &body).await;
    h.permit(&[SEND_TEXT]).await;
    let oversized = h.raw_post("/chat/send/text", &body).await;

    assert_eq!(nowhere.status, StatusCode::NOT_FOUND);
    assert_eq!(unlisted.status, StatusCode::FORBIDDEN);
    assert_eq!(unpermitted.status, StatusCode::FORBIDDEN);
    assert_eq!(oversized.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(oversized.json()["code"], "COMMAND_ERROR_CODE_INVALID");
    h.saw_nothing();
}

#[tokio::test]
async fn raw_group_list_is_filtered_to_granted_chats() {
    let Some(mut h) = Harness::permitted(&["GET /group/list"]).await else {
        return;
    };

    let answer = h.raw_get("/group/list").await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(
        answer.json(),
        json!({"code": 200, "success": true, "data": {"Groups": [group(GROUP)]}})
    );
    h.received(Method::GET, "/group/list");
}

#[tokio::test]
async fn raw_group_list_without_groups_stays_null() {
    let answer: Answer = |_, _| success(json!({"Groups": null}));
    let Some(mut h) = Harness::raw_started(answer).await else {
        return;
    };
    h.permit(&["GET /group/list"]).await;

    let answer = h.raw_get("/group/list").await;

    assert_eq!(
        answer.json(),
        json!({"code": 200, "success": true, "data": {"Groups": null}})
    );
    h.received(Method::GET, "/group/list");
}

#[tokio::test]
async fn raw_answer_the_router_cannot_read_is_502() {
    let cases: [(&str, Answer); 8] = [
        ("/group/list", |_, _| {
            (StatusCode::OK, "provider-token".to_owned())
        }),
        ("/group/list", |_, _| {
            success(json!({"Other": "provider-token"}))
        }),
        ("/group/list", |_, _| {
            success(json!({"Groups": "provider-token"}))
        }),
        ("/group/list", |_, _| {
            success(json!({"Groups": [{"Name": "provider-token"}]}))
        }),
        ("/session/status", |_, _| {
            (StatusCode::OK, "provider-token".to_owned())
        }),
        ("/session/status", |_, _| success(json!("provider-token"))),
        ("/session/status", |_, _| {
            success(json!({"token": "provider-token"}))
        }),
        ("/session/status", |_, _| {
            let mut data = status_data();
            data["name"] = json!({"token": "provider-token"});
            success(data)
        }),
    ];

    for (path, wuzapi_answer) in cases {
        let Some(mut h) = Harness::raw_started(wuzapi_answer).await else {
            return;
        };
        h.permit(&["GET /group/list", "GET /session/status"]).await;

        let answer = h.raw_get(path).await;

        assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{}", answer.body);
        assert_eq!(
            answer.json(),
            json!({
                "code": "COMMAND_ERROR_CODE_PROVIDER_ERROR",
                "message": "the provider call failed: invalid response"
            })
        );
        h.received(Method::GET, path);
    }
}

#[tokio::test]
async fn raw_session_status_never_carries_the_account_token() {
    let Some(mut h) = Harness::permitted(&["GET /session/status"]).await else {
        return;
    };

    let answer = h.raw_get("/session/status").await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(
        answer.json(),
        json!({"code": 200, "success": true, "data": {
            "connected": true,
            "loggedIn": true,
            "jid": "5500000000000.0:1@s.whatsapp.net",
            "name": "main"
        }})
    );
    assert!(!answer.body.contains("provider-token"));
    h.received(Method::GET, "/session/status");
}

#[tokio::test]
async fn raw_wuzapi_error_is_passed_through() {
    let cases: [Answer; 3] = [failing, refusing, |path, body| {
        (StatusCode::UNAUTHORIZED, failing(path, body).1)
    }];

    for wuzapi_answer in cases {
        let Some(mut h) = Harness::raw_started(wuzapi_answer).await else {
            return;
        };
        h.permit(&[SEND_TEXT, "GET /group/list", "GET /session/status"])
            .await;
        let body = json!({"Phone": GROUP}).to_string();
        let (status, error) = wuzapi_answer("", "");

        for (method, path, body) in [
            (Method::POST, "/chat/send/text", body.as_str()),
            (Method::GET, "/group/list", ""),
            (Method::GET, "/session/status", ""),
        ] {
            let answer = h.raw(method.clone(), path, body).await;

            assert_eq!(answer.status, status, "{path}");
            assert_eq!(answer.body, error, "{path}");
            h.received(method, path);
        }
    }
}

#[tokio::test]
async fn raw_call_to_a_silent_wuzapi_is_502_after_the_timeout_of_its_operation() {
    let short = Duration::from_millis(500);
    let long = BOUND * 2;
    let body = json!({"Phone": GROUP}).to_string();
    let cases = [
        (short, long, "/chat/send/text"),
        (short, long, "/chat/send/contact"),
        (long, short, "/chat/send/image"),
        (long, short, "/chat/downloadimage"),
    ];

    for (command, media, path) in cases {
        let never = |_: &str, _: &str| pending();
        let Some(mut h) = Harness::serving(never, Timeouts { command, media }).await else {
            return;
        };
        h.grant(GROUP).await;
        h.permit(&[&format!("POST {path}")]).await;

        let answer = h.raw_post(path, &body).await;

        assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{path}");
        assert_eq!(
            answer.json()["message"],
            "the provider call failed: timeout"
        );
        h.posted(path);
    }
}

fn raw_failing_presence(path: &str, body: &str) -> (StatusCode, String) {
    if path == "/api/chat/presence" {
        return failing(path, body);
    }
    raw_wuzapi(path, body)
}

#[tokio::test]
async fn a_raw_call_logs_one_line_without_path_query_ids_or_token() {
    capture_logs();
    let Some(h) = Harness::raw_started(raw_failing_presence).await else {
        return;
    };
    h.permit(&[SEND_TEXT, "POST /chat/presence", "GET /user/lid/{jid}"])
        .await;
    let send = json!({"Phone": GROUP, "Body": "hello there"}).to_string();
    let ungranted = json!({"Phone": OTHER_GROUP}).to_string();
    let cases = [
        (
            (Method::POST, "/chat/send/text?secret=query", send.as_str()),
            "INFO",
            Some("POST /chat/send/text"),
            "outcome=200",
        ),
        (
            (Method::POST, "/chat/send/text", ungranted.as_str()),
            "WARN",
            Some("POST /chat/send/text"),
            "the bot is not granted to send there",
        ),
        (
            (Method::POST, "/chat/presence", send.as_str()),
            "WARN",
            Some("POST /chat/presence"),
            "outcome=500",
        ),
        (
            (Method::GET, "/user/lid/5500000000000@s.whatsapp.net", ""),
            "INFO",
            Some("GET /user/lid/{jid}"),
            "outcome=200",
        ),
        (
            (Method::POST, "/session/logout?secret=query", send.as_str()),
            "WARN",
            None,
            "the bot may not call this operation",
        ),
        (
            (Method::POST, "/chat/send/%ff", send.as_str()),
            "WARN",
            None,
            "the bot may not call this operation",
        ),
    ];

    for ((method, target, body), level, operation, outcome) in cases {
        let before = logged().len();

        h.raw(method, target, body).await;

        let logs = logged();
        let lines: Vec<&str> = logs[before..]
            .lines()
            .filter(|line| line.contains("raw call"))
            .collect();
        let [line] = lines[..] else {
            panic!("expected one line for {target}: {lines:?}");
        };
        for field in [level, "bot=alpha", "account=main", outcome] {
            assert!(line.contains(field), "{field}: {line}");
        }
        match operation {
            Some(operation) => {
                assert!(
                    line.contains(&format!("operation=\"{operation}\"")),
                    "{line}"
                );
            }
            None => assert!(
                !line.contains("operation=") && !line.contains("logout"),
                "{line}"
            ),
        }
        for secret in [
            "120363",
            "550000000000",
            "hello there",
            "leaked",
            "secret",
            "alpha-token",
            "provider-token",
            "127.0.0.1",
        ] {
            assert!(!line.contains(secret), "{secret}: {line}");
        }
    }
}
