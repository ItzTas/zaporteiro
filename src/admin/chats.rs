use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use jiff::{SignedDuration, Timestamp};
use tokio::task::JoinSet;

use crate::contract::v1;
use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::identity::LidMap;
use crate::model::{Account, AccountId, ChatId, ChatKind};
use crate::provider::{AnyProvider, Provider};

use super::people;
use super::{Admin, AdminError};

const NAMES_KEPT: SignedDuration = SignedDuration::from_secs(300);
const FAILURE_KEPT: SignedDuration = SignedDuration::from_secs(30);

pub(super) struct Group {
    pub(super) id: ChatId,
    pub(super) name: String,
}

#[derive(Clone)]
pub(super) enum Groups {
    Loaded(Arc<[Group]>),
    Failed,
}

pub(super) fn listed(names: &Option<Groups>) -> &[Group] {
    match names {
        Some(Groups::Loaded(groups)) => groups,
        Some(Groups::Failed) | None => &[],
    }
}

#[derive(Default)]
pub(super) struct Slot {
    fetching: tokio::sync::Mutex<()>,
    kept: Mutex<Option<(Timestamp, Groups)>>,
}

#[derive(Default)]
pub(super) struct Chats(Mutex<HashMap<AccountId, Arc<Slot>>>);

impl Chats {
    pub(super) fn of(&self, account: &AccountId) -> Arc<Slot> {
        let mut slots = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slots.entry(account.clone()).or_default().clone()
    }

    pub(super) fn forget(&self, account: &AccountId) {
        let mut slots = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slots.remove(account);
    }
}

impl Slot {
    pub(super) fn cached(&self, now: Timestamp) -> Option<Groups> {
        let kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        let (at, groups) = kept.as_ref()?;
        let lifetime = match groups {
            Groups::Loaded(_) => NAMES_KEPT,
            Groups::Failed => FAILURE_KEPT,
        };
        (now.duration_since(*at) < lifetime).then(|| groups.clone())
    }

    pub(super) async fn load(
        &self,
        now: impl Fn() -> Timestamp,
        fetching: impl Future<Output = Groups>,
    ) -> Groups {
        let _turn = self.fetching.lock().await;
        if let Some(groups) = self.cached(now()) {
            return groups;
        }
        let groups = fetching.await;
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        *kept = Some((now(), groups.clone()));
        groups
    }
}

pub(super) async fn load_names(
    admin: &Admin,
    id: &AccountId,
) -> Result<(Account, Groups), AdminError> {
    let slot = admin.chats().of(id);
    let account = admin.gate().account(id).await?;
    let names = fill(admin, &slot, &account).await;
    Ok((account, names))
}

pub(super) async fn load_names_of(
    admin: &Admin,
    ids: impl IntoIterator<Item = AccountId>,
) -> Result<BTreeMap<AccountId, Groups>, AdminError> {
    let slots: BTreeMap<AccountId, Arc<Slot>> = ids
        .into_iter()
        .map(|id| (id.clone(), admin.chats().of(&id)))
        .collect();
    let mut loads = JoinSet::new();
    for account in admin.gate().accounts().await? {
        let Some(slot) = slots.get(&account.id).cloned() else {
            continue;
        };
        let admin = admin.clone();
        loads.spawn(async move {
            let names = fill(&admin, &slot, &account).await;
            (account.id, names)
        });
    }
    let mut names = BTreeMap::new();
    while let Some(loaded) = loads.join_next().await {
        let (account, groups) = loaded?;
        names.insert(account, groups);
    }
    Ok(names)
}

async fn fill(admin: &Admin, slot: &Slot, account: &Account) -> Groups {
    let provider = admin.gate().provider(account.provider);
    slot.load(|| admin.gate().now(), fetch(provider, account))
        .await
}

pub(super) fn cached_names(admin: &Admin, account: &AccountId) -> Option<Groups> {
    admin.chats().of(account).cached(admin.gate().now())
}

async fn fetch(provider: &AnyProvider, account: &Account) -> Groups {
    let command = Kind::ListGroups(v1::ListGroups {});
    match provider.execute(account, &command).await {
        Ok(Outcome::ListGroups(list)) => Groups::Loaded(sorted(list.groups)),
        Ok(_) => Groups::Failed,
        Err(error) => {
            tracing::warn!(account = %account.id.0, %error, "could not list the groups");
            Groups::Failed
        }
    }
}

fn sorted(listed: Vec<v1::get_group_info::Result>) -> Arc<[Group]> {
    let mut groups: Vec<Group> = listed
        .into_iter()
        .filter_map(|group| {
            let id = ChatId(group.chat?.id);
            let usable = id.kind() == ChatKind::Group && id.is_canonical();
            usable.then_some(Group {
                id,
                name: clean(&group.subject),
            })
        })
        .collect();
    groups.sort_by_cached_key(|group| (group.name.to_lowercase(), group.id.clone()));
    groups.into()
}

fn clean(name: &str) -> String {
    name.chars()
        .filter(|letter| !letter.is_control() && !changes_direction(*letter))
        .collect()
}

fn changes_direction(letter: char) -> bool {
    matches!(
        letter,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::task::yield_now;

    use super::*;

    #[tokio::test]
    async fn loads_that_arrive_together_fetch_once() {
        let slot = Slot::default();
        let fetches = AtomicUsize::new(0);
        let fetch = || async {
            fetches.fetch_add(1, Ordering::SeqCst);
            yield_now().await;
            Groups::Failed
        };
        let now = || Timestamp::UNIX_EPOCH;

        tokio::join!(slot.load(now, fetch()), slot.load(now, fetch()));

        assert_eq!(fetches.load(Ordering::SeqCst), 1);
    }
}
