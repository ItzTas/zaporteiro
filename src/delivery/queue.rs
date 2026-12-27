use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::contract::v1;
use crate::contract::{SCHEMA_VERSION, delivery_json};
use crate::delivery::{Deliveries, Delivery, DeliveryError};
use crate::envelope::Envelope;
use crate::model::{Bot, BotId, DeliveryTarget, Format};
use crate::secret::Secret;
use crate::store::{DeliveryLogRow, DeliveryStatus, Store};
use crate::timestamp::{Clock, to_proto};

pub struct QueueSettings {
    pub capacity: usize,
    pub max_bytes: usize,
    pub max_attempts: u32,
    pub backoff: Vec<Duration>,
}

impl Default for QueueSettings {
    fn default() -> Self {
        Self {
            capacity: 256,
            max_bytes: 32 * 1024 * 1024,
            max_attempts: 4,
            backoff: vec![
                Duration::from_secs(1),
                Duration::from_secs(5),
                Duration::from_secs(20),
            ],
        }
    }
}

pub type Audience = Arc<dyn Fn(&Envelope, &BotId) -> bool + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueStats {
    pub queued: usize,
    pub dropped: u64,
    pub delivered: u64,
    pub failed: u64,
    pub removed: u64,
}

#[derive(Clone)]
struct Route {
    target: DeliveryTarget,
    format: Format,
    signing: Secret,
}

impl Route {
    fn of(bot: &Bot) -> Option<Self> {
        Some(Self {
            target: bot.delivery.clone()?,
            format: bot.format,
            signing: bot.signing_secret.clone(),
        })
    }
}

struct Job {
    delivery_id: String,
    envelope: Arc<Envelope>,
}

impl Job {
    fn raw_bytes(&self) -> usize {
        self.envelope.raw.get().len()
    }
}

#[derive(Default)]
struct Waiting {
    jobs: VecDeque<Job>,
    bytes: usize,
}

impl Waiting {
    fn push(&mut self, job: Job, settings: &QueueSettings) -> u64 {
        self.bytes += job.raw_bytes();
        self.jobs.push_back(job);
        let mut dropped = 0;
        while self.jobs.len() > 1 && self.is_over(settings) {
            self.pop();
            dropped += 1;
        }
        dropped
    }

    fn pop(&mut self) -> Option<Job> {
        let job = self.jobs.pop_front()?;
        self.bytes -= job.raw_bytes();
        Some(job)
    }

    fn is_over(&self, settings: &QueueSettings) -> bool {
        self.jobs.len() > settings.capacity || self.bytes > settings.max_bytes
    }
}

struct Current {
    route: Route,
    audience: Audience,
}

enum Check {
    Send(Route),
    Removed,
    Gone,
}

struct Shared {
    queue: Mutex<Waiting>,
    wake: Notify,
    current: Mutex<Option<Current>>,
    dropped: AtomicU64,
    delivered: AtomicU64,
    failed: AtomicU64,
    removed: AtomicU64,
}

