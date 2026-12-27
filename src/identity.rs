use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use tokio::time::timeout;

use crate::app::{AppState, Snapshot};
use crate::model::{Account, AccountId, ChatId};
use crate::provider::Provider;
use crate::store::Store;

const LOOKUP_INTERVAL: Duration = Duration::from_secs(3600);

fn is_lid(id: &str) -> bool {
    id.ends_with("@lid")
}

fn is_phone(id: &str) -> bool {
    id.ends_with("@s.whatsapp.net")
}

pub(crate) fn without_device(jid: &str) -> String {
    let Some((user, server)) = jid.split_once('@') else {
        return jid.to_owned();
    };
    let user = user.split_once(':').map_or(user, |(user, _)| user);
    format!("{user}@{server}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LidPhone {
    pub lid: ChatId,
    pub phone: ChatId,
}

impl LidPhone {
    pub fn new(one: &str, other: &str) -> Option<Self> {
        let (one, other) = (without_device(one), without_device(other));
        let (lid, phone) = [(&one, &other), (&other, &one)]
            .into_iter()
            .find(|(lid, phone)| is_lid(lid) && is_phone(phone))?;
        Some(Self {
            lid: ChatId(lid.clone()),
            phone: ChatId(phone.clone()),
        })
    }
}

#[derive(Debug, Default)]
pub struct LidMap {
    phones: HashMap<ChatId, Option<ChatId>>,
    lids: HashMap<ChatId, Option<ChatId>>,
}

impl LidMap {
    pub(crate) fn learn(&mut self, pair: &LidPhone) -> bool {
        if self.holds(pair) {
            return false;
        }
        let old_phone = self
            .phones
            .insert(pair.lid.clone(), Some(pair.phone.clone()));
        if let Some(old_phone) = old_phone.flatten() {
            self.lids.insert(old_phone, None);
        }
        let old_lid = self.lids.insert(pair.phone.clone(), Some(pair.lid.clone()));
        if let Some(old_lid) = old_lid.flatten() {
            self.phones.insert(old_lid, None);
        }
        true
    }

    fn holds(&self, pair: &LidPhone) -> bool {
        self.phones.get(&pair.lid).and_then(Option::as_ref) == Some(&pair.phone)
    }

    fn merge(&mut self, pair: LidPhone) {
        if self.phones.contains_key(&pair.lid) || self.lids.contains_key(&pair.phone) {
            return;
        }
        self.phones
            .insert(pair.lid.clone(), Some(pair.phone.clone()));
        self.lids.insert(pair.phone, Some(pair.lid));
    }

    pub(crate) fn same_person(&self, one: &ChatId, other: &ChatId) -> bool {
        self.person(one) == self.person(other)
    }

    fn lid_of(&self, phone: &ChatId) -> Option<&ChatId> {
        self.lids.get(phone).and_then(Option::as_ref)
    }

    fn knows_neither(&self, pair: &LidPhone) -> bool {
        self.lid_of(&pair.phone).is_none() && self.person(&pair.lid) == &pair.lid
    }

    fn person<'a>(&'a self, id: &'a ChatId) -> &'a ChatId {
        self.phones.get(id).and_then(Option::as_ref).unwrap_or(id)
    }
}

#[derive(Default)]
struct Learned {
    accounts: HashMap<AccountId, LidMap>,
    unsaved: VecDeque<(AccountId, LidPhone)>,
}

#[derive(Default)]
pub(crate) struct Directory {
    learned: RwLock<Learned>,
    saving: tokio::sync::Mutex<()>,
}

impl Directory {
    pub(crate) fn view<T>(&self, account: &AccountId, read: impl FnOnce(&LidMap) -> T) -> T {
        match self.read().accounts.get(account) {
            Some(lids) => read(lids),
            None => read(&LidMap::default()),
        }
    }

    pub(crate) fn sync(
        &self,
        stored: Vec<(AccountId, LidPhone)>,
        exists: impl Fn(&AccountId) -> bool,
    ) {
        let mut learned = self.write();
        learned.accounts.retain(|account, _| exists(account));
        learned.unsaved.retain(|(account, _)| exists(account));
        for (account, pair) in stored {
            learned.accounts.entry(account).or_default().merge(pair);
        }
    }

    fn record(
        &self,
        account: &AccountId,
        pair: &LidPhone,
        accepts: impl FnOnce(&LidMap) -> bool,
    ) -> bool {
        let known = self.view(account, |lids| lids.holds(pair));
        if known {
            return false;
        }
        let mut learned = self.write();
        let lids = learned.accounts.entry(account.clone()).or_default();
        let changed = accepts(lids) && lids.learn(pair);
        if changed {
            learned.unsaved.push_back((account.clone(), pair.clone()));
        }
        changed
    }

    pub(crate) async fn drain(&self, store: &Store) {
        let _saving = self.saving.lock().await;
        loop {
            let next = self.read().unsaved.front().cloned();
            let Some(entry) = next else {
                return;
            };
            let (account, pair) = &entry;
            if store.save_lid_phone(account, pair).await.is_err() {
                tracing::warn!("could not save a LID and phone number pair");
                return;
            }
            let mut learned = self.write();
            if learned.unsaved.front() == Some(&entry) {
                learned.unsaved.pop_front();
            }
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Learned> {
        self.learned.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Learned> {
        self.learned.write().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) fn remember(state: &AppState, account: &AccountId, pair: &LidPhone) {
    if state.identities().record(account, pair, |_| true) {
        save_in_background(state);
    }
}

fn remember_looked_up(state: &AppState, account: &AccountId, pair: &LidPhone) {
    let fills_a_gap = |lids: &LidMap| lids.knows_neither(pair);
    if state.identities().record(account, pair, fills_a_gap) {
        save_in_background(state);
    }
}

pub(crate) fn save_in_background(state: &AppState) {
    let state = state.clone();
    tokio::spawn(async move {
        let store = state.store();
        state.identities().drain(&store).await;
    });
}

pub async fn look_up_lids(state: AppState) {
    loop {
        let _ = timeout(LOOKUP_INTERVAL, state.reloaded()).await;
        let snapshot = state.snapshot();
        for account in snapshot.accounts().filter(|account| account.enabled) {
            look_up_account(&state, &snapshot, account).await;
            warn_open_block_lists(&state, &snapshot, &account.id);
        }
    }
}

async fn look_up_account(state: &AppState, snapshot: &Snapshot, account: &Account) {
    let unresolved: BTreeSet<ChatId> = state.identities().view(&account.id, |lids| {
        snapshot
            .rules()
            .named_ids(&account.id)
            .filter(|id| is_phone(&id.0) && lids.lid_of(id).is_none())
            .cloned()
            .collect()
    });
    let provider = state.providers().for_kind(account.provider);
    let mut failed = 0;
    let mut classes = BTreeSet::new();
    for phone in unresolved {
        match provider.lookup_lid(account, &phone).await {
            Ok(Some(pair)) => remember_looked_up(state, &account.id, &pair),
            Ok(None) => {}
            Err(error) => {
                failed += 1;
                classes.insert(error.to_string());
            }
        }
    }
    if failed == 0 {
        return;
    }
    let classes = Vec::from_iter(classes).join(", ");
    tracing::warn!(account = %account.id.0, failed, %classes, "could not look up LIDs");
}

fn warn_open_block_lists(state: &AppState, snapshot: &Snapshot, account: &AccountId) {
    for route in snapshot.rules().routes_of(account) {
        let blocked = &route.conditions.source().sender_block;
        let open = state.identities().view(account, |lids| {
            blocked
                .iter()
                .any(|id| is_phone(&id.0) && lids.lid_of(id).is_none())
        });
        if open {
            tracing::warn!(route = route.id.0, "a blocked number has no known LID");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LidMap, LidPhone};
    use crate::model::ChatId;

    const FIRST_LID: &str = "100000000000001@lid";
    const SECOND_LID: &str = "100000000000002@lid";
    const FIRST_PHONE: &str = "5500000000001@s.whatsapp.net";
    const SECOND_PHONE: &str = "5500000000002@s.whatsapp.net";

    fn pair(lid: &str, phone: &str) -> LidPhone {
        LidPhone::new(lid, phone).unwrap()
    }

    fn same(lids: &LidMap, one: &str, other: &str) -> bool {
        lids.same_person(&ChatId(one.to_owned()), &ChatId(other.to_owned()))
    }

    #[test]
    fn a_pair_is_one_lid_and_one_phone_number_in_either_order() {
        assert_eq!(
            LidPhone::new(FIRST_PHONE, FIRST_LID),
            Some(pair(FIRST_LID, FIRST_PHONE))
        );
        for other in [
            "",
            SECOND_LID,
            "120363000000000000@g.us",
            "900000000000000000@newsletter",
        ] {
            assert_eq!(LidPhone::new(FIRST_LID, other), None, "{other}");
        }
        assert_eq!(LidPhone::new(FIRST_PHONE, SECOND_PHONE), None);
    }

    #[test]
    fn a_pair_leaves_out_device_suffixes() {
        assert_eq!(
            LidPhone::new("100000000000001:7@lid", "5500000000001:3@s.whatsapp.net"),
            Some(pair(FIRST_LID, FIRST_PHONE))
        );
    }

    #[test]
    fn only_a_new_or_changed_pair_is_learned() {
        let mut lids = LidMap::default();

        assert!(lids.learn(&pair(FIRST_LID, FIRST_PHONE)));
        assert!(!lids.learn(&pair(FIRST_LID, FIRST_PHONE)));
        assert!(lids.learn(&pair(FIRST_LID, SECOND_PHONE)));
    }

    #[test]
    fn recycled_phone_no_longer_matches_its_previous_lid() {
        let mut lids = LidMap::default();
        lids.learn(&pair(FIRST_LID, FIRST_PHONE));

        lids.learn(&pair(SECOND_LID, FIRST_PHONE));

        assert!(!same(&lids, FIRST_LID, FIRST_PHONE));
        assert!(!same(&lids, FIRST_LID, SECOND_LID));
        assert!(same(&lids, SECOND_LID, FIRST_PHONE));
    }

    #[test]
    fn a_lid_with_a_new_phone_drops_its_previous_one() {
        let mut lids = LidMap::default();
        lids.learn(&pair(FIRST_LID, FIRST_PHONE));

        lids.learn(&pair(FIRST_LID, SECOND_PHONE));

        assert!(!same(&lids, FIRST_LID, FIRST_PHONE));
        assert!(same(&lids, FIRST_LID, SECOND_PHONE));
    }

    #[test]
    fn a_looked_up_pair_fills_a_gap_only_while_neither_id_is_paired() {
        let mut lids = LidMap::default();
        lids.learn(&pair(FIRST_LID, FIRST_PHONE));

        assert!(!lids.knows_neither(&pair(FIRST_LID, SECOND_PHONE)));
        assert!(!lids.knows_neither(&pair(SECOND_LID, FIRST_PHONE)));
        assert!(lids.knows_neither(&pair(SECOND_LID, SECOND_PHONE)));

        lids.learn(&pair(FIRST_LID, SECOND_PHONE));

        assert!(lids.knows_neither(&pair(SECOND_LID, FIRST_PHONE)));
    }

    #[test]
    fn stored_pairs_fill_only_what_was_not_learned() {
        let mut lids = LidMap::default();
        lids.learn(&pair(FIRST_LID, FIRST_PHONE));
        lids.learn(&pair(FIRST_LID, SECOND_PHONE));
        lids.learn(&pair(SECOND_LID, SECOND_PHONE));

        lids.merge(pair(FIRST_LID, FIRST_PHONE));

        assert!(!same(&lids, FIRST_LID, FIRST_PHONE));
        assert!(!same(&lids, FIRST_LID, SECOND_PHONE));
        assert!(same(&lids, SECOND_LID, SECOND_PHONE));

        lids.merge(pair("100000000000003@lid", "5500000000003@s.whatsapp.net"));

        assert!(same(
            &lids,
            "100000000000003@lid",
            "5500000000003@s.whatsapp.net"
        ));
    }
}
