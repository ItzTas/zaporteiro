use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use jiff::Timestamp;

use crate::direct::{DirectPermission, DirectSession};
use crate::identity::LidMap;
use crate::model::{Account, Bot, ChatId, ChatKind};

use super::chats::{Group, Groups, cached_names, chat_title, listed, load_names};
use super::gate::Writer;
use super::grants::{Key, Place, place};
use super::moment::Moment;
use super::people;
use super::picker::{Picker, picker};
use super::{Admin, AdminError, Frame, SectionPage, rejected_section, render, saved_section};

const OFFERED_MINUTES: &str = "120";
const LONGEST_MINUTES: u16 = 24 * 60;

pub(super) struct Permitted {
    pub(super) title: String,
    pub(super) group: String,
    pub(super) minutes: u16,
}

pub(super) struct Open {
    pub(super) name: String,
    pub(super) title: String,
    pub(super) group: String,
    pub(super) people: Vec<String>,
    pub(super) end: Moment,
}

#[derive(Default, PartialEq)]
pub(super) struct Errors {
    pub(super) chat: Option<&'static str>,
    pub(super) chat_typed: Option<&'static str>,
    pub(super) minutes: Option<&'static str>,
}

pub(super) struct DirectForm {
    pub(super) prefix: &'static str,
    pub(super) chat: String,
    pub(super) chat_typed: String,
    pub(super) minutes: String,
    pub(super) errors: Errors,
}

pub(super) struct DirectSection {
    pub(super) account: String,
    pub(super) bot: String,
    pub(super) permitted: Vec<Permitted>,
    pub(super) open: Vec<Open>,
    pub(super) loading: bool,
    pub(super) failed: bool,
    pub(super) picker: Picker,
    pub(super) form: DirectForm,
}

#[derive(Template)]
#[template(path = "direct.html")]
struct WholeSection {
    frame: Frame,
    direct: DirectSection,
}

#[derive(Template)]
#[template(path = "direct_shown.html")]
struct ShownPart {
    frame: Frame,
    direct: DirectSection,
}

impl SectionPage for WholeSection {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.render()
    }
}

impl SectionPage for ShownPart {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.render()
    }
}

impl DirectForm {
    pub(super) fn new() -> Self {
        Self {
            prefix: "direct",
            chat: String::new(),
            chat_typed: String::new(),
            minutes: OFFERED_MINUTES.to_owned(),
            errors: Errors::default(),
        }
    }

    fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        let mut form = Self {
            minutes: String::new(),
            ..Self::new()
        };
        for (name, value) in pairs {
            match name.as_str() {
                "chat" => form.chat = value,
                "chat_typed" => form.chat_typed = value,
                "minutes" => form.minutes = value,
                _ => {}
            }
        }
        form
    }

    fn check(&self) -> Result<(ChatId, u16), Errors> {
        match (self.group(), self.limit()) {
            (Ok(group), Some(minutes)) => Ok((group, minutes)),
            (group, minutes) => Err(Errors {
                minutes: minutes
                    .is_none()
                    .then_some("Enter a whole number of minutes, from 1 to 1440."),
                ..group.err().unwrap_or_default()
            }),
        }
    }

    fn group(&self) -> Result<ChatId, Errors> {
        let of_the_list = |problem| Errors {
            chat: Some(problem),
            ..Errors::default()
        };
        let of_the_text = |problem| Errors {
            chat_typed: Some(problem),
            ..Errors::default()
        };
        match (self.chat.as_str(), self.chat_typed.trim()) {
            ("", "") => Err(of_the_list("Choose a group, or type its id.")),
            ("", typed) => group_id(typed).ok_or_else(|| {
                of_the_text("Type a complete group id, such as 120363000000000000@g.us.")
            }),
            (chosen, "") => {
                group_id(chosen).ok_or_else(|| of_the_list("Choose a group from the list."))
            }
            _ => Err(of_the_text("Choose a group or type an id, not both.")),
        }
    }

    fn limit(&self) -> Option<u16> {
        let minutes = self.minutes.trim().parse().ok()?;
        (1..=LONGEST_MINUTES).contains(&minutes).then_some(minutes)
    }
}

fn group_id(text: &str) -> Option<ChatId> {
    let id = ChatId(text.to_owned());
    (id.kind() == ChatKind::Group && id.is_canonical()).then_some(id)
}

pub(super) fn permitted<'a>(
    account: &Account,
    bot: &Bot,
    permissions: &'a [DirectPermission],
) -> impl Iterator<Item = &'a DirectPermission> {
    permissions
        .iter()
        .filter(|permission| permission.account == account.id && permission.bot == bot.id)
}

