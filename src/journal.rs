use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::model::{AccountId, ChatId};
use crate::store::{DeliveryLogRow, Store};

const CAPACITY: usize = 4096;
const DISCARD_WARNING_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum Record {
    Delivery(DeliveryLogRow),
    Unmatched {
        account: AccountId,
        chat: ChatId,
        at: Timestamp,
    },
}

#[derive(Default)]
struct Discards {
    total: u64,
    warned: Option<Instant>,
}

#[derive(Clone)]
pub struct Journal {
    records: mpsc::Sender<Record>,
    discards: Arc<Mutex<Discards>>,
}

impl Journal {
    pub fn start(store: Arc<Store>) -> Self {
        let (journal, records) = Self::channel(CAPACITY);
        tokio::spawn(write(store, records));
        journal
    }

    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<Record>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let journal = Self {
            records: sender,
            discards: Arc::default(),
        };
        (journal, receiver)
    }

    pub fn add(&self, record: Record) {
        if self.records.try_send(record).is_err() {
            self.discarded();
        }
    }

    fn discarded(&self) {
        let mut discards = self.discards.lock().unwrap_or_else(PoisonError::into_inner);
        discards.total += 1;
        let due = discards
            .warned
            .is_none_or(|warned| warned.elapsed() >= DISCARD_WARNING_INTERVAL);
        if !due {
            return;
        }
        discards.warned = Some(Instant::now());
        tracing::warn!(
            discarded = discards.total,
            "log rows discarded so far: the database is not keeping up"
        );
    }
}

async fn write(store: Arc<Store>, mut records: mpsc::Receiver<Record>) {
    while let Some(record) = records.recv().await {
        match record {
            Record::Delivery(row) => write_delivery(&store, &row).await,
            Record::Unmatched { account, chat, at } => {
                if let Err(error) = store.record_unmatched(&account, &chat, at).await {
                    tracing::warn!(account = %account.0, %error, "could not record the unmatched chat");
                }
            }
        }
    }
}

async fn write_delivery(store: &Store, row: &DeliveryLogRow) {
    if let Err(error) = store.log_delivery(row).await {
        tracing::warn!(
            bot = %row.bot.0,
            delivery_id = %row.delivery_id,
            %error,
            "could not write the delivery log row"
        );
    }
}
