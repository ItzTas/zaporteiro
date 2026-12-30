#[path = "support/fake_gowa_server.rs"]
mod fake_gowa_server;
#[path = "support/gowa.rs"]
mod gowa;

use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use zaporteiro::contract::v1::command::Kind;
use zaporteiro::contract::v1::command_result::Outcome;
use zaporteiro::contract::v1::{self, MediaKind, ParticipantAction, PresenceState};
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{Account, ChatId, ProviderKind};
use zaporteiro::provider::{
    AnyProvider, Connection, ExecuteError, Member, Provider, ProviderError, Providers,
};
use zaporteiro::secret::Secret;

use fake_gowa_server::Answer;
use gowa::{GROUP, LID, MESSAGE, PHONE, account, body, deliver, message, providers, received_at};

const SECOND_PHONE: &str = "5500000000001@s.whatsapp.net";
const UNKNOWN_LID: &str = "100000000000009@lid";

struct Gateway {
    providers: Providers,
    account: Account,
    requests: UnboundedReceiver<Request<String>>,
}

fn results(results: Value) -> Response {
    json!({"code": "SUCCESS", "message": "Success", "results": results})
        .to_string()
        .into_response()
}

fn participants() -> Value {
    json!([
        {
            "jid": LID,
            "phone_number": "5500000000000",
            "lid": LID,
            "is_admin": false,
            "is_super_admin": true
        },
        {
            "jid": UNKNOWN_LID,
            "phone_number": "",
            "lid": UNKNOWN_LID,
            "is_admin": false,
            "is_super_admin": false
        }
    ])
}

fn answer(uri: &str) -> Response {
    let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
    let path = path.strip_prefix("/api").unwrap();
    let person = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("phone="));
    match path {
        "/group/info" => results(
            json!({"jid": GROUP, "name": "Friends", "topic": "About us", "is_locked": true}),
        ),
        "/group/participants" => results(json!({
            "group_id": GROUP,
            "name": "Friends",
            "data": participants()
        })),
        "/group/participants/remove" => results(json!([
            {"participant": PHONE, "status": "success", "message": "removed"},
            {"participant": SECOND_PHONE, "status": "error", "message": "not in the group"}
        ])),
        "/user/my/groups" => results(json!({"data": [
            {"jid": GROUP, "name": "Friends", "participants": participants()}
        ]})),
        "/user/info" => match person.unwrap() {
            "100000000000000%40lid" => results(json!({
                "data": [{"status": "Hello"}],
                "resolved_phone": "5500000000000"
            })),
            "5500000000000%40s.whatsapp.net" => results(json!({
                "data": [{"status": "Hello"}],
                "resolved_lid": LID
            })),
            _ => results(json!({"data": [{"status": ""}]})),
        },
        "/user/check" => results(json!({"is_on_whatsapp": person != Some("5500000000002")})),
        "/user/avatar" => results(json!({"url": "https://pps.whatsapp.net/a.jpg", "id": "1"})),
        "/devices/main/status" => {
            results(json!({"device_id": "main", "is_connected": true, "is_logged_in": false}))
        }
        "/message/3EB000000000000000AA/download" => results(json!({
            "message_id": MESSAGE,
            "file_path": "statics/media/5500/2026-01-02/a b.jpg",
            "file_url": "http://elsewhere.invalid/statics/a.jpg",
            "file_size": 5
        })),
        "/statics/media/5500/2026-01-02/a%20b.jpg" => {
            ([(CONTENT_TYPE, "image/jpeg")], "image").into_response()
        }
        _ => results(json!({"message_id": MESSAGE, "status": "sent"})),
    }
}

fn to(id: &str) -> Option<v1::Chat> {
    Some(v1::Chat {
        id: id.to_owned(),
        kind: 0,
    })
}

impl Gateway {
    async fn start() -> Self {
        Self::answering(answer).await
    }

    async fn answering(answer: Answer) -> Self {
        let (base_url, requests) = fake_gowa_server::start(answer).await;
        Self {
            providers: providers(),
            account: account(base_url),
            requests,
        }
    }

    fn provider(&self) -> &AnyProvider {
        self.providers.for_kind(ProviderKind::Gowa)
    }

    async fn run(&self, command: Kind) -> Result<Outcome, ExecuteError> {
        self.provider().execute(&self.account, &command).await
    }

