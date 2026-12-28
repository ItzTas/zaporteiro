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
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, StatusCode};
use serde_json::{Value, json};
use tokio::time::timeout;
use tower::ServiceExt;
use zaporteiro::identity::LidPhone;
use zaporteiro::model::{AccountId, BotId};
use zaporteiro::provider::wuzapi::Limits;
use zaporteiro::rules::{ChatMatcher, RawOperation, RawPermission};

use fixtures::{
    GROUP, LID, OTHER_GROUP, OTHER_PHONE, PHONE, TOKEN, failing, group, refusing, success, wuzapi,
};
use harness::{Answer, BOUND, Harness, LIMITS};
use held_provider::holding_answers;
use log_capture::{capture_logs, logged};
use raw_client::{Client, Server};

const API_LIMIT: usize = 64 * 1024 * 1024;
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
        (short, long, Method::POST, "/chat/send/text"),
        (short, long, Method::POST, "/chat/send/contact"),
        (long, short, Method::POST, "/chat/send/image"),
        (long, short, Method::POST, "/chat/downloadimage"),
        (long, short, Method::GET, "/group/list"),
    ];

    for (command, slow, method, path) in cases {
        let never = |_: &str, _: &str| pending();
        let Some(mut h) = Harness::serving(
            never,
            Limits {
                command,
                slow,
                ..LIMITS
            },
        )
        .await
        else {
            return;
        };
        h.grant(GROUP).await;
        h.permit(&[&format!("{method} {path}")]).await;

        let answer = h.raw(method.clone(), path, &body).await;

        assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{path}");
        assert_eq!(
            answer.json()["message"],
            "the provider call failed: timeout"
        );
        h.received(method, path);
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

async fn raw_client(server: Server, path: &str, length: Option<usize>) -> Client {
    let authorization = format!("Bearer {TOKEN}");
    let headers = [("authorization", authorization.as_str())];
    let target = format!("/v1/accounts/main/raw{path}");
    server.post(&target, &headers, length).await
}

async fn raw_call_waiting_for_its_body() -> Option<(Harness, Client)> {
    let h = Harness::permitted(&[SEND_TEXT]).await?;
    let server = Server::start(h.app.clone()).await;
    let mut client = raw_client(server, "/chat/send/text", None).await;
    client.admitted().await;
    Some((h, client))
}

async fn raw_refused_once_its_body_arrives(
    (mut h, mut client): (Harness, Client),
    status: u16,
    code: &str,
) {
    h.reload().await;

    client
        .finish(&json!({"Phone": GROUP, "Body": "hello there"}).to_string())
        .await;

    let (actual, body) = client.answer().await;
    assert_eq!(actual, status, "{body}");
    let error: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(error["code"], code);
    h.saw_nothing();
}

#[tokio::test]
async fn a_bot_disabled_while_its_raw_call_arrives_is_401() {
    let Some((h, client)) = raw_call_waiting_for_its_body().await else {
        return;
    };

    h.disable_bot().await;

    let code = "COMMAND_ERROR_CODE_UNAUTHENTICATED";
    raw_refused_once_its_body_arrives((h, client), 401, code).await;
}

#[tokio::test]
async fn a_token_rotated_while_its_raw_call_arrives_is_401() {
    let Some((h, client)) = raw_call_waiting_for_its_body().await else {
        return;
    };

    h.rotate_token().await;

    let code = "COMMAND_ERROR_CODE_UNAUTHENTICATED";
    raw_refused_once_its_body_arrives((h, client), 401, code).await;
}

#[tokio::test]
async fn a_grant_removed_while_its_raw_call_arrives_is_403() {
    let Some((h, client)) = raw_call_waiting_for_its_body().await else {
        return;
    };

    h.remove_grant(GROUP).await;

    let code = "COMMAND_ERROR_CODE_NOT_GRANTED";
    raw_refused_once_its_body_arrives((h, client), 403, code).await;
}

#[tokio::test]
async fn a_permission_removed_while_its_raw_call_arrives_is_403() {
    let Some((h, client)) = raw_call_waiting_for_its_body().await else {
        return;
    };

    h.permit(&[]).await;

    let code = "COMMAND_ERROR_CODE_NOT_GRANTED";
    raw_refused_once_its_body_arrives((h, client), 403, code).await;
}

#[tokio::test]
async fn an_account_disabled_while_its_raw_call_arrives_is_404() {
    let Some((h, client)) = raw_call_waiting_for_its_body().await else {
        return;
    };

    h.disable_account().await;

    let code = "COMMAND_ERROR_CODE_UNKNOWN_ACCOUNT";
    raw_refused_once_its_body_arrives((h, client), 404, code).await;
}

#[tokio::test]
async fn a_raw_call_holds_the_budget_until_wuzapi_answers() {
    let Some((h, release)) = holding_answers().await else {
        return;
    };
    h.grant(GROUP).await;
    h.permit(&[SEND_TEXT]).await;
    let server = Server::start(h.app.clone()).await;
    tokio::time::pause();
    let body = json!({"Phone": GROUP, "Body": "hello there"}).to_string();
    let mut first = raw_client(server, "/chat/send/text", None).await;
    first.admitted().await;
    first.finish(&body).await;
    let rest = API_LIMIT - body.len();
    let mut second = raw_client(server, "/chat/send/text", Some(rest + 1)).await;
    second.waiting().await;
    let mut unpermitted = raw_client(server, "/chat/send/image", Some(1)).await;
    assert_eq!(unpermitted.answer().await.0, 403);

    release.add_permits(1);

    assert_eq!(first.answer().await.0, 200);
    second.admitted().await;
}

#[tokio::test]
async fn raw_answer_over_the_limit_is_502() {
    let limits = Limits {
        answer_bytes: 64,
        ..LIMITS
    };
    let long = |_: &str, _: &str| ready(success(json!({"Id": "x".repeat(64)})));
    let Some(mut h) = Harness::serving(long, limits).await else {
        return;
    };
    h.grant(GROUP).await;
    h.permit(&[SEND_TEXT]).await;
    let body = json!({"Phone": GROUP, "Body": "hello there"}).to_string();

    let answer = h.raw_post("/chat/send/text", &body).await;

    assert_eq!(answer.status, StatusCode::BAD_GATEWAY, "{}", answer.body);
    assert_eq!(answer.json()["code"], "COMMAND_ERROR_CODE_PROVIDER_ERROR");
    assert_eq!(
        answer.json()["message"],
        "the provider call failed: response too large"
    );
    h.posted("/chat/send/text");
}
