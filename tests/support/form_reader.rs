use crate::unescape::unescaped;

pub fn attribute(tag: &str, name: &str) -> Option<String> {
    let (_, rest) = tag.split_once(&format!(r#" {name}=""#))?;
    rest.split('"').next().map(unescaped)
}

pub fn forms(body: &str) -> Vec<&str> {
    body.match_indices("<form ")
        .map(|(at, _)| body[at..].split("</form>").next().unwrap())
        .collect()
}