    fn received(&mut self) -> Request<String> {
        let request = self.requests.try_recv().expect("GOWA received a request");
        assert_eq!(request.headers()["x-device-id"], "main");
        assert_eq!(
            request.headers()["authorization"],
            "Basic dXNlcjpwYXNzd29yZA=="
        );
        request
    }

    fn got(&mut self) -> String {
        let request = self.received();
        assert_eq!(request.method(), Method::GET);
        let uri = request.uri().to_string();
        uri.strip_prefix("/api").unwrap().to_owned()
    }

    fn posted(&mut self) -> (String, Value) {
        let request = self.received();
        assert_eq!(request.method(), Method::POST);
        assert_eq!(request.headers()["content-type"], "application/json");
        let path = request.uri().path().strip_prefix("/api").unwrap();
        (
            path.to_owned(),
            serde_json::from_str(request.body()).unwrap(),
        )
    }

    fn uploaded(&mut self) -> (String, Vec<(String, String)>) {
        let request = self.received();
        let kind = request.headers()["content-type"].to_str().unwrap();
        let boundary = kind.strip_prefix("multipart/form-data; boundary=").unwrap();
        let parts = request
            .body()
            .split(&format!("--{boundary}"))
            .filter_map(|part| part.trim_start().split_once("\r\n\r\n"))
            .map(|(head, value)| {
                let head = head
                    .replace("Content-Disposition: form-data; ", "")
                    .replace("\r\nContent-Type: ", "; ");
                (head, value.trim_end().to_owned())
            })
            .collect();
        (request.uri().path().to_owned(), parts)
    }

