#[path = "support/gowa.rs"]
mod gowa;

use jiff::ToSpan;
use serde_json::{Value, json};
use zaporteiro::contract::v1::{self, event::Kind};
use zaporteiro::envelope::{AccountEventKind, Envelope, EventKind};
use zaporteiro::identity::LidPhone;
use zaporteiro::provider::WebhookError;
use zaporteiro::secret::Secret;

use gowa::{GROUP, LID, MESSAGE, OWN, PHONE, account, body, deliver, message, received_at};

const TARGET: &str = "3EB000000000000000BB";

async fn event(body: &str) -> Envelope {
    let account = account("http://gowa.invalid/".parse().unwrap());
    let secret = account.webhook_secret.clone();
    let mut envelopes = deliver(&account, body, received_at(), &secret)
        .await
        .unwrap();
    assert_eq!(envelopes.len(), 1);
    envelopes.remove(0)
}

fn text() -> String {
    body("message", message(json!({"conversation": "hello there"})))
}

fn change(payload: Kind) -> v1::GroupChange {
    let Kind::GroupChange(change) = payload else {
        panic!("not a group change: {payload:?}");
    };
    change
}

#[tokio::test]
async fn a_text_becomes_a_message_with_its_sender_and_chat() {
    let body = text();

    let envelope = event(&body).await;

    let event = &envelope.event;
    assert_eq!(event.chat.as_ref().unwrap().id, GROUP);
    assert_eq!(event.message_id, MESSAGE);
    assert_eq!(event.timestamp.as_ref().unwrap().seconds, 1_767_323_045);
    assert_eq!(
        event.sender,
        Some(v1::Sender {
            id: PHONE.to_owned(),
            push_name: "Example".to_owned(),
            lid: LID.to_owned(),
        })
    );
    assert!(!envelope.from_me);
    assert_eq!(envelope.kind, EventKind::Message);
    assert_eq!(envelope.text.as_deref(), Some("hello there"));
    assert_eq!(envelope.pairs, [LidPhone::new(LID, PHONE).unwrap()]);
    assert_eq!(envelope.raw.get(), body);
}

#[tokio::test]
async fn a_webhook_needs_a_fresh_signature_made_with_the_secret_of_the_account() {
    let account = account("http://gowa.invalid/".parse().unwrap());
    let secret = account.webhook_secret.clone();
    let other = Secret::new("other-secret".to_owned());
    let body = text();
    let bad = Err(WebhookError::BadSignature);

    for (sent_at, secret, accepted) in [
        (received_at() - 5.minutes(), &secret, true),
        (received_at() + 5.minutes(), &secret, true),
        (received_at() - 301.seconds(), &secret, false),
        (received_at() + 301.seconds(), &secret, false),
        (received_at(), &other, false),
    ] {
        let delivered = deliver(&account, &body, sent_at, secret).await;
        assert_eq!(delivered.is_ok(), accepted, "{sent_at}");
        if !accepted {
            assert_eq!(delivered.map(|_| ()), bad, "{sent_at}");
        }
    }
}

#[tokio::test]
async fn an_event_that_is_not_of_the_device_or_has_no_raw_message_says_why() {
    let account = account("http://gowa.invalid/".parse().unwrap());
    let raw_missing = body("message", json!({"chat_id": GROUP, "body": "hello"}));
    let mut other_device: Value = serde_json::from_str(&text()).unwrap();
    other_device["device_id"] = "other".into();
    let mut no_device = other_device.clone();
    no_device.as_object_mut().unwrap().remove("device_id");

    for (body, reason) in [
        (raw_missing, "WHATSAPP_WEBHOOK_INCLUDE_RAW"),
        (other_device.to_string(), "device"),
        (no_device.to_string(), "device"),
    ] {
        let refused = deliver(&account, &body, received_at(), &account.webhook_secret).await;
        let Err(WebhookError::Unparseable(why)) = refused else {
            panic!("the event was accepted: {body}");
        };
        assert!(why.contains(reason), "{why}");
    }
}

