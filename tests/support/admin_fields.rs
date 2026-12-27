use crate::admin_harness::Answer;

pub fn assert_field_error(answer: &Answer, path: &str, field: &str, message: &str) {
    let prefix = match path {
        "/accounts" | "/bots" => "new",
        "/accounts/main" => "edit-main_form",
        _ => "edit",
    };
    let error = format!("{prefix}-{field}-error");
    let control = format!(r#"id="{prefix}-{field}" name="{field}""#);
    let tag = answer
        .body
        .split('<')
        .find(|tag| tag.contains(&control))
        .unwrap_or_else(|| panic!("{path} has a {field} field: {}", answer.body));
    assert!(
        tag.contains(&format!(r#"aria-describedby="{error}""#)),
        "{path} {field}: {tag}"
    );
    assert!(
        answer
            .body
            .contains(&format!(r#"<p class="error" id="{error}">{message}</p>"#)),
        "{path} {field}: {message}: {}",
        answer.body
    );
}
