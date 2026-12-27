use crate::admin_harness::Answer;

pub fn assert_writers_disable_themselves(page: &Answer, path: &str) {
    let writers = page
        .body
        .split('<')
        .filter(|tag| tag.starts_with("form ") || tag.starts_with("button "))
        .filter(|tag| tag.contains("hx-post=") && !tag.contains(r#"hx-post="/logout""#));
    let mut found = 0;
    for tag in writers {
        found += 1;
        assert!(tag.contains("hx-disabled-elt="), "{path}: {tag}");
    }
    assert!(found > 0, "{path}");
}