#[tokio::test]
async fn reactions_deletions_and_edits_name_their_target() {
    let key = json!({"ID": TARGET, "remoteJID": GROUP});
    let edited = json!({"extendedTextMessage": {"text": "new text"}});
    for (name, content, expected) in [
        (
            "message.reaction",
            json!({"reactionMessage": {"key": key, "text": "👍"}}),
            Kind::Reaction(v1::Reaction {
                target_message_id: TARGET.to_owned(),
                emoji: "👍".to_owned(),
            }),
        ),
        (
            "message.revoked",
            json!({"protocolMessage": {"key": key, "type": "REVOKE"}}),
            Kind::MessageDelete(v1::MessageDelete {
                target_message_id: TARGET.to_owned(),
            }),
        ),
        (
            "message.edited",
            json!({"protocolMessage": {
                "key": key,
                "type": "MESSAGE_EDIT",
                "editedMessage": edited
            }}),
            Kind::MessageEdit(v1::MessageEdit {
                target_message_id: TARGET.to_owned(),
                text: "new text".to_owned(),
            }),
        ),
    ] {
        let envelope = event(&body(name, message(content))).await;
        assert_eq!(envelope.event.kind, Some(expected), "{name}");
    }
}

#[tokio::test]
async fn a_poll_vote_lists_what_was_picked_when_gowa_could_read_it() {
    let update = json!({"pollUpdateMessage": {"pollCreationMessageKey": {"ID": TARGET}}});
    let with_poll = |poll: Value| {
        let mut payload = message(update.clone());
        payload["poll"] = poll;
        body("message", payload)
    };
    let read = with_poll(json!({
        "type": "vote",
        "poll_id": TARGET,
        "selected_options": ["Yes"],
        "selected_option_hashes": ["00ff10"],
        "resolution_status": "resolved"
    }));
    let emptied = with_poll(json!({
        "type": "vote",
        "poll_id": TARGET,
        "selected_options": [],
        "selected_option_hashes": []
    }));
    let unread = with_poll(json!({"type": "vote", "poll_id": TARGET}));

    let vote = |options: &[&str], hashes: &[&str]| {
        let owned = |texts: &[&str]| texts.iter().map(|&text| text.to_owned()).collect();
        Kind::PollVote(v1::PollVote {
            poll_message_id: TARGET.to_owned(),
            options: owned(options),
            option_hashes: owned(hashes),
        })
    };
    assert_eq!(
        event(&read).await.event.kind,
        Some(vote(&["Yes"], &["AP8Q"]))
    );
    assert_eq!(event(&emptied).await.event.kind, Some(vote(&[], &[])));
    assert_eq!(event(&unread).await.kind, EventKind::Other);
}

#[tokio::test]
async fn a_receipt_says_what_happened_to_which_messages() {
    let receipt = |kind: &str, from: &str| {
        let payload = json!({
            "ids": [MESSAGE],
            "chat_id": PHONE,
            "chat_lid": LID,
            "from": from,
            "receipt_type": kind
        });
        body("message.ack", payload)
    };
    for (name, kind) in [
        ("delivered", v1::ReceiptKind::Delivered),
        ("read", v1::ReceiptKind::Read),
        ("read-self", v1::ReceiptKind::Read),
        ("played", v1::ReceiptKind::Played),
        ("played-self", v1::ReceiptKind::Played),
    ] {
        let envelope = event(&receipt(name, PHONE)).await;
        let expected = v1::Receipt {
            kind: kind as i32,
            message_ids: vec![MESSAGE.to_owned()],
        };
        assert_eq!(envelope.event.kind, Some(Kind::Receipt(expected)), "{name}");
        assert_eq!(envelope.event.timestamp.unwrap().seconds, 1_767_323_045);
        assert_eq!(envelope.pairs, [LidPhone::new(LID, PHONE).unwrap()]);
        assert!(!envelope.from_me);
    }
    assert!(event(&receipt("read-self", OWN)).await.from_me);
    assert_eq!(event(&receipt("retry", PHONE)).await.kind, EventKind::Other);
}

