use reqwest::Url;

pub(super) fn id_error(id: &str, taken: bool, exists: &'static str) -> Option<&'static str> {
    let allowed = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    if !(1..=40).contains(&id.len()) || !id.bytes().all(allowed) {
        return Some("Use 1 to 40 lowercase letters, digits or hyphens.");
    }
    taken.then_some(exists)
}

pub(super) struct Choice {
    pub(super) value: &'static str,
    pub(super) label: &'static str,
    pub(super) chosen: bool,
}

pub(super) fn http_url(typed: &str) -> Result<Url, &'static str> {
    let url = Url::parse(typed)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .ok_or("Enter an http or https URL, such as http://my-service:8080.")?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Remove the user name and password from the URL.");
    }
    Ok(url)
}

pub(super) fn name(typed: &str) -> Result<String, &'static str> {
    let name = typed.trim();
    if !(1..=80).contains(&name.chars().count()) || name.chars().any(char::is_control) {
        return Err("Enter a name of 1 to 80 characters, without control characters.");
    }
    Ok(name.to_owned())
}
