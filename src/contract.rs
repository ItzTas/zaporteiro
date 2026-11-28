use serde::Serialize;
use serde_json::value::RawValue;

use self::v1::Delivery;

#[rustfmt::skip]
#[path = "generated/zaporteiro.v1.rs"]
pub mod v1;

#[derive(Serialize)]
struct DeliveryBody<'a> {
    #[serde(flatten)]
    delivery: &'a Delivery,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<&'a RawValue>,
}

pub fn delivery_json(delivery: &Delivery, raw: Option<&RawValue>) -> String {
    serde_json::to_string(&DeliveryBody { delivery, raw }).expect("a delivery serializes to JSON")
}
