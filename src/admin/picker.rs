use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;

use crate::identity::LidMap;
use crate::model::{Account, AccountId, ChatId, ChatKind};

use super::chat_choice::ChatChoice;
use super::chats::{self, Group, Groups, listed};
use super::people;
use super::{Admin, AdminError, render};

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
    let (_, names) = load_names(&admin, &AccountId(id)).await?;
    let mut choice = ChatChoice::default();
    for (name, value) in pairs {
        choice.take(&name, value);
    }
    let current = choice.chat;
    let fragment = ChatsFragment {
        prefix: "route",
        picker: picker(current, Some(names)),
    };
    render(StatusCode::OK, &fragment)
}

pub(super) async fn load_names(
    admin: &Admin,
    id: &AccountId,
) -> Result<(Account, Groups), AdminError> {
    let slot = admin.chats().of(id);
    let account = admin.gate().account(id).await?;
    let provider = admin.gate().provider(account.provider);
    let names = slot
        .load(|| admin.gate().now(), chats::fetch(provider, &account))
        .await;
    Ok((account, names))
}

pub(super) fn cached_names(admin: &Admin, account: &AccountId) -> Option<Groups> {
    admin.chats().of(account).cached(admin.gate().now())
}

pub(super) fn picker(current: String, names: Option<Groups>) -> Picker {
    let mut options: Vec<(String, String)> = listed(&names)
        .iter()
        .map(|group| {
            let id = group.id.0.clone();
            let label = match group.name.is_empty() {
                true => id.clone(),
                false => format!("{} ({id})", group.name),
            };
            (id, label)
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

pub(super) fn chat_title(chat: &ChatId, groups: &[Group], lids: &LidMap) -> String {
    match chat.kind() {
        ChatKind::Group => groups
            .iter()
            .find(|group| group.id == *chat && !group.name.is_empty())
            .map_or_else(|| "Group".to_owned(), |group| group.name.clone()),
        ChatKind::Direct => {
            let shown = people::shown(chat, lids);
            match shown == chat.0 {
                true => "Direct chat".to_owned(),
                false => shown,
            }
        }
        ChatKind::Other => "Chat".to_owned(),
    }
}
