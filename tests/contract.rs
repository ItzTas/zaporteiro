use pbjson_types::Timestamp;
use serde_json::Value;
use serde_json::value::RawValue;
use zaporteiro::contract::delivery_json;
use zaporteiro::contract::v1::{Chat, ChatKind, Delivery, Event, Message, event};

fn sample_delivery() -> Delivery {
    Delivery {
        delivery_id: "d-1".to_owned(),
        schema_version: 1,
        account_id: "main".to_owned(),
        provider: "wuzapi".to_owned(),
        received_at: Some(Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        event: Some(Event {
            chat: Some(Chat {
                id: "120363000000000000@g.us".to_owned(),
                kind: ChatKind::Group.into(),
            }),
            message_id: "m-1".to_owned(),
            timestamp: Some(Timestamp {
                seconds: 1_700_000_060,
                nanos: 0,
            }),
            kind: Some(event::Kind::Message(Message {
                text: "hello".to_owned(),
                ..Message::default()
            })),
            ..Event::default()
        }),
    }
}

fn rfc3339(value: &Value) -> i64 {
    value
        .as_str()
        .unwrap()
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_second()
}

#[test]
fn delivery_uses_protobuf_json_names() {
    let json = delivery_json(&sample_delivery(), None).unwrap();

    let value: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["accountId"], "main");
    assert_eq!(value["schemaVersion"], 1);
    assert_eq!(rfc3339(&value["receivedAt"]), 1_700_000_000);
    assert_eq!(value["event"]["chat"]["kind"], "CHAT_KIND_GROUP");
    assert_eq!(value["event"]["messageId"], "m-1");
    assert_eq!(rfc3339(&value["event"]["timestamp"]), 1_700_000_060);
    assert_eq!(value["event"]["message"]["text"], "hello");
}

#[test]
fn raw_is_spliced_verbatim() {
    let raw = RawValue::from_string(r#"{"id":12345678901234567890,"b":1}"#.to_owned()).unwrap();

    let json = delivery_json(&sample_delivery(), Some(&raw)).unwrap();

    assert!(json.contains(r#""raw":{"id":12345678901234567890,"b":1}"#));
}

#[test]
fn delivery_without_raw_has_no_raw_key() {
    let json = delivery_json(&sample_delivery(), None).unwrap();

    let value: Value = serde_json::from_str(&json).unwrap();
    assert!(value.get("raw").is_none());
}

#[test]
fn delivery_with_unknown_enum_value_is_an_error() {
    let mut delivery = sample_delivery();
    delivery.event.as_mut().unwrap().chat.as_mut().unwrap().kind = 999;

    let result = delivery_json(&delivery, None);

    assert!(result.is_err());
}
