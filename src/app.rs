use std::collections::HashMap;
use std::future::pending;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, Weak};
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::routing::{get, post, put};
use axum::serve::ListenerExt;
use jiff::{SignedDuration, Timestamp};
use socket2::SockRef;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Notify, oneshot};
use tokio::time::{sleep, timeout};

use crate::admin;
use crate::body_budget::BodyBudget;
use crate::config::Config;
use crate::crypto::SecretBox;
use crate::delivery::Deliveries;
use crate::delivery::http::HttpDelivery;
use crate::delivery::queue::{Audience, Dispatcher, QueueSettings};
use crate::direct::DirectAccess;
use crate::envelope::Envelope;
use crate::identity::{Directory, LidMap, LidPhone, look_up_lids};
use crate::inbound::{self, ConflictLimiter};
use crate::journal::Journal;
use crate::model::{Account, AccountId, Bot, BotId, ChatId};
use crate::outbound;
use crate::outbound::downloads::Downloads;
use crate::provider::Providers;
use crate::provider::wuzapi::Limits;
use crate::rules::{RuleSet, Targets};
use crate::secret::Secret;
use crate::store::{Routing, Store, StoreError, StoreLimits};
use crate::timestamp::{Clock, system_clock};

const RELOAD_RETRY_PAUSE: Duration = Duration::from_secs(5);
const LOG_TRIM_INTERVAL: Duration = Duration::from_secs(3600);
const DELIVERY_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_SAVE_LIMIT: Duration = Duration::from_secs(5);
const WEBHOOK_BODY_LIMIT: u32 = 32 * 1024 * 1024;
const API_BODY_LIMIT: u32 = 64 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct ConnectionLimits {
    pub drain: Duration,
    pub unread: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            drain: Duration::from_secs(20),
            unread: Duration::from_secs(60),
        }
    }
}

#[derive(Clone, Copy)]
pub struct DownloadSettings {
    pub unread: Duration,
}

impl Default for DownloadSettings {
    fn default() -> Self {
        Self {
            unread: Duration::from_secs(30),
        }
    }
}

pub(crate) struct Snapshot {
    accounts: HashMap<AccountId, Account>,
    bots: HashMap<BotId, Bot>,
    rules: RuleSet,
    direct: DirectAccess,
}

