#[path = "support/log_capture.rs"]
mod log_capture;

use std::time::Duration;

use jiff::Timestamp;
use zaporteiro::journal::{Journal, Record};
use zaporteiro::model::{AccountId, ChatId};

use log_capture::{capture_logs, logged};

const WARNING: &str = "log rows discarded so far";

fn record(chat: &str) -> Record {
    Record::Unmatched {
        account: AccountId("main".to_owned()),
        chat: ChatId(chat.to_owned()),
        at: Timestamp::UNIX_EPOCH,
    }
}

fn chat_of(record: Record) -> String {
    match record {
        Record::Unmatched { chat, .. } => chat.0,
        Record::Delivery(row) => row.delivery_id,
    }
}

#[tokio::test(start_paused = true)]
async fn a_full_journal_discards_the_new_row_and_warns_once_a_minute() {
    capture_logs();
    let (journal, mut records) = Journal::channel(1);

    for chat in ["kept", "second", "third"] {
        journal.add(record(chat));
    }

    let logs = logged();
    assert_eq!(logs.matches(WARNING).count(), 1, "{logs}");
    assert!(logs.contains("discarded=1"), "{logs}");
    tokio::time::advance(Duration::from_secs(59)).await;
    journal.add(record("fourth"));
    assert_eq!(logged().matches(WARNING).count(), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    journal.add(record("fifth"));
    let logs = logged();
    assert_eq!(logs.matches(WARNING).count(), 2, "{logs}");
    assert!(logs.contains("discarded=4"), "{logs}");
    assert_eq!(chat_of(records.recv().await.unwrap()), "kept");
    assert!(records.try_recv().is_err());
}
