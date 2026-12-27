use std::collections::BTreeSet;

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::response::Response;

use crate::model::{Account, Bot};
use crate::provider::{ListedRawOperation, Provider, RawReach};
use crate::rules::{RawOperation, RawPermission};

use super::gate::Writer;
use super::grants::{Key, Place, place};
use super::{Admin, AdminError, Frame, SectionPage, rejected_section, saved_section};

pub(super) struct Choice {
    pub(super) name: String,
    pub(super) chosen: bool,
}

pub(super) struct RawSection {
    pub(super) prefix: &'static str,
    pub(super) account: String,
    pub(super) bot: String,
    pub(super) limited: Vec<Choice>,
    pub(super) open: Vec<Choice>,
    pub(super) warnings: Vec<&'static str>,
    pub(super) errors: Option<String>,
}

#[derive(Template)]
#[template(path = "raw_permissions.html")]
struct RawFragment {
    frame: Frame,
    raw: RawSection,
}

impl SectionPage for RawFragment {
    fn frame_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }

    fn render_section(&self) -> Result<String, askama::Error> {
        self.render()
    }
}

pub(super) fn permitted(
    account: &Account,
    bot: &Bot,
    permissions: &[RawPermission],
) -> BTreeSet<RawOperation> {
    permissions
        .iter()
        .filter(|permission| permission.account == account.id && permission.bot == bot.id)
        .flat_map(|permission| permission.operations.iter().cloned())
        .collect()
}

pub(super) fn warnings<'a>(
    mut operations: impl Iterator<Item = &'a ListedRawOperation>,
) -> Vec<&'static str> {
    operations
        .any(|listed| listed.reach == RawReach::AddressBook)
        .then_some(
            "This bot may read the whole address book of this account with GET /user/contacts.",
        )
        .into_iter()
        .collect()
}

pub(super) fn section(admin: &Admin, place: &Place, permissions: &[RawPermission]) -> RawSection {
    let permitted = permitted(&place.account, &place.bot, permissions);
    chosen_section(place, &listed(admin, place), &permitted)
}

fn listed(admin: &Admin, place: &Place) -> Vec<ListedRawOperation> {
    admin
        .gate()
        .provider(place.account.provider)
        .raw_operations()
}

fn chosen_section(
    place: &Place,
    listed: &[ListedRawOperation],
    chosen: &BTreeSet<RawOperation>,
) -> RawSection {
    let choice = |listed: &ListedRawOperation| Choice {
        name: listed.operation.0.clone(),
        chosen: chosen.contains(&listed.operation),
    };
    let (limited, open): (Vec<_>, Vec<_>) = listed
        .iter()
        .partition(|listed| listed.reach == RawReach::GrantedChats);
    let checked = listed
        .iter()
        .filter(|listed| chosen.contains(&listed.operation));
    RawSection {
        prefix: "raw",
        account: place.account.id.0.clone(),
        bot: place.bot.id.0.clone(),
        limited: limited.into_iter().map(choice).collect(),
        open: open.into_iter().map(choice).collect(),
        warnings: warnings(checked),
        errors: None,
    }
}

pub(super) async fn save(
    State(admin): State<Admin>,
    Path(path): Path<(String, String)>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, AdminError> {
    let key = Key::of(path);
    let chosen: BTreeSet<RawOperation> = pairs
        .into_iter()
        .filter(|(name, _)| name == "operation")
        .map(|(_, value)| RawOperation(value))
        .collect();
    admin
        .clone()
        .gate()
        .exclusively(|writer| write(admin, writer, key, chosen))
        .await
}

async fn write(
    admin: Admin,
    writer: Writer,
    key: Key,
    chosen: BTreeSet<RawOperation>,
) -> Result<Response, AdminError> {
    let place = place(&admin, &key).await?;
    let listed = listed(&admin, &place);
    let known = chosen
        .iter()
        .all(|operation| listed.iter().any(|listed| listed.operation == *operation));
    let mut raw = chosen_section(&place, &listed, &chosen);
    if !known {
        let stored = admin.gate().raw_permissions().await?;
        raw.warnings = section(&admin, &place, &stored).warnings;
        raw.errors = Some(
            "One of the operations is no longer available and was taken off the form. Check the \
             list and save again."
                .to_owned(),
        );
        let prefix = raw.prefix;
        return rejected_section(fragment(raw), prefix);
    }
    let permission = RawPermission {
        bot: place.bot.id,
        account: place.account.id,
        operations: chosen,
    };
    writer.set_raw_permission(&permission).await?;
    log_write(&permission);
    writer.apply().await?;
    saved_section(fragment(raw), "Raw operations saved.")
}

fn fragment(raw: RawSection) -> RawFragment {
    RawFragment {
        frame: Frame::default(),
        raw,
    }
}

fn log_write(permission: &RawPermission) {
    let (bot, account) = (&permission.bot.0, &permission.account.0);
    let operations = permission.operations.len();
    tracing::info!(%bot, %account, operations, "raw permissions saved");
}