impl Snapshot {
    fn empty() -> Self {
        Self {
            accounts: HashMap::new(),
            bots: HashMap::new(),
            rules: RuleSet::new(Vec::new(), Vec::new(), Vec::new(), &[]),
            direct: DirectAccess::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn of_rules(rules: RuleSet) -> Self {
        Self {
            rules,
            ..Self::empty()
        }
    }

    pub(crate) fn accounts(&self) -> impl Iterator<Item = &Account> {
        self.accounts.values()
    }

    pub(crate) fn account(&self, id: &AccountId) -> Option<&Account> {
        self.accounts.get(id)
    }

    pub(crate) fn enabled_account(&self, id: &AccountId) -> Option<&Account> {
        self.account(id).filter(|account| account.enabled)
    }

    pub(crate) fn bot(&self, id: &BotId) -> Option<&Bot> {
        self.bots.get(id)
    }

    pub(crate) fn bots(&self) -> impl Iterator<Item = &Bot> {
        self.bots.values()
    }

    pub(crate) fn rules(&self) -> &RuleSet {
        &self.rules
    }

    pub(crate) fn direct(&self) -> &DirectAccess {
        &self.direct
    }

    pub(crate) fn targets(&self, envelope: &Envelope, lids: &LidMap, now: Timestamp) -> Targets {
        let mut targets = self.rules.targets(envelope, lids);
        for bot in self.direct.receivers(envelope, lids, now) {
            self.rules.aim(&mut targets, bot, envelope);
        }
        targets
    }

    pub(crate) fn may_send(
        &self,
        bot: &BotId,
        account: &AccountId,
        chat: &ChatId,
        lids: &LidMap,
        now: Timestamp,
    ) -> bool {
        self.rules.may_send(bot, account, chat, lids)
            || self.direct.may_send(bot, account, chat, lids, now)
    }
}

fn audience(snapshot: Arc<Snapshot>, identities: Arc<Directory>, clock: Clock) -> Audience {
    Arc::new(move |envelope, bot| {
        snapshot.enabled_account(&envelope.account).is_some()
            && identities.view(&envelope.account, |lids| {
                snapshot.targets(envelope, lids, clock()).bots.contains(bot)
            })
    })
}

struct Inner {
    store: Arc<Store>,
    dispatcher: Dispatcher,
    providers: Providers,
    clock: Clock,
    snapshot: RwLock<Arc<Snapshot>>,
    identities: Arc<Directory>,
    reloaded: Notify,
    reloading: tokio::sync::Mutex<bool>,
    unapplied: AtomicBool,
    conflicts: ConflictLimiter,
    webhook_bodies: BodyBudget,
    api_bodies: BodyBudget,
    downloads: Downloads,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl AppState {
    pub fn new(
        store: Arc<Store>,
        dispatcher: Dispatcher,
        providers: Providers,
        clock: Clock,
        downloads: DownloadSettings,
    ) -> Self {
        Self(Arc::new(Inner {
            store,
            dispatcher,
            providers,
            clock,
            snapshot: RwLock::new(Arc::new(Snapshot::empty())),
            identities: Arc::default(),
            reloaded: Notify::new(),
            reloading: tokio::sync::Mutex::new(false),
            unapplied: AtomicBool::new(false),
            conflicts: ConflictLimiter::default(),
            webhook_bodies: BodyBudget::new(WEBHOOK_BODY_LIMIT),
            api_bodies: BodyBudget::new(API_BODY_LIMIT),
            downloads: Downloads::new(downloads.unread),
        }))
    }

    pub async fn reload(&self) -> Result<(), StoreError> {
        let _reloading = self.0.reloading.lock().await;
        self.load_and_swap().await
    }

    pub(crate) async fn apply_saved(&self) -> Result<(), StoreError> {
        let mut retrying = self.0.reloading.lock().await;
        let applied = self.load_and_swap().await;
        if applied.is_err() {
            self.retry_until_loaded(&mut retrying);
        }
        applied
    }

    pub(crate) async fn reload_until_loaded(&self) {
        let mut retrying = self.0.reloading.lock().await;
        self.retry_until_loaded(&mut retrying);
    }

    fn retry_until_loaded(&self, retrying: &mut bool) {
        self.0.unapplied.store(true, Ordering::Relaxed);
        if *retrying {
            return;
        }
        *retrying = true;
        tracing::warn!(
            "a change may not be applied: loading the configuration again until that works"
        );
        tokio::spawn(keep_reloading(Arc::downgrade(&self.0)));
    }

    pub(crate) fn unapplied(&self) -> bool {
        self.0.unapplied.load(Ordering::Relaxed)
    }

    async fn load_and_swap(&self) -> Result<(), StoreError> {
        let store = &self.0.store;
        let Routing {
            accounts,
            bots,
            rules,
            direct,
            pairs,
        } = store.load_routing().await?;
        let accounts: HashMap<AccountId, Account> = accounts
            .into_iter()
            .map(|account| (account.id.clone(), account))
            .collect();
        let snapshot = Arc::new(Snapshot {
            accounts,
            bots: bots
                .iter()
                .map(|bot| (bot.id.clone(), bot.clone()))
                .collect(),
            rules,
            direct,
        });
        let audience = audience(
            snapshot.clone(),
            self.0.identities.clone(),
            self.0.clock.clone(),
        );
        self.0.dispatcher.sync_bots(&bots, audience);
        self.0
            .identities
            .sync(pairs, |account| snapshot.accounts.contains_key(account));
        *self
            .0
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner) = snapshot;
        self.0.unapplied.store(false, Ordering::Relaxed);
        self.0.reloaded.notify_one();
        self.save_pairs_in_background();
        Ok(())
    }

    pub(crate) fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(
            &self
                .0
                .snapshot
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    pub(crate) async fn reloaded(&self) {
        self.0.reloaded.notified().await;
    }

    pub(crate) fn identities(&self) -> &Directory {
        &self.0.identities
    }

    pub(crate) fn remember(&self, account: &AccountId, pair: &LidPhone) {
        if self.0.identities.learn(account, pair) {
            self.save_pairs_in_background();
        }
    }

    pub(crate) fn remember_looked_up(&self, account: &AccountId, pair: &LidPhone) {
        if self.0.identities.learn_looked_up(account, pair) {
            self.save_pairs_in_background();
        }
    }

    fn save_pairs_in_background(&self) {
        let state = self.clone();
        tokio::spawn(async move { state.0.identities.drain(&state.0.store).await });
    }

    pub(crate) fn store(&self) -> Arc<Store> {
        self.0.store.clone()
    }

    pub(crate) fn dispatcher(&self) -> &Dispatcher {
        &self.0.dispatcher
    }

    pub(crate) fn providers(&self) -> &Providers {
        &self.0.providers
    }

    pub(crate) fn now(&self) -> Timestamp {
        (self.0.clock)()
    }

    pub(crate) fn conflicts(&self) -> &ConflictLimiter {
        &self.0.conflicts
    }

    pub(crate) fn webhook_bodies(&self) -> &BodyBudget {
        &self.0.webhook_bodies
    }

    pub(crate) fn api_bodies(&self) -> &BodyBudget {
        &self.0.api_bodies
    }

    pub(crate) fn downloads(&self) -> &Downloads {
        &self.0.downloads
    }
}

async fn keep_reloading(inner: Weak<Inner>) {
    loop {
        tokio::time::sleep(RELOAD_RETRY_PAUSE).await;
        let Some(state) = inner.upgrade().map(AppState) else {
            return;
        };
        let mut retrying = state.0.reloading.lock().await;
        if state.unapplied() && state.load_and_swap().await.is_err() {
            continue;
        }
        *retrying = false;
        tracing::info!("the configuration is loaded again");
        return;
    }
}

pub fn router(state: AppState, admin_password_hash: Secret) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/webhooks/{account}", post(inbound::webhook))
        .route("/v1/accounts/{account}/commands", post(outbound::command))
        .route(
            "/v1/accounts/{account}/direct-sessions/{session}",
            put(outbound::direct::open).delete(outbound::direct::close),
        )
        .route(
            "/v1/accounts/{account}/raw/{*path}",
            get(outbound::raw::pass_through)
                .post(outbound::raw::pass_through)
                .put(outbound::raw::pass_through)
                .delete(outbound::raw::pass_through),
        )
        .with_state(state.clone())
        .merge(admin::router(state, admin_password_hash))
}

async fn healthz() -> &'static str {
    "ok"
}

pub async fn run(config: Config) -> anyhow::Result<()> {
    let shutdown = shutdown_signal()?;
    let boxer = SecretBox::new(&config.secrets_key).context("build the secret box")?;
    let store = Arc::new(
        Store::connect(&config.database_url, boxer, StoreLimits::default())
            .await
            .context("connect the store")?,
    );
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build the HTTP client")?;
    let clock = system_clock();
    let dispatcher = Dispatcher::new(
        Journal::start(store.clone()),
        Deliveries::new(HttpDelivery::new(client.clone(), DELIVERY_ATTEMPT_TIMEOUT)),
        clock.clone(),
        QueueSettings::default(),
    );
    tokio::spawn(trim_hourly(
        store.clone(),
        clock.clone(),
        config.delivery_log_retention,
    ));
    let state = AppState::new(
        store,
        dispatcher,
        Providers::new(client, Limits::default()),
        clock,
        DownloadSettings::default(),
    );
    state
        .reload()
        .await
        .context("load accounts, bots and routes")?;
    tokio::spawn(look_up_lids(state.clone()));
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("bind {}", config.listen_addr))?;
    tracing::info!(listen_addr = %config.listen_addr, "listening");
    let app = router(state.clone(), config.admin_password_hash);
    let served = serve(listener, app, shutdown, ConnectionLimits::default())
        .await
        .context("serve");
    let store = state.store();
    let saving = state.identities().drain(&store);
    if timeout(SHUTDOWN_SAVE_LIMIT, saving).await.is_err() {
        tracing::warn!("stopped before every LID and phone number pair was saved");
    }
    served
}

