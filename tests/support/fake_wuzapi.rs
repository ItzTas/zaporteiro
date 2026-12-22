use std::fs;

use axum::body::Body;
use axum::http::Request;
use serde_json::Value;
use zaporteiro::crypto::sign;
use zaporteiro::secret::Secret;

pub fn fixture_body(name: &str) -> String {
    let path = format!("{}/testdata/wuzapi/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let captured: Value =
        serde_json::from_str(&fs::read_to_string(path).expect("read the fixture"))
            .expect("parse the fixture");
    captured["body"]
        .as_str()
        .expect("the fixture carries its raw body")
        .to_owned()
}

pub fn signed_webhook(account: &str, secret: &Secret, body: &str) -> Request<Body> {
    webhook(account, Some(&sign(secret, body.as_bytes())), body)
}

pub fn webhook(account: &str, signature: Option<&str>, body: &str) -> Request<Body> {
    let mut request = Request::post(format!("/webhooks/{account}"));
    if let Some(signature) = signature {
        request = request.header("x-hmac-signature", signature);
    }
    request
        .body(Body::from(body.to_owned()))
        .expect("build the webhook request")
}