    fn saw_nothing(&mut self) {
        assert!(self.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn a_text_carries_the_quote_and_the_mentions() {
    let mut gateway = Gateway::start().await;
    let plain = v1::SendText {
        chat: to(GROUP),
        text: "hello there".to_owned(),
        ..v1::SendText::default()
    };
    let full = v1::SendText {
        quoted_message_id: "3EB0QUOTED".to_owned(),
        quoted_sender_id: PHONE.to_owned(),
        mentions: vec![PHONE.to_owned(), LID.to_owned()],
        ..plain.clone()
    };

    let sent = gateway.run(Kind::SendText(plain)).await;
    gateway.run(Kind::SendText(full)).await.unwrap();

    let result = v1::send_text::Result {
        message_id: MESSAGE.to_owned(),
        timestamp: None,
    };
    assert_eq!(sent, Ok(Outcome::SendText(result)));
    let path = "/send/message".to_owned();
    assert_eq!(
        gateway.posted(),
        (
            path.clone(),
            json!({"phone": GROUP, "message": "hello there"})
        )
    );
    assert_eq!(
        gateway.posted(),
        (
            path,
            json!({
                "phone": GROUP,
                "message": "hello there",
                "reply_message_id": "3EB0QUOTED",
                "mentions": [PHONE, LID]
            })
        )
    );
}

#[tokio::test]
async fn each_media_kind_goes_to_its_route_with_a_file_gowa_can_name() {
    let mut gateway = Gateway::start().await;
    for (kind, mime_type, gif, route, file, option) in [
        (
            MediaKind::Image,
            "image/png",
            false,
            "/api/send/image",
            r#"name="image"; filename="image.png"; image/png"#,
            Some((r#"name="compress""#, "false")),
        ),
        (
            MediaKind::Video,
            "video/mp4",
            false,
            "/api/send/video",
            r#"name="video"; filename="video.mp4"; video/mp4"#,
            Some((r#"name="gif_playback""#, "false")),
        ),
        (
            MediaKind::Video,
            "video/mp4",
            true,
            "/api/send/video",
            r#"name="video"; filename="video.mp4"; video/mp4"#,
            Some((r#"name="gif_playback""#, "true")),
        ),
        (
            MediaKind::Audio,
            "audio/mpeg",
            false,
            "/api/send/audio",
            r#"name="audio"; filename="audio.mp3"; audio/mpeg"#,
            Some((r#"name="ptt""#, "false")),
        ),
        (
            MediaKind::VoiceNote,
            "audio/ogg; codecs=opus",
            false,
            "/api/send/audio",
            r#"name="audio"; filename="audio.ogg"; audio/ogg"#,
            Some((r#"name="ptt""#, "true")),
        ),
        (
            MediaKind::Sticker,
            "image/webp",
            false,
            "/api/send/sticker",
            r#"name="sticker"; filename="image.webp"; image/webp"#,
            None,
        ),
    ] {
        let command = v1::SendMedia {
            chat: to(GROUP),
            kind: kind as i32,
            mime_type: mime_type.to_owned(),
            data: b"media".to_vec(),
            gif,
            ..v1::SendMedia::default()
        };

        let sent = gateway.run(Kind::SendMedia(command)).await;

        assert!(matches!(sent, Ok(Outcome::SendMedia(sent)) if sent.message_id == MESSAGE));
        let mut expected = vec![(r#"name="phone""#, GROUP), (file, "media")];
        expected.extend(option);
        let (path, parts) = gateway.uploaded();
        assert_eq!(path, route);
        let parts: Vec<(&str, &str)> = parts
            .iter()
            .map(|(head, value)| (head.as_str(), value.as_str()))
            .collect();
        assert_eq!(parts, expected);
    }
}

#[tokio::test]
async fn a_document_carries_its_name_caption_quote_and_mentions() {
    let mut gateway = Gateway::start().await;
    let command = v1::SendMedia {
        chat: to(GROUP),
        kind: MediaKind::Document as i32,
        mime_type: "application/pdf".to_owned(),
        caption: "the report".to_owned(),
        file_name: "report.pdf".to_owned(),
        data: b"media".to_vec(),
        quoted_message_id: "3EB0QUOTED".to_owned(),
        quoted_sender_id: PHONE.to_owned(),
        mentions: vec![PHONE.to_owned(), LID.to_owned()],
        gif: false,
    };

    gateway.run(Kind::SendMedia(command)).await.unwrap();

    let (path, parts) = gateway.uploaded();
    assert_eq!(path, "/api/send/file");
    let expected = [
        (r#"name="phone""#, GROUP),
        (
            r#"name="file"; filename="report.pdf"; application/pdf"#,
            "media",
        ),
        (r#"name="caption""#, "the report"),
        (r#"name="reply_message_id""#, "3EB0QUOTED"),
        (r#"name="mentions""#, PHONE),
        (r#"name="mentions""#, LID),
    ]
    .map(|(head, value)| (head.to_owned(), value.to_owned()));
    assert_eq!(parts, expected);
}

#[tokio::test]
async fn a_poll_without_a_limit_lets_a_person_pick_every_option() {
    let mut gateway = Gateway::start().await;
    for (max_answers, max_answer) in [(0, 3), (1, 1)] {
        let command = v1::SendPoll {
            chat: to(GROUP),
            question: "When?".to_owned(),
            options: ["Today", "Tomorrow", "Never"].map(str::to_owned).to_vec(),
            max_answers,
        };

        let sent = gateway.run(Kind::SendPoll(command)).await;

        assert!(matches!(sent, Ok(Outcome::SendPoll(sent)) if sent.message_id == MESSAGE));
        let body = json!({
            "phone": GROUP,
            "question": "When?",
            "options": ["Today", "Tomorrow", "Never"],
            "max_answer": max_answer
        });
        assert_eq!(gateway.posted(), ("/send/poll".to_owned(), body));
    }
}

#[tokio::test]
async fn actions_on_a_message_go_to_the_route_of_that_message() {
    let mut gateway = Gateway::start().await;
    let target = || MESSAGE.to_owned();
    let pin = |seconds| {
        Kind::PinMessage(v1::PinMessage {
            chat: to(GROUP),
            target_message_id: target(),
            target_sender_id: PHONE.to_owned(),
            target_from_me: false,
            seconds,
        })
    };
    let react = |emoji: &str| {
        Kind::SendReaction(v1::SendReaction {
            chat: to(GROUP),
            target_message_id: target(),
            target_sender_id: PHONE.to_owned(),
            target_from_me: false,
            emoji: emoji.to_owned(),
        })
    };
    for (command, action, body) in [
        (
            react("👍"),
            "reaction",
            json!({"phone": GROUP, "emoji": "👍"}),
        ),
        (react(""), "reaction", json!({"phone": GROUP, "emoji": ""})),
        (
            Kind::EditMessage(v1::EditMessage {
                chat: to(GROUP),
                target_message_id: target(),
                text: "new text".to_owned(),
                mentions: Vec::new(),
            }),
            "update",
            json!({"phone": GROUP, "message": "new text"}),
        ),
        (
            Kind::DeleteMessage(v1::DeleteMessage {
                chat: to(GROUP),
                target_message_id: target(),
                target_sender_id: PHONE.to_owned(),
                target_from_me: false,
            }),
            "revoke",
            json!({"phone": GROUP}),
        ),
        (
            pin(604_800),
            "pin",
            json!({"phone": GROUP, "duration": 604_800}),
        ),
        (pin(0), "unpin", json!({"phone": GROUP})),
    ] {
        gateway.run(command).await.unwrap();
        assert_eq!(
            gateway.posted(),
            (format!("/message/{MESSAGE}/{action}"), body)
        );
    }
}

#[tokio::test]
async fn a_chat_shows_typing_but_not_recording() {
    let mut gateway = Gateway::start().await;
    let presence = |state| {
        Kind::SetPresence(v1::SetPresence {
            chat: to(GROUP),
            state: state as i32,
        })
    };
    for (state, action) in [
        (PresenceState::Composing, "start"),
        (PresenceState::Paused, "stop"),
    ] {
        gateway.run(presence(state)).await.unwrap();
        let body = json!({"phone": GROUP, "action": action});
        assert_eq!(gateway.posted(), ("/send/chat-presence".to_owned(), body));
    }

    let recording = gateway.run(presence(PresenceState::Recording)).await;

    assert!(matches!(recording, Err(ExecuteError::Invalid(_))));
    gateway.saw_nothing();
    let capabilities = gateway.provider().capabilities();
    assert!(capabilities.presence && !capabilities.presence_recording);
}

#[tokio::test]
async fn a_group_is_read_with_its_people_by_phone_where_it_is_known() {
    let gateway = Gateway::start().await;
    let people = [(PHONE, LID), (UNKNOWN_LID, "")].map(|(id, lid)| v1::Sender {
        id: id.to_owned(),
        push_name: String::new(),
        lid: lid.to_owned(),
    });
    let group = |description: &str, locked: bool| v1::get_group_info::Result {
        chat: Some(v1::Chat {
            id: GROUP.to_owned(),
            kind: v1::ChatKind::Group as i32,
        }),
        subject: "Friends".to_owned(),
        description: description.to_owned(),
        participants: people.to_vec(),
        admin_ids: vec![PHONE.to_owned()],
        super_admin_ids: vec![PHONE.to_owned()],
        locked,
    };

    let info = gateway
        .run(Kind::GetGroupInfo(v1::GetGroupInfo { chat: to(GROUP) }))
        .await;
    let list = gateway.run(Kind::ListGroups(v1::ListGroups {})).await;
    let members = gateway
        .provider()
        .group_members(&gateway.account, &ChatId(GROUP.to_owned()))
        .await;

    assert_eq!(info, Ok(Outcome::GetGroupInfo(group("About us", true))));
    let groups = vec![group("", false)];
    assert_eq!(
        list,
        Ok(Outcome::ListGroups(v1::list_groups::Result { groups }))
    );
    let member = |id: &str, pair| Member {
        id: ChatId(id.to_owned()),
        pair,
    };
    let known = member(LID, LidPhone::new(LID, PHONE));
    assert_eq!(members, Ok(vec![known, member(UNKNOWN_LID, None)]));
}

fn update(action: ParticipantAction, people: &[&str]) -> Kind {
    Kind::UpdateParticipants(v1::UpdateParticipants {
        chat: to(GROUP),
        action: action as i32,
        participant_ids: people.iter().map(|&id| id.to_owned()).collect(),
    })
}

#[tokio::test]
async fn people_are_changed_by_phone_number_and_the_answer_says_who_was_refused() {
    let mut gateway = Gateway::start().await;

    let changed = gateway
        .run(update(ParticipantAction::Remove, &[LID, SECOND_PHONE]))
        .await;

    let participants = [(PHONE, false), (SECOND_PHONE, true)]
        .map(|(id, refused)| v1::update_participants::Participant {
            id: id.to_owned(),
            refused,
        })
        .to_vec();
    let result = v1::update_participants::Result { participants };
    assert_eq!(changed, Ok(Outcome::UpdateParticipants(result)));
    assert_eq!(gateway.got(), "/user/info?phone=100000000000000%40lid");
    let body = json!({"group_id": GROUP, "participants": ["5500000000000", "5500000000001"]});
    assert_eq!(
        gateway.posted(),
        ("/group/participants/remove".to_owned(), body)
    );
}

#[tokio::test]
async fn each_participant_action_has_its_route() {
    fn nobody(_: &str) -> Response {
        results(json!([]))
    }
    let mut gateway = Gateway::answering(nobody).await;
    for (action, path) in [
        (ParticipantAction::Add, "/group/participants"),
        (ParticipantAction::Remove, "/group/participants/remove"),
        (ParticipantAction::Promote, "/group/participants/promote"),
        (ParticipantAction::Demote, "/group/participants/demote"),
    ] {
        gateway.run(update(action, &[PHONE])).await.unwrap();
        assert_eq!(gateway.posted().0, path);
    }
}

#[tokio::test]
async fn nobody_is_changed_when_the_phone_of_one_person_is_unknown() {
    let mut gateway = Gateway::start().await;

    let refused = gateway
        .run(update(ParticipantAction::Add, &[PHONE, UNKNOWN_LID]))
        .await;

    assert!(matches!(refused, Err(ExecuteError::Invalid(_))));
    assert!(gateway.got().starts_with("/user/info"));
    gateway.saw_nothing();
}

#[tokio::test]
async fn a_person_is_read_with_their_status_and_picture() {
    let mut gateway = Gateway::start().await;

    let by_phone = gateway
        .run(Kind::GetUserInfo(v1::GetUserInfo { chat: to(PHONE) }))
        .await;
    let by_lid = gateway
        .run(Kind::GetUserInfo(v1::GetUserInfo { chat: to(LID) }))
        .await;
    let avatar = gateway
        .run(Kind::GetAvatar(v1::GetAvatar { chat: to(PHONE) }))
        .await;

    let expected = v1::get_user_info::Result {
        sender: Some(v1::Sender {
            id: PHONE.to_owned(),
            push_name: String::new(),
            lid: LID.to_owned(),
        }),
        status: "Hello".to_owned(),
    };
    let expected = Ok(Outcome::GetUserInfo(expected));
    assert_eq!((&by_phone, &by_lid), (&expected, &expected));
    let url = "https://pps.whatsapp.net/a.jpg".to_owned();
    assert_eq!(
        avatar,
        Ok(Outcome::GetAvatar(v1::get_avatar::Result { url }))
    );
    for path in [
        "/user/info?phone=5500000000000%40s.whatsapp.net",
        "/user/info?phone=100000000000000%40lid",
    ] {
        assert_eq!(gateway.got(), path);
    }
    assert_eq!(
        gateway.got(),
        "/user/avatar?phone=5500000000000%40s.whatsapp.net&is_preview=false"
    );
}

#[tokio::test]
async fn a_missing_picture_is_an_empty_url_and_a_hidden_one_is_an_error() {
    let missing = Gateway::answering(|_| StatusCode::NOT_FOUND.into_response()).await;
    let hidden = Gateway::answering(|_| StatusCode::FORBIDDEN.into_response()).await;
    let avatar = || Kind::GetAvatar(v1::GetAvatar { chat: to(PHONE) });

    let empty = Outcome::GetAvatar(v1::get_avatar::Result::default());
    assert_eq!(missing.run(avatar()).await, Ok(empty));
    assert_eq!(
        hidden.run(avatar()).await,
        Err(ExecuteError::Call(ProviderError::Status(403)))
    );
}

async fn received(account: &Account, content: Value) -> v1::Message {
    let body = body("message", message(content));
    let envelopes = deliver(account, &body, received_at(), &account.webhook_secret)
        .await
        .unwrap();
    let Some(v1::event::Kind::Message(message)) = envelopes[0].event.kind.clone() else {
        panic!("the content is a message");
    };
    message
}

async fn media_ref(account: &Account) -> String {
    let image = json!({"imageMessage": {"mimetype": "image/jpeg", "fileLength": "5"}});
    received(account, image).await.media.unwrap().media_ref
}

fn download(media_ref: String) -> Kind {
    Kind::DownloadMedia(v1::DownloadMedia { media_ref })
}

#[tokio::test]
async fn media_is_downloaded_from_the_gateway_with_the_reference_of_its_event() {
    let mut gateway = Gateway::start().await;
    let media_ref = media_ref(&gateway.account).await;

    let downloaded = gateway.run(download(media_ref)).await;

    let result = v1::download_media::Result {
        mime_type: "image/jpeg".to_owned(),
        data: b"image".to_vec(),
    };
    assert_eq!(downloaded, Ok(Outcome::DownloadMedia(result)));
    let asked = format!("/message/{MESSAGE}/download?phone=120363000000000000%40g.us");
    assert_eq!(gateway.got(), asked);
    assert_eq!(gateway.got(), "/statics/media/5500/2026-01-02/a%20b.jpg");
}

#[tokio::test]
async fn quoted_media_is_asked_for_by_the_message_that_was_quoted() {
    let mut gateway = Gateway::start().await;
    let reply = json!({"extendedTextMessage": {"text": "this", "contextInfo": {
        "stanzaID": "3EB0QUOTED",
        "quotedMessage": {"imageMessage": {"mimetype": "image/jpeg"}}
    }}});
    let quoted = received(&gateway.account, reply).await.quoted_media;

    let _ = gateway.run(download(quoted.unwrap().media_ref)).await;

    let asked = "/message/3EB0QUOTED/download?phone=120363000000000000%40g.us";
    assert_eq!(gateway.got(), asked);
}

#[tokio::test]
async fn a_reference_signed_for_another_account_is_invalid() {
    let mut gateway = Gateway::start().await;
    let other = Account {
        webhook_secret: Secret::new("other-secret".to_owned()),
        ..account(gateway.account.base_url.clone())
    };

    let refused = gateway.run(download(media_ref(&other).await)).await;

    assert!(matches!(refused, Err(ExecuteError::Invalid(_))));
    gateway.saw_nothing();
}

#[tokio::test]
async fn media_over_the_limit_or_outside_the_public_files_is_not_fetched() {
    fn large(_: &str) -> Response {
        results(json!({"file_path": "statics/media/a.jpg", "file_size": 48 * 1024 * 1024 + 1}))
    }
    fn outside(_: &str) -> Response {
        results(json!({"file_path": "statics/../devices", "file_size": 5}))
    }
    let invalid = ExecuteError::Invalid("the media is larger than the 48 MiB limit");
    let wrong = ExecuteError::Call(ProviderError::InvalidResponse);
    for (answer, error) in [(large as Answer, invalid), (outside, wrong)] {
        let mut gateway = Gateway::answering(answer).await;
        let media_ref = media_ref(&gateway.account).await;

        assert_eq!(gateway.run(download(media_ref)).await, Err(error));

        gateway.got();
        gateway.saw_nothing();
    }
}

#[tokio::test]
async fn numbers_are_found_by_the_spelling_whatsapp_registered() {
    let gateway = Gateway::start().await;
    let find = |numbers: &[&str]| {
        let numbers: Vec<String> = numbers.iter().map(|&number| number.to_owned()).collect();
        let (provider, account) = (gateway.provider(), &gateway.account);
        async move { provider.find_people(account, &numbers).await }
    };

    let found = find(&["5500000000000", "5500000000002"]).await;
    let unconfirmed = find(&["5500000000001"]).await;

    assert_eq!(found, Ok(vec![Some(ChatId(PHONE.to_owned())), None]));
    assert_eq!(unconfirmed, Err(ProviderError::InvalidResponse));
}

#[tokio::test]
async fn the_lid_of_a_phone_and_the_connection_are_read() {
    let gateway = Gateway::start().await;
    let (provider, account) = (gateway.provider(), &gateway.account);

    let pair = provider
        .lookup_lid(account, &ChatId(PHONE.to_owned()))
        .await;
    let unknown = provider
        .lookup_lid(account, &ChatId(SECOND_PHONE.to_owned()))
        .await;

    assert_eq!(pair, Ok(LidPhone::new(LID, PHONE)));
    assert_eq!(unknown, Ok(None));
    let connection = Connection {
        connected: true,
        logged_in: false,
    };
    assert_eq!(provider.connection(account).await, Ok(connection));
}

#[tokio::test]
async fn an_error_status_of_the_gateway_is_kept() {
    fn missing(_: &str) -> Response {
        (StatusCode::NOT_FOUND, "the device was not found").into_response()
    }
    let gateway = Gateway::answering(missing).await;

    let connection = gateway.provider().connection(&gateway.account).await;

    assert_eq!(connection, Err(ProviderError::Status(404)));
}
