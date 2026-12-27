use std::collections::BTreeSet;
use std::time::Duration;

use tokio::time::timeout;

use crate::app::{AppState, Snapshot};
use crate::identity::is_phone;
use crate::model::{Account, AccountId, ChatId};
use crate::provider::Provider;

const LOOKUP_INTERVAL: Duration = Duration::from_secs(3600);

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
            Ok(Some(pair)) => state.remember_looked_up(&account.id, &pair),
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