#[tokio::test]
async fn a_typing_notice_becomes_a_presence() {
    for (state, media, expected) in [
        ("composing", "", v1::PresenceState::Composing),
        ("composing", "audio", v1::PresenceState::Recording),
        ("paused", "", v1::PresenceState::Paused),
    ] {
        let payload = json!({
            "from": PHONE,
            "from_lid": LID,
            "chat_id": GROUP,
            "state": state,
            "media": media,
            "is_group": true
        });
        let envelope = event(&body("chat_presence", payload)).await;
        let presence = v1::Presence {
            state: expected as i32,
        };
        assert_eq!(envelope.event.kind, Some(Kind::Presence(presence)));
        assert_eq!(envelope.event.sender.unwrap().id, PHONE);
        assert_eq!(envelope.pairs, [LidPhone::new(LID, PHONE).unwrap()]);
    }
}

#[tokio::test]
async fn a_change_of_members_names_who_it_touched() {
    let people = || vec![PHONE.to_owned()];
    let empty = v1::GroupChange::default;
    for (name, expected) in [
        (
            "join",
            v1::GroupChange {
                added: people(),
                ..empty()
            },
        ),
        (
            "leave",
            v1::GroupChange {
                removed: people(),
                ..empty()
            },
        ),
        (
            "promote",
            v1::GroupChange {
                promoted: people(),
                ..empty()
            },
        ),
        (
            "demote",
            v1::GroupChange {
                demoted: people(),
                ..empty()
            },
        ),
    ] {
        let payload = json!({"chat_id": GROUP, "type": name, "jids": [PHONE]});
        let envelope = event(&body("group.participants", payload)).await;
        assert_eq!(envelope.event.sender, None);
        assert_eq!(change(envelope.event.kind.unwrap()), expected, "{name}");
    }
}

#[tokio::test]
async fn a_change_of_the_group_carries_its_new_name_or_description() {
    let payload = json!({
        "chat_id": GROUP,
        "changes": ["name", "topic"],
        "name": "New name",
        "topic": "New description",
        "changed_by": PHONE
    });
    let locked = json!({"chat_id": GROUP, "changes": ["locked"], "locked": true});

    let envelope = event(&body("group.info", payload)).await;

    assert_eq!(envelope.event.sender.unwrap().id, PHONE);
    let expected = v1::GroupChange {
        subject: "New name".to_owned(),
        description: "New description".to_owned(),
        ..v1::GroupChange::default()
    };
    assert_eq!(change(envelope.event.kind.unwrap()), expected);
    let locked = event(&body("group.info", locked)).await;
    assert_eq!(locked.kind, EventKind::Other);
}

#[tokio::test]
async fn a_change_of_the_connection_is_an_event_of_the_account() {
    for (name, kind) in [
        ("device.connected", AccountEventKind::Connected),
        ("device.disconnected", AccountEventKind::Disconnected),
        ("device.logged_out", AccountEventKind::LoggedOut),
    ] {
        let envelope = event(&body(name, json!({}))).await;
        assert_eq!(envelope.account_kind, Some(kind), "{name}");
        assert_eq!(envelope.chat, None);
    }
}

#[tokio::test]
async fn an_event_the_contract_does_not_have_keeps_its_type_and_chat() {
    let envelope = event(&body("message.deleted", json!({"chat_id": GROUP}))).await;

    let other = v1::Other {
        r#type: "message.deleted".to_owned(),
    };
    assert_eq!(envelope.event.kind, Some(Kind::Other(other)));
    assert_eq!(envelope.chat.unwrap().0, GROUP);
}