pub(super) async fn section(
    admin: &Admin,
    place: &Place,
    names: Option<Groups>,
    form: DirectForm,
) -> Result<DirectSection, AdminError> {
    let gate = admin.gate();
    let (permissions, sessions) =
        tokio::try_join!(gate.direct_permissions(), gate.direct_sessions())?;
    let Place { account, bot } = place;
    let now = gate.now();
    let groups = listed(&names);
    let running = sessions.iter().filter(|session| {
        session.account == account.id && session.bot == bot.id && now < session.expires_at
    });
    let (permitted, open) = gate.lids(&account.id, |lids| {
        let permitted = permitted(account, bot, &permissions).map(|permission| Permitted {
            title: chat_title(&permission.group, groups, lids),
            group: permission.group.0.clone(),
            minutes: permission.minutes,
        });
        let open = running.map(|session| open(session, groups, lids, now));
        (permitted.collect(), open.collect())
    });
    Ok(DirectSection {
        account: account.id.0.clone(),
        bot: bot.id.0.clone(),
        permitted,
        open,
        loading: names.is_none(),
        failed: matches!(names, Some(Groups::Failed)),
        picker: picker(form.chat.clone(), names),
        form,
    })
}

fn open(session: &DirectSession, groups: &[Group], lids: &LidMap, now: Timestamp) -> Open {
    let people = session.people.iter();
    Open {
        name: session.name.clone(),
        title: chat_title(&session.group, groups, lids),
        group: session.group.0.clone(),
        people: people.map(|person| people::shown(person, lids)).collect(),
        end: Moment::ahead(session.expires_at, now),
    }
}

pub(super) async fn names(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let place = place(&admin, &key).await?;
    let (_, names) = load_names(&admin, &place.account.id).await?;
    let direct = section(&admin, &place, Some(names), DirectForm::new()).await?;
    let frame = Frame::default();
    render(StatusCode::OK, &ShownPart { frame, direct })
}

pub(super) async fn save(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let mut form = DirectForm::from_pairs(pairs);
    let (group, minutes) = match form.check() {
        Ok(wish) => wish,
        Err(errors) => {
            form.errors = errors;
            let prefix = form.prefix;
            let place = place(&admin, &key).await?;
            return rejected_section(whole(&admin, &place, form).await?, prefix);
        }
    };
    admin
        .clone()
        .gate()
        .exclusively(move |writer| write(admin, writer, key, group, minutes))
        .await
}

async fn write(
    admin: Admin,
    writer: Writer,
    key: Key,
    group: ChatId,
    minutes: u16,
) -> Result<Response, AdminError> {
    let place = place(&admin, &key).await?;
    let permission = DirectPermission {
        bot: place.bot.id.clone(),
        account: place.account.id.clone(),
        group,
        minutes,
    };
    writer.set_direct_permission(&permission).await?;
    log_write("direct permission saved", &place);
    writer.apply().await?;
    let page = whole(&admin, &place, DirectForm::new()).await?;
    saved_section(page, "Group saved.")
}

pub(super) async fn remove(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let group = ChatId(value_of(pairs, "group"));
    admin
        .clone()
        .gate()
        .exclusively(async move |writer| {
            let place = place(&admin, &key).await?;
            let Place { account, bot } = &place;
            writer
                .delete_direct_permission(&bot.id, &account.id, &group)
                .await?;
            log_write("direct permission removed", &place);
            shown_after(&admin, &writer, &place, "Group removed.").await
        })
        .await
}

pub(super) async fn end(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let name = value_of(pairs, "session");
    admin
        .clone()
        .gate()
        .exclusively(async move |writer| {
            let place = place(&admin, &key).await?;
            let Place { account, bot } = &place;
            writer
                .close_direct_session(&bot.id, &account.id, &name)
                .await?;
            log_write("direct session ended", &place);
            shown_after(&admin, &writer, &place, "Session ended.").await
        })
        .await
}

fn value_of(pairs: Vec<(String, String)>, wanted: &str) -> String {
    pairs
        .into_iter()
        .find(|(name, _)| name == wanted)
        .map(|(_, value)| value)
        .unwrap_or_default()
}

async fn shown_after(
    admin: &Admin,
    writer: &Writer,
    place: &Place,
    flash: &'static str,
) -> Result<Response, AdminError> {
    writer.apply().await?;
    let names = cached_names(admin, &place.account.id);
    let page = ShownPart {
        frame: Frame::default(),
        direct: section(admin, place, names, DirectForm::new()).await?,
    };
    saved_section(page, flash)
}

async fn whole(admin: &Admin, place: &Place, form: DirectForm) -> Result<WholeSection, AdminError> {
    let names = cached_names(admin, &place.account.id);
    Ok(WholeSection {
        frame: Frame::default(),
        direct: section(admin, place, names, form).await?,
    })
}

fn log_write(action: &str, place: &Place) {
    tracing::info!(bot = %place.bot.id.0, account = %place.account.id.0, "{action}");
}
