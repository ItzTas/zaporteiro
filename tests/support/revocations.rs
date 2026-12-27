use zaporteiro::crypto::hash_token;
use zaporteiro::model::{Account, AccountId, Bot, BotId, ChatId};
use zaporteiro::rules::{ChatMatcher, SendGrant};

use crate::harness::{Harness, account, bot};

impl Harness {
    pub async fn disable_bot(&self) {
        self.store.upsert_bot(&bot("alpha", false)).await.unwrap();
    }

    pub async fn rotate_token(&self) {
        let rotated = Bot {
            token_hash: hash_token("rotated-token"),
            ..bot("alpha", true)
        };
        self.store.upsert_bot(&rotated).await.unwrap();
    }

    pub async fn remove_grant(&self, chat: &str) {
        let grant = SendGrant {
            bot: BotId("alpha".to_owned()),
            account: AccountId("main".to_owned()),
            matcher: ChatMatcher::Chat(ChatId(chat.to_owned())),
        };
        self.store.delete_grant(&grant).await.unwrap();
    }

    pub async fn disable_account(&self) {
        let stored = self.store.accounts().await.unwrap().remove(0);
        let disabled = Account {
            enabled: false,
            ..account("main", stored.base_url)
        };
        self.store.upsert_account(&disabled).await.unwrap();
    }
}
