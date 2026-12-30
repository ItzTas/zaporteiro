use axum::http::StatusCode;
use serde_json::{Value, json};

pub const GROUP: &str = "120363000000000000@g.us";
pub const OTHER_GROUP: &str = "120363000000000001@g.us";
pub const PHONE: &str = "5500000000000@s.whatsapp.net";
pub const OTHER_PHONE: &str = "5500000000001@s.whatsapp.net";
pub const LID: &str = "100000000000000@lid";
pub const TOKEN: &str = "alpha-token";

pub fn success(data: Value) -> (StatusCode, String) {
    let body = json!({"code": 200, "success": true, "data": data});
    (StatusCode::OK, body.to_string())
}

pub fn group(id: &str) -> Value {
    json!({
        "JID": id,
        "Name": "Team",
        "Topic": "Plans",
        "IsLocked": true,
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

fn reacted(body: &str) -> (StatusCode, String) {
    let request: Value = serde_json::from_str(body).unwrap();
    let target = request["Id"].as_str().unwrap();
    let id = target.strip_prefix("me:").unwrap_or(target);
    success(json!({"Details": "Sent", "Timestamp": 1700000000, "Id": id}))
}

pub fn wuzapi(path: &str, body: &str) -> (StatusCode, String) {
    match path {
        "/api/group/info" => success(group(GROUP)),
        "/api/group/list" => success(json!({"Groups": [group(GROUP), group(OTHER_GROUP)]})),
        "/api/user/info" => success(json!({"Users": {PHONE: {"Status": "Busy", "LID": LID}}})),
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

pub fn failing(_path: &str, _body: &str) -> (StatusCode, String) {
    let error = "leaked provider-token 5500000000000 hello there";
    let body = json!({"code": 500, "success": false, "error": error});
    (StatusCode::INTERNAL_SERVER_ERROR, body.to_string())
}

pub fn refusing(path: &str, body: &str) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, failing(path, body).1)
}
