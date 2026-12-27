use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::app::AppState;
use crate::model::{AccountId, ChatId};
use crate::store::Store;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LidPhone {
    pub lid: ChatId,
    pub phone: ChatId,
}

impl LidPhone {
    pub fn new(one: &str, other: &str) -> Option<Self> {
        let is_lid = |id: &str| id.ends_with("@lid");
        let is_phone = |id: &str| id.ends_with("@s.whatsapp.net");
        let (lid, phone) = [(one, other), (other, one)]
            .into_iter()
            .find(|(lid, phone)| is_lid(lid) && is_phone(phone))?;
        Some(Self {
            lid: ChatId(lid.to_owned()),
            phone: ChatId(phone.to_owned()),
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
        if self.phones.get(&pair.lid).and_then(Option::as_ref) == Some(&pair.phone) {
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
    learned: Mutex<Learned>,
    saving: tokio::sync::Mutex<()>,
}

impl Directory {
    pub(crate) fn view<T>(&self, account: &AccountId, read: impl FnOnce(&LidMap) -> T) -> T {
        match self.learned().accounts.get(account) {
            Some(lids) => read(lids),
            None => read(&LidMap::default()),
        }
    }

    pub(crate) fn merge(&self, stored: Vec<(AccountId, LidPhone)>) {
        let mut learned = self.learned();
        for (account, pair) in stored {
            learned.accounts.entry(account).or_default().merge(pair);
        }
    }

    fn learn(&self, account: &AccountId, pair: &LidPhone) -> bool {
        let mut learned = self.learned();
        let changed = learned
            .accounts
            .entry(account.clone())
            .or_default()
            .learn(pair);
        if changed {
            learned.unsaved.push_back((account.clone(), pair.clone()));
        }
        changed
    }

    async fn save_next(&self, store: &Store) {
        let _saving = self.saving.lock().await;
        let next = self.learned().unsaved.pop_front();
        let Some((account, pair)) = next else {
            return;
        };
        if store.save_lid_phone(&account, &pair).await.is_err() {
            tracing::warn!(account = %account.0, "could not save a LID and phone number pair");
        }
    }

    fn learned(&self) -> MutexGuard<'_, Learned> {
        self.learned.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub(crate) fn remember(state: &AppState, account: &AccountId, pair: &LidPhone) {
    if !state.identities().learn(account, pair) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let store = state.store();
        state.identities().save_next(&store).await;
    });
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
