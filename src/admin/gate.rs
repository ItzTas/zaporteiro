use std::collections::BTreeMap;
use std::sync::Arc;

use axum::response::Response;
use jiff::Timestamp;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::task::spawn;

use crate::app::{AppState, Snapshot};
use crate::delivery::queue::QueueStats;
use crate::direct::{DirectPermission, DirectSession};
use crate::identity::LidMap;
use crate::model::{Account, AccountId, Bot, BotId, ChatId, ProviderKind, RouteId};
use crate::provider::AnyProvider;
use crate::rules::{RawPermission, Route, SendGrant};
use crate::store::{DeliveryLogRow, NewRoute, StoreError, UnmatchedRow};

use super::{AdminError, Lost};

pub(super) struct Gate {
    state: AppState,
    writing: Arc<Mutex<()>>,
}

pub(super) struct Writer {
    state: AppState,
    _turn: OwnedMutexGuard<()>,
}

impl Gate {
    pub(super) fn new(state: AppState) -> Self {
        Self {
            state,
            writing: Arc::default(),
        }
    }

    pub(super) fn now(&self) -> Timestamp {
        self.state.now()
    }

    pub(super) fn snapshot(&self) -> Arc<Snapshot> {
        self.state.snapshot()
    }

    pub(super) fn provider(&self, kind: ProviderKind) -> &AnyProvider {
        self.state.providers().for_kind(kind)
    }

    pub(super) async fn accounts(&self) -> Result<Vec<Account>, StoreError> {
        self.state.store().accounts().await
    }

    pub(super) async fn bots(&self) -> Result<Vec<Bot>, StoreError> {
        self.state.store().bots().await
    }

    pub(super) async fn routes(&self) -> Result<Vec<Route>, StoreError> {
        self.state.store().routes().await
    }

    pub(super) async fn grants(&self) -> Result<Vec<SendGrant>, StoreError> {
        self.state.store().grants().await
    }

    pub(super) async fn raw_permissions(&self) -> Result<Vec<RawPermission>, StoreError> {
        self.state.store().raw_permissions().await
    }

    pub(super) async fn direct_permissions(&self) -> Result<Vec<DirectPermission>, StoreError> {
        self.state.store().direct_permissions().await
    }

    pub(super) async fn direct_sessions(&self) -> Result<Vec<DirectSession>, StoreError> {
        self.state.store().direct_sessions().await
    }

    pub(super) async fn deliveries(
        &self,
        bot: &BotId,
        limit: u32,
    ) -> Result<Vec<DeliveryLogRow>, StoreError> {
        self.state.store().recent_deliveries(Some(bot), limit).await
    }

    pub(super) async fn unmatched(
        &self,
        account: &AccountId,
        limit: u32,
    ) -> Result<Vec<UnmatchedRow>, StoreError> {
        self.state.store().unmatched(account, limit).await
    }

    pub(super) fn unapplied(&self) -> bool {
        self.state.unapplied()
    }

    pub(super) fn queues(&self) -> BTreeMap<BotId, QueueStats> {
        self.state.dispatcher().stats()
    }

    pub(super) async fn account(&self, id: &AccountId) -> Result<Account, AdminError> {
        let accounts = self.accounts().await?;
        accounts
            .into_iter()
            .find(|account| account.id == *id)
            .ok_or(AdminError::NotFound)
    }

    pub(super) async fn bot(&self, id: &BotId) -> Result<Bot, AdminError> {
        let bots = self.bots().await?;
        bots.into_iter()
            .find(|bot| bot.id == *id)
            .ok_or(AdminError::NotFound)
    }

    pub(super) async fn route(&self, id: &RouteId) -> Result<Route, AdminError> {
        let routes = self.routes().await?;
        routes
            .into_iter()
            .find(|route| route.id == *id)
            .ok_or(AdminError::NotFound)
    }

    pub(super) fn lids<T>(&self, account: &AccountId, read: impl FnOnce(&LidMap) -> T) -> T {
        self.state.identities().view(account, read)
    }