pub async fn serve(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
    limits: ConnectionLimits,
) -> std::io::Result<()> {
    let (stopping, stopped) = oneshot::channel();
    let signalled = async move {
        shutdown.await;
        let _ = stopping.send(());
    };
    let listener = listener.tap_io(move |stream| {
        if let Err(error) = SockRef::from(&*stream).set_tcp_user_timeout(Some(limits.unread)) {
            tracing::warn!(%error, "could not limit how long an answer may stay unread");
        }
    });
    let serving = axum::serve(listener, app).with_graceful_shutdown(signalled);
    let overdue = async {
        match stopped.await {
            Ok(()) => sleep(limits.drain).await,
            Err(_) => pending().await,
        }
    };
    tokio::select! {
        served = serving.into_future() => served,
        () = overdue => {
            tracing::warn!("stopped with requests still in flight");
            Ok(())
        }
    }
}

async fn trim_hourly(store: Arc<Store>, clock: Clock, retention: SignedDuration) {
    let mut ticks = tokio::time::interval(LOG_TRIM_INTERVAL);
    loop {
        ticks.tick().await;
        if let Err(error) = store.trim_direct_sessions(clock()).await {
            tracing::warn!(%error, "could not delete the direct sessions that ended");
        }
        let Ok(cutoff) = clock().checked_sub(retention) else {
            tracing::warn!("old activity not trimmed: the cutoff is out of range");
            continue;
        };
        if let Err(error) = store.trim_activity(cutoff).await {
            tracing::warn!(%error, "could not trim the old activity");
        }
    }
}

fn shutdown_signal() -> anyhow::Result<impl Future<Output = ()>> {
    let mut interrupt = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
    let mut terminate = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}
