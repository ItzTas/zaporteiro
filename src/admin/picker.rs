use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;

use crate::model::AccountId;

use super::chat_choice::ChatChoice;
use super::chats::{Group, Groups, listed, load_names};
use super::{Admin, AdminError, error_page, render};

const PREFIXES: [&str; 3] = ["route", "grant", "direct"];

pub(super) struct Picker {
    pub(super) current: String,
    pub(super) options: Vec<(String, String)>,
    pub(super) loading: bool,
    pub(super) failed: bool,
}

#[derive(Template)]
#[template(path = "chats.html")]
struct ChatsFragment {
    prefix: &'static str,
    picker: Picker,
}

pub(super) async fn options(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, AdminError> {
    let mut choice = ChatChoice::default();
    let mut prefix = None;
    for (name, value) in pairs {
        if name == "prefix" {
            prefix = PREFIXES.into_iter().find(|known| *known == value);
            continue;
        }
        choice.take(&name, value);
    }
    let Some(prefix) = prefix else {
        let message = "Unknown chat list. Reload the page.";
        return Ok(error_page(StatusCode::BAD_REQUEST, message));
    };
    let (_, names) = load_names(&admin, &AccountId(id)).await?;
    let fragment = ChatsFragment {
        prefix,
        picker: picker(choice.chat, Some(names)),
    };
    render(StatusCode::OK, &fragment)
}

pub(super) fn picker(current: String, names: Option<Groups>) -> Picker {
    let groups = listed(&names);
    let mut holders: HashMap<&str, usize> = HashMap::new();
    for group in groups {
        *holders.entry(&group.name).or_default() += 1;
    }
    let mut options: Vec<(String, String)> = groups
        .iter()
        .map(|group| {
            (
                group.id.0.clone(),
                label(group, holders[group.name.as_str()]),
            )
        })
        .collect();
    let listed = options.iter().any(|(id, _)| *id == current);
    if !current.is_empty() && !listed {
        options.push((current.clone(), current.clone()));
    }
    Picker {
        current,
        options,
        loading: names.is_none(),
        failed: matches!(names, Some(Groups::Failed)),
    }
}

fn label(group: &Group, holders: usize) -> String {
    let (name, id) = (&group.name, &group.id.0);
    if name.is_empty() {
        return id.clone();
    }
    if holders > 1 {
        return format!("{name} ({id}), another group has this name");
    }
    format!("{name} ({id})")
}