    pub(super) async fn exclusively<F, W>(&self, work: F) -> Result<Response, AdminError>
    where
        F: FnOnce(Writer) -> W + Send + 'static,
        W: Future<Output = Result<Response, AdminError>> + Send + 'static,
    {
        let state = self.state.clone();
        let writing = self.writing.clone();
        spawn(async move {
            let _turn = writing.lock_owned().await;
            work(Writer { state, _turn }).await
        })
        .await?
    }
}

impl Writer {
    pub(super) async fn upsert_account(&self, account: &Account) -> Result<(), AdminError> {
        let written = self.state.store().upsert_account(account).await;
        self.outcome(written).await
    }

    pub(super) async fn delete_account(&self, id: &AccountId) -> Result<(), AdminError> {
        let written = self.state.store().delete_account(id).await;
        self.outcome(written).await
    }

    pub(super) async fn upsert_bot(&self, bot: &Bot) -> Result<(), AdminError> {
        let written = self.state.store().upsert_bot(bot).await;
        self.outcome(written).await
    }

    pub(super) async fn delete_bot(&self, id: &BotId) -> Result<(), AdminError> {
        let written = self.state.store().delete_bot(id).await;
        self.outcome(written).await
    }

    pub(super) async fn insert_route(&self, route: NewRoute) -> Result<RouteId, AdminError> {
        let written = self.state.store().insert_route(route).await;
        self.outcome(written).await
    }

    pub(super) async fn update_route(&self, route: &Route) -> Result<(), AdminError> {
        let written = self.state.store().update_route(route).await;
        self.outcome(written).await
    }

    pub(super) async fn delete_route(&self, id: RouteId) -> Result<(), AdminError> {
        let written = self.state.store().delete_route(id).await;
        self.outcome(written).await
    }

    pub(super) async fn insert_grant(&self, grant: &SendGrant) -> Result<(), AdminError> {
        let written = self.state.store().insert_grant(grant).await;
        self.outcome(written).await
    }

    pub(super) async fn delete_grant(&self, grant: &SendGrant) -> Result<(), AdminError> {
        let written = self.state.store().delete_grant(grant).await;
        self.outcome(written).await
    }

    pub(super) async fn set_raw_permission(
        &self,
        permission: &RawPermission,
    ) -> Result<(), AdminError> {
        let written = self.state.store().set_raw_permission(permission).await;
        self.outcome(written).await
    }

    pub(super) async fn set_direct_permission(
        &self,
        permission: &DirectPermission,
    ) -> Result<(), AdminError> {
        let written = self.state.store().set_direct_permission(permission).await;
        self.outcome(written).await
    }

    pub(super) async fn delete_direct_permission(
        &self,
        bot: &BotId,
        account: &AccountId,
        group: &ChatId,
    ) -> Result<(), AdminError> {
        let store = self.state.store();
        let written = store.delete_direct_permission(bot, account, group).await;
        self.outcome(written).await
    }

    pub(super) async fn close_direct_session(
        &self,
        bot: &BotId,
        account: &AccountId,
        name: &str,
    ) -> Result<bool, AdminError> {
        let store = self.state.store();
        let written = store.close_direct_session(bot, account, name).await;
        self.outcome(written).await
    }

    async fn outcome<T>(&self, written: Result<T, StoreError>) -> Result<T, AdminError> {
        let error = match written {
            Ok(value) => return Ok(value),
            Err(error) if !error.may_have_saved() => return Err(error.into()),
            Err(error) => error,
        };
        self.state.reload_until_loaded().await;
        Err(AdminError::Unanswered {
            error,
            lost: Lost::Nothing,
        })
    }

    pub(super) async fn apply(&self) -> Result<Arc<Snapshot>, AdminError> {
        self.state
            .apply_saved()
            .await
            .map_err(|error| AdminError::NotApplied {
                error,
                lost: Lost::Nothing,
            })?;
        Ok(self.state.snapshot())
    }

    pub(super) async fn apply_losing(&self, lost: Lost) -> Result<Arc<Snapshot>, AdminError> {
        self.apply().await.map_err(|error| error.losing(lost))
    }
}