impl Shared {
    fn check(&self, bot: &BotId, envelope: &Envelope) -> Check {
        let current = locked(&self.current);
        let Some(current) = current.as_ref() else {
            return Check::Gone;
        };
        match (current.audience)(envelope, bot) {
            true => Check::Send(current.route.clone()),
            false => Check::Removed,
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Core {
    store: Arc<Store>,
    deliveries: Deliveries,
    clock: Clock,
    settings: QueueSettings,
}

pub struct Dispatcher {
    core: Arc<Core>,
    workers: Mutex<BTreeMap<BotId, Worker>>,
}

impl Dispatcher {
    pub fn new(
        store: Arc<Store>,
        deliveries: Deliveries,
        clock: Clock,
        settings: QueueSettings,
    ) -> Self {
        Self {
            core: Arc::new(Core {
                store,
                deliveries,
                clock,
                settings,
            }),
            workers: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn enqueue(&self, bot: &Bot, envelope: Arc<Envelope>) {
        let workers = locked(&self.workers);
        let Some(worker) = workers.get(&bot.id) else {
            if bot.delivery.is_some() {
                tracing::warn!(bot = %bot.id.0, "event not queued: the bot has no delivery worker");
            }
            return;
        };
        let job = Job {
            delivery_id: new_delivery_id(),
            envelope,
        };
        let dropped = locked(&worker.shared.queue).push(job, &self.core.settings);
        worker.shared.dropped.fetch_add(dropped, Ordering::Relaxed);
        worker.shared.wake.notify_one();
    }

    pub fn sync_bots(&self, bots: &[Bot], audience: Audience) {
        let wanted: BTreeMap<&BotId, Route> = bots
            .iter()
            .filter(|bot| bot.enabled)
            .filter_map(|bot| Some((&bot.id, Route::of(bot)?)))
            .collect();
        let mut workers = locked(&self.workers);
        workers.retain(|id, worker| {
            let kept = wanted.contains_key(id);
            if !kept {
                *locked(&worker.shared.current) = None;
            }
            kept
        });
        for (id, route) in wanted {
            let current = Current {
                route,
                audience: audience.clone(),
            };
            if let Some(worker) = workers.get(id) {
                *locked(&worker.shared.current) = Some(current);
                continue;
            }
            workers.insert(id.clone(), self.spawn_worker(id.clone(), current));
        }
    }

    pub fn stats(&self) -> BTreeMap<BotId, QueueStats> {
        locked(&self.workers)
            .iter()
            .map(|(id, worker)| (id.clone(), worker.stats()))
            .collect()
    }

    fn spawn_worker(&self, bot: BotId, current: Current) -> Worker {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Waiting::default()),
            wake: Notify::new(),
            current: Mutex::new(Some(current)),
            dropped: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            removed: AtomicU64::new(0),
        });
        let task = tokio::spawn(run(self.core.clone(), bot, shared.clone()));
        Worker { shared, task }
    }
}

impl Worker {
    fn stats(&self) -> QueueStats {
        QueueStats {
            queued: locked(&self.shared.queue).jobs.len(),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
            delivered: self.shared.delivered.load(Ordering::Relaxed),
            failed: self.shared.failed.load(Ordering::Relaxed),
            removed: self.shared.removed.load(Ordering::Relaxed),
        }
    }
}

enum End {
    Delivered,
    Failed(String),
    Removed,
}

struct Outcome {
    attempts: u32,
    end: End,
}

async fn run(core: Arc<Core>, bot: BotId, shared: Arc<Shared>) {
    loop {
        let next = locked(&shared.queue).pop();
        let Some(job) = next else {
            shared.wake.notified().await;
            continue;
        };
        process(&core, &bot, &shared, job).await;
    }
}

async fn process(core: &Core, bot: &BotId, shared: &Shared, job: Job) {
    let started = Instant::now();
    let Some(outcome) = attempt(core, bot, shared, &job).await else {
        return;
    };
    let latency = started.elapsed();
    let never_sent = outcome.attempts == 0 && matches!(outcome.end, End::Removed);
    let (status, counter, error_class) = match outcome.end {
        End::Delivered => (DeliveryStatus::Delivered, &shared.delivered, None),
        End::Failed(class) => (DeliveryStatus::Failed, &shared.failed, Some(class)),
        End::Removed => (
            DeliveryStatus::Failed,
            &shared.removed,
            Some("removed".to_owned()),
        ),
    };
    counter.fetch_add(1, Ordering::Relaxed);
    if never_sent {
        return;
    }
    let row = DeliveryLogRow {
        bot: bot.clone(),
        delivery_id: job.delivery_id,
        account: job.envelope.account.clone(),
        chat: job.envelope.chat.clone(),
        kind: job.envelope.kind,
        status,
        attempts: outcome.attempts,
        latency,
        error_class,
        at: (core.clock)(),
    };
    if let Err(error) = core.store.log_delivery(&row).await {
        tracing::warn!(
            bot = %row.bot.0,
            delivery_id = %row.delivery_id,
            %error,
            "could not write the delivery log row"
        );
    }
}

async fn attempt(core: &Core, bot: &BotId, shared: &Shared, job: &Job) -> Option<Outcome> {
    let settings = &core.settings;
    let mut attempts = 0;
    loop {
        let route = match shared.check(bot, &job.envelope) {
            Check::Send(route) => route,
            Check::Removed => {
                let end = End::Removed;
                return Some(Outcome { attempts, end });
            }
            Check::Gone => return None,
        };
        let Ok(body) = build_body(job, route.format) else {
            let end = End::Failed("body".to_owned());
            return Some(Outcome { attempts, end });
        };
        attempts += 1;
        let result = core
            .deliveries
            .deliver(
                &route.target,
                &route.signing,
                &job.delivery_id,
                Bytes::from(body),
            )
            .await;
        let Err(error) = result else {
            let end = End::Delivered;
            return Some(Outcome { attempts, end });
        };
        let retry = matches!(error, DeliveryError::Retryable(_));
        if !retry || attempts >= settings.max_attempts {
            let end = End::Failed(error.class().to_owned());
            return Some(Outcome { attempts, end });
        }
        let index = (attempts - 1) as usize;
        let wait = settings
            .backoff
            .get(index)
            .or(settings.backoff.last())
            .copied()
            .unwrap_or_default();
        tokio::time::sleep(wait).await;
    }
}

fn build_body(job: &Job, format: Format) -> Result<String, serde_json::Error> {
    let envelope = &job.envelope;
    let (with_event, with_raw) = match format {
        Format::Canonical => (true, false),
        Format::Raw(_) => (false, true),
        Format::Both(_) => (true, true),
    };
    let delivery = v1::Delivery {
        delivery_id: job.delivery_id.clone(),
        schema_version: SCHEMA_VERSION,
        account_id: envelope.account.0.clone(),
        provider: envelope.provider.to_string(),
        received_at: Some(to_proto(envelope.received_at)),
        event: with_event.then(|| envelope.event.clone()),
    };
    delivery_json(&delivery, with_raw.then_some(&*envelope.raw))
}

fn new_delivery_id() -> String {
    let mut bytes = [0u8; 16];
    rand::fill(&mut bytes);
    hex::encode(bytes)
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
