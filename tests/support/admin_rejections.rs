use axum::http::StatusCode;

use crate::admin_harness::Answer;

pub fn assert_scrolls_to_the_rejection(answer: &Answer, path: &str, form: &str) {
    assert_eq!(answer.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
    assert_eq!(
        answer.header("hx-reswap"),
        format!("outerHTML show:#{form}-rejected:top"),
        "{path}"
    );
    let message = format!(r#"id="{form}-rejected""#);
    assert_eq!(answer.body.matches(&message).count(), 1, "{path}");
}
