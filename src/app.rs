use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::routing::{get, post};
use jiff::{SignedDuration, Timestamp};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

use crate::config::Config;
use crate::crypto::SecretBox;
use crate::delivery::Deliveries;
use crate::delivery::http::HttpDelivery;
use crate::delivery::queue::{Dispatcher, QueueSettings};
use crate::inbound;
use crate::model::{Account, AccountId, Bot, BotId};
use crate::provider::Providers;
use crate::rules::RuleSet;
use crate::store::{Routing, Store, StoreError};
use crate::timestamp::{Clock, system_clock};

const CONFLICT_WARNING_INTERVAL: SignedDuration = SignedDuration::from_hours(1);
const LOG_TRIM_INTERVAL: Duration = Duration::from_secs(3600);
const DELIVERY_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Snapshot {
    accounts: HashMap<AccountId, Account>,
    bots: HashMap<BotId, Bot>,
    rules: RuleSet,
}

impl Snapshot {
    fn empty() -> Self {
        Self {
            accounts: HashMap::new(),
            bots: HashMap::new(),
            rules: RuleSet::new(Vec::new(), Vec::new(), &[]),
        }
    }

    pub(crate) fn account(&self, id: &AccountId) -> Option<&Account> {
        self.accounts.get(id)
    }

    pub(crate) fn bot(&self, id: &BotId) -> Option<&Bot> {
        self.bots.get(id)
    }

    pub(crate) fn rules(&self) -> &RuleSet {
        &self.rules
    }
}

struct Inner {
    store: Arc<Store>,
    dispatcher: Dispatcher,
    providers: Providers,
    clock: Clock,
    snapshot: RwLock<Arc<Snapshot>>,
    reloading: tokio::sync::Mutex<()>,
    conflicts_warned: Mutex<HashMap<(AccountId, BotId), Timestamp>>,
}

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

impl AppState {
    pub fn new(
        store: Arc<Store>,
        dispatcher: Dispatcher,
        providers: Providers,
        clock: Clock,
    ) -> Self {
        Self(Arc::new(Inner {
            store,
            dispatcher,
            providers,
            clock,
            snapshot: RwLock::new(Arc::new(Snapshot::empty())),
            reloading: tokio::sync::Mutex::new(()),
            conflicts_warned: Mutex::new(HashMap::new()),
        }))
    }

    pub async fn reload(&self) -> Result<(), StoreError> {
        let _reloading = self.0.reloading.lock().await;
        let store = &self.0.store;
        let Routing {
            accounts,
            bots,
            rules,
        } = store.load_routing().await?;
        self.0.dispatcher.sync_bots(&bots);
        let snapshot = Snapshot {
            accounts: accounts
                .into_iter()
                .map(|account| (account.id.clone(), account))
                .collect(),
            bots: bots.into_iter().map(|bot| (bot.id.clone(), bot)).collect(),
            rules,
        };
        *self
            .0
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(snapshot);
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

    pub(crate) fn conflict_due(&self, account: &AccountId, bot: &BotId, now: Timestamp) -> bool {
        let mut warned = self
            .0
            .conflicts_warned
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = (account.clone(), bot.clone());
        let due = warned
            .get(&key)
            .is_none_or(|last| now.duration_since(*last) >= CONFLICT_WARNING_INTERVAL);
        if due {
            warned.insert(key, now);
        }
        due
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/webhooks/{account}", post(inbound::webhook))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

pub async fn run(config: Config) -> anyhow::Result<()> {
    let shutdown = shutdown_signal()?;
    let boxer = SecretBox::new(&config.secrets_key).context("build the secret box")?;
    let store = Arc::new(
        Store::connect(&config.database_url, boxer)
            .await
            .context("connect the store")?,
    );
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build the HTTP client")?;
    let clock = system_clock();
    let dispatcher = Dispatcher::new(
        store.clone(),
        Deliveries::new(HttpDelivery::new(client, DELIVERY_ATTEMPT_TIMEOUT)),
        clock.clone(),
        QueueSettings::default(),
    );
    tokio::spawn(trim_delivery_log_hourly(
        store.clone(),
        clock.clone(),
        config.delivery_log_retention,
    ));
    let state = AppState::new(store, dispatcher, Providers::new(), clock);
    state
        .reload()
        .await
        .context("load accounts, bots and routes")?;
    let listener = TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("bind {}", config.listen_addr))?;
    tracing::info!(listen_addr = %config.listen_addr, "listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
        .context("serve")
}

async fn trim_delivery_log_hourly(store: Arc<Store>, clock: Clock, retention: Duration) {
    let Ok(retention) = SignedDuration::try_from(retention) else {
        tracing::warn!("delivery log not trimmed: the retention is out of range");
        return;
    };
    let mut ticks = tokio::time::interval(LOG_TRIM_INTERVAL);
    loop {
        ticks.tick().await;
        let Ok(cutoff) = clock().checked_sub(retention) else {
            tracing::warn!("delivery log not trimmed: the cutoff is out of range");
            return;
        };
        if let Err(error) = store.trim_delivery_log(cutoff).await {
            tracing::warn!(%error, "could not trim the delivery log");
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
