pub fn unescaped(text: &str) -> String {
    [
        ("&#34;", "\""),
        ("&#39;", "'"),
        ("&#60;", "<"),
        ("&#62;", ">"),
        ("&#38;", "&"),
    ]
    .iter()
    .fold(text.to_owned(), |text, (entity, plain)| {
        text.replace(entity, plain)
    })
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let (_, rest) = tag.split_once(&format!(r#" {name}=""#))?;
    rest.split('"').next().map(unescaped)
}

fn has_flag(tag: &str, flag: &str) -> bool {
    let tag = tag.split('>').next().unwrap();
    tag.split_whitespace().any(|part| part == flag)
}

pub fn submitted(body: &str) -> Vec<(String, String)> {
    let (_, form) = body
        .split_once(r#"<form id="route-form""#)
        .unwrap_or_else(|| panic!("the page has the route form: {body}"));
    let form = form.split("</form>").next().unwrap();
    let mut fields = Vec::new();
    let mut select: Option<(String, Vec<(String, bool)>)> = None;
    for tag in form.split('<') {
        let name = attribute(tag, "name");
        if tag.starts_with("input ") {
            let kind = attribute(tag, "type").unwrap_or_default();
            let ticked = matches!(kind.as_str(), "checkbox" | "radio");
            if ticked && !has_flag(tag, "checked") {
                continue;
            }
            let value = attribute(tag, "value").unwrap_or_else(|| match ticked {
                true => "on".to_owned(),
                false => String::new(),
            });
            fields.push((name.unwrap(), value));
        } else if tag.starts_with("textarea ") {
            let (_, content) = tag.split_once('>').unwrap();
            fields.push((name.unwrap(), unescaped(content)));
        } else if tag.starts_with("select ") {
            select = Some((name.unwrap(), Vec::new()));
        } else if tag.starts_with("option ") {
            let (_, options) = select.as_mut().unwrap();
            options.push((attribute(tag, "value").unwrap(), has_flag(tag, "selected")));
        } else if tag.starts_with("/select") {
            let (name, options) = select.take().unwrap();
            let chosen = options
                .iter()
                .find(|(_, selected)| *selected)
                .or(options.first());
            fields.push((name, chosen.unwrap().0.clone()));
        }
    }
    fields
}

pub fn borrowed(fields: &[(String, String)]) -> Vec<(&str, &str)> {
    fields
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

pub fn values(fields: &[(String, String)], wanted: &str) -> Vec<String> {
    fields
        .iter()
        .filter(|(name, _)| name == wanted)
        .map(|(_, value)| value.clone())
        .collect()
}
