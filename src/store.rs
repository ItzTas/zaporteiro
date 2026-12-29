use std::collections::BTreeSet;
use std::error::Error;
use std::io;
use std::time::{Duration, SystemTime};

use deadpool_postgres::{BuildError, PoolError, Transaction};
use jiff::Timestamp;
use reqwest::Url;
use serde_json::Value;
use tokio_postgres::{GenericClient, IsolationLevel, Row};

use crate::crypto::{CryptoError, SecretBox};
use crate::direct::DirectAccess;
use crate::envelope::EventKind;
use crate::identity::LidPhone;
use crate::model::{
    Account, AccountId, Bot, BotId, ChatId, DeliveryTarget, Format, ModelError, ProviderKind,
    RouteId,
};
use crate::rules::{
    ChatMatcher, CompiledConditions, Conditions, RawOperation, RawPermission, Route, RuleSet,
    SendGrant,
};
use crate::secret::Secret;

use self::connections::Connections;

mod connections;
pub mod direct;

const MIGRATIONS: &[(i32, &str)] = &[(1, include_str!("../sql/schema/00001_init.sql"))];

const MIGRATION_LOCK: &str = "SELECT pg_advisory_xact_lock(7203394012);
CREATE TABLE IF NOT EXISTS schema_migrations (version integer PRIMARY KEY)";

const ROUTING_LOCK: &str = "LOCK TABLE accounts, bots, routes, route_bots, send_grants, raw_permissions, direct_permissions, direct_sessions IN SHARE MODE";

const BOT_SELECT: &str =
    "SELECT id, name, delivery_url, format, token_hash, signing_secret, enabled FROM bots";

const ROUTE_SELECT: &str = "SELECT r.id, r.account, r.matcher, r.chat_id, r.conditions, r.enabled,
    coalesce(array_agg(rb.bot ORDER BY rb.bot) FILTER (WHERE rb.bot IS NOT NULL), '{}'::text[]) AS bots
FROM routes r
LEFT JOIN route_bots rb ON rb.route = r.id
GROUP BY r.id
ORDER BY r.id";

const DELIVERY_SELECT: &str = "SELECT bot, delivery_id, account, chat_id, event_kind, status, attempts, latency_ms, error_class, logged_at FROM delivery_log";

const TRIM_DELIVERIES: &str = "DELETE FROM delivery_log
    WHERE id IN (SELECT id FROM delivery_log WHERE logged_at < $1 LIMIT $2)";

const TRIM_UNMATCHED: &str = "DELETE FROM unmatched_events
    WHERE (account, chat_id) IN
        (SELECT account, chat_id FROM unmatched_events WHERE last_seen < $1 LIMIT $2)
      AND last_seen < $1";

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the database URL is not valid")]
    InvalidUrl,
    #[error("could not create the connection pool: {0}")]
    BuildPool(#[from] BuildError),
    #[error("could not get a database connection: {}", pool_cause(.0))]
    Pool(PoolError),
    #[error("the database did not answer in time")]
    Unanswered,
    #[error("database error: {}", database_cause(.0))]
    Database(tokio_postgres::Error),
    #[error("secret handling failed: {0}")]
    Crypto(#[from] CryptoError),
    #[error("stored value is not valid: {0}")]
    Model(#[from] ModelError),
    #[error("invalid {0}")]
    InvalidValue(&'static str),
    #[error("route {route} has conditions that no longer validate: {reason}")]
    InvalidConditions { route: i64, reason: String },
    #[error("route {0} does not exist")]
    RouteNotFound(i64),
}

impl From<PoolError> for StoreError {
    fn from(error: PoolError) -> Self {
        StoreError::Pool(error)
    }
}

impl From<tokio_postgres::Error> for StoreError {
    fn from(error: tokio_postgres::Error) -> Self {
        StoreError::Database(error)
    }
}

impl StoreError {
    pub(crate) fn may_have_saved(&self) -> bool {
        match self {
            StoreError::Unanswered => true,
            StoreError::Database(error) => error.code().is_none(),
            _ => false,
        }
    }
}

fn pool_cause(error: &PoolError) -> String {
    match error {
        PoolError::Backend(error) => database_cause(error),
        PoolError::Timeout(_) => "timed out".to_owned(),
        _ => "the pool cannot be used".to_owned(),
    }
}

fn database_cause(error: &tokio_postgres::Error) -> String {
    if let Some(code) = error.code() {
        return format!("SQLSTATE {}", code.code());
    }
    error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .map_or_else(|| error.to_string(), |source| source.kind().to_string())
}

#[derive(Clone, Debug)]
pub struct NewRoute {
    pub account: AccountId,
    pub matcher: ChatMatcher,
    pub conditions: CompiledConditions,
    pub bots: BTreeSet<BotId>,
    pub enabled: bool,
}

pub struct Routing {
    pub accounts: Vec<Account>,
    pub bots: Vec<Bot>,
    pub rules: RuleSet,
    pub direct: DirectAccess,
    pub pairs: Vec<(AccountId, LidPhone)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryStatus {
    Delivered,
    Failed,
}

impl DeliveryStatus {
    fn as_str(self) -> &'static str {
        match self {
            DeliveryStatus::Delivered => "delivered",
            DeliveryStatus::Failed => "failed",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        [DeliveryStatus::Delivered, DeliveryStatus::Failed]
            .into_iter()
            .find(|status| status.as_str() == text)
            .ok_or(StoreError::InvalidValue("delivery status"))
    }
}

#[derive(Clone, Debug)]
pub struct DeliveryLogRow {
    pub bot: BotId,
    pub delivery_id: String,
    pub account: AccountId,
    pub chat: Option<ChatId>,
    pub kind: EventKind,
    pub status: DeliveryStatus,
    pub attempts: u32,
    pub latency: Duration,
    pub error_class: Option<String>,
    pub at: Timestamp,
}

#[derive(Clone, Debug)]
pub struct UnmatchedRow {
    pub chat: ChatId,
    pub last_seen: Timestamp,
    pub count: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct StoreLimits {
    pub answer: Duration,
    pub migration: Duration,
    pub trim_batch: u32,
}

impl Default for StoreLimits {
    fn default() -> Self {
        Self {
            answer: Duration::from_secs(10),
            migration: Duration::from_secs(60),
            trim_batch: 10_000,
        }
    }
}

pub struct Store {
    connections: Connections,
    boxer: SecretBox,
    trim_batch: u32,
}

impl Store {
    pub async fn connect(url: &Secret, boxer: SecretBox, limits: StoreLimits) -> Result<Self> {
        let config: tokio_postgres::Config =
            url.expose().parse().map_err(|_| StoreError::InvalidUrl)?;
        let connections = Connections::new(config, limits.answer)?;
        let store = Self {
            connections,
            boxer,
            trim_batch: limits.trim_batch,
        };
        store.migrate(limits.migration).await?;
        Ok(store)
    }

    async fn migrate(&self, limit: Duration) -> Result<()> {
        self.connections
            .call_within(limit, async |client| {
                let tx = client.transaction().await?;
                let wait = format!("SET LOCAL statement_timeout = {}", limit.as_millis());
                tx.batch_execute(&wait).await?;
                tx.batch_execute(MIGRATION_LOCK).await?;
                let applied: BTreeSet<i32> = tx
                    .query("SELECT version FROM schema_migrations", &[])
                    .await?
                    .iter()
                    .map(|row| row.get(0))
                    .collect();
                for (version, sql) in MIGRATIONS
                    .iter()
                    .filter(|(version, _)| !applied.contains(version))
                {
                    tx.batch_execute(sql).await?;
                    tx.execute(
                        "INSERT INTO schema_migrations (version) VALUES ($1)",
                        &[version],
                    )
                    .await?;
                }
                tx.commit().await?;
                Ok(())
            })
            .await
    }

    pub async fn accounts(&self) -> Result<Vec<Account>> {
        self.connections
            .call(async |client| self.read_accounts(&***client).await)
            .await
    }

    async fn read_accounts(&self, client: &impl GenericClient) -> Result<Vec<Account>> {
        let rows = client
            .query(
                "SELECT id, provider, base_url, token, webhook_secret, enabled FROM accounts ORDER BY id",
                &[],
            )
            .await?;
        rows.iter().map(|row| self.account_from(row)).collect()
    }

    pub async fn upsert_account(&self, account: &Account) -> Result<()> {
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "INSERT INTO accounts
                     (id, provider, base_url, token, webhook_secret, enabled)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (id) DO UPDATE SET
                     provider = EXCLUDED.provider,
                     base_url = EXCLUDED.base_url,
                     token = EXCLUDED.token,
                     webhook_secret = EXCLUDED.webhook_secret,
                     enabled = EXCLUDED.enabled",
                        &[
                            &account.id.0,
                            &account.provider.to_string(),
                            &account.base_url.as_str(),
                            &self.boxer.seal(&account.token),
                            &self.boxer.seal(&account.webhook_secret),
                            &account.enabled,
                        ],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn delete_account(&self, id: &AccountId) -> Result<()> {
        self.connections
            .call(async |client| {
                client
                    .execute("DELETE FROM accounts WHERE id = $1", &[&id.0])
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn bots(&self) -> Result<Vec<Bot>> {
        self.connections
            .call(async |client| self.read_bots(&***client).await)
            .await
    }

    async fn read_bots(&self, client: &impl GenericClient) -> Result<Vec<Bot>> {
        let rows = client
            .query(&format!("{BOT_SELECT} ORDER BY id"), &[])
            .await?;
        rows.iter().map(|row| self.bot_from(row)).collect()
    }

    pub async fn upsert_bot(&self, bot: &Bot) -> Result<()> {
        let delivery_url = bot
            .delivery
            .as_ref()
            .map(|DeliveryTarget::Http { url }| url.as_str());
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "INSERT INTO bots
                     (id, name, delivery_url, format, token_hash, signing_secret, enabled)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (id) DO UPDATE SET
                     name = EXCLUDED.name,
                     delivery_url = EXCLUDED.delivery_url,
                     format = EXCLUDED.format,
                     token_hash = EXCLUDED.token_hash,
                     signing_secret = EXCLUDED.signing_secret,
                     enabled = EXCLUDED.enabled",
                        &[
                            &bot.id.0,
                            &bot.name,
                            &delivery_url,
                            &bot.format.to_string(),
                            &bot.token_hash.as_slice(),
                            &self.boxer.seal(&bot.signing_secret),
                            &bot.enabled,
                        ],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn delete_bot(&self, id: &BotId) -> Result<()> {
        self.connections
            .call(async |client| {
                client
                    .execute("DELETE FROM bots WHERE id = $1", &[&id.0])
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn routes(&self) -> Result<Vec<Route>> {
        self.connections
            .call(async |client| read_routes(&***client).await)
            .await
    }

    pub async fn insert_route(&self, route: NewRoute) -> Result<RouteId> {
        let (matcher, chat_id) = matcher_columns(&route.matcher);
        let document = conditions_document(&route.conditions);
        self.connections
            .call(async |client| {
                let tx = client.transaction().await?;
                let id: i64 = tx
                    .query_one(
                        "INSERT INTO routes (account, matcher, chat_id, conditions, enabled)
                 VALUES ($1, $2, $3, $4, $5) RETURNING id",
                        &[
                            &route.account.0,
                            &matcher,
                            &chat_id,
                            &document,
                            &route.enabled,
                        ],
                    )
                    .await?
                    .get(0);
                set_route_bots(&tx, id, &route.bots).await?;
                tx.commit().await?;
                Ok(RouteId(id))
            })
            .await
    }

    pub async fn update_route(&self, route: &Route) -> Result<()> {
        let (matcher, chat_id) = matcher_columns(&route.matcher);
        let document = conditions_document(&route.conditions);
        self.connections
            .call(async |client| {
                let tx = client.transaction().await?;
                let updated = tx
                    .execute(
                        "UPDATE routes
                 SET account = $2, matcher = $3, chat_id = $4, conditions = $5, enabled = $6
                 WHERE id = $1",
                        &[
                            &route.id.0,
                            &route.account.0,
                            &matcher,
                            &chat_id,
                            &document,
                            &route.enabled,
                        ],
                    )
                    .await?;
                if updated == 0 {
                    return Err(StoreError::RouteNotFound(route.id.0));
                }
                tx.execute("DELETE FROM route_bots WHERE route = $1", &[&route.id.0])
                    .await?;
                set_route_bots(&tx, route.id.0, &route.bots).await?;
                tx.commit().await?;
                Ok(())
            })
            .await
    }

    pub async fn delete_route(&self, id: RouteId) -> Result<()> {
        self.connections
            .call(async |client| {
                client
                    .execute("DELETE FROM routes WHERE id = $1", &[&id.0])
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn grants(&self) -> Result<Vec<SendGrant>> {
        self.connections
            .call(async |client| read_grants(&***client).await)
            .await
    }

    pub async fn insert_grant(&self, grant: &SendGrant) -> Result<()> {
        let (matcher, chat_id) = matcher_columns(&grant.matcher);
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "INSERT INTO send_grants (bot, account, matcher, chat_id)
                 VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                        &[&grant.bot.0, &grant.account.0, &matcher, &chat_id],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn delete_grant(&self, grant: &SendGrant) -> Result<()> {
        let (matcher, chat_id) = matcher_columns(&grant.matcher);
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "DELETE FROM send_grants
                 WHERE bot = $1 AND account = $2 AND matcher = $3
                   AND chat_id IS NOT DISTINCT FROM $4::text",
                        &[&grant.bot.0, &grant.account.0, &matcher, &chat_id],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn raw_permissions(&self) -> Result<Vec<RawPermission>> {
        self.connections
            .call(async |client| read_raw_permissions(&***client).await)
            .await
    }

    pub async fn set_raw_permission(&self, permission: &RawPermission) -> Result<()> {
        let (bot, account) = (&permission.bot.0, &permission.account.0);
        let operations: Vec<&str> = permission
            .operations
            .iter()
            .map(|operation| operation.0.as_str())
            .collect();
        self.connections
            .call(async |client| {
                let tx = client.transaction().await?;
                tx.execute("SELECT 1 FROM bots WHERE id = $1 FOR NO KEY UPDATE", &[bot])
                    .await?;
                tx.execute(
                    "DELETE FROM raw_permissions WHERE bot = $1 AND account = $2",
                    &[bot, account],
                )
                .await?;
                tx.execute(
                    "INSERT INTO raw_permissions (bot, account, operation)
             SELECT $1, $2, unnest($3::text[])",
                    &[bot, account, &operations],
                )
                .await?;
                tx.commit().await?;
                Ok(())
            })
            .await
    }

    pub async fn load_routing(&self) -> Result<Routing> {
        self.connections
            .call(async |client| {
                let tx = client
                    .build_transaction()
                    .isolation_level(IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await?;
                tx.batch_execute(ROUTING_LOCK).await?;
                let reads = tokio::try_join!(
                    self.read_accounts(&*tx),
                    self.read_bots(&*tx),
                    read_routes(&*tx),
                    read_grants(&*tx),
                    read_raw_permissions(&*tx),
                    direct::read_direct_access(&*tx),
                    read_lid_phones(&*tx)
                );
                tx.commit().await?;
                let (accounts, bots, routes, grants, raw_permissions, direct, pairs) = reads?;
                let rules = RuleSet::new(routes, grants, raw_permissions, &bots);
                Ok(Routing {
                    accounts,
                    bots,
                    rules,
                    direct,
                    pairs,
                })
            })
            .await
    }

    pub async fn save_lid_phone(&self, account: &AccountId, pair: &LidPhone) -> Result<()> {
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "WITH replaced AS (
                     DELETE FROM lid_phones
                     WHERE account = $1 AND (lid = $2 OR phone = $3)
                     RETURNING 1
                 )
                 INSERT INTO lid_phones (account, lid, phone)
                 SELECT $1, $2, $3 FROM (SELECT count(*) FROM replaced) AS removed
                 WHERE EXISTS (SELECT 1 FROM accounts WHERE id = $1)",
                        &[&account.0, &pair.lid.0, &pair.phone.0],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn log_delivery(&self, row: &DeliveryLogRow) -> Result<()> {
        let attempts =
            i32::try_from(row.attempts).map_err(|_| StoreError::InvalidValue("attempts"))?;
        let latency_ms = i64::try_from(row.latency.as_millis())
            .map_err(|_| StoreError::InvalidValue("latency"))?;
        let logged_at = to_system_time(row.at)?;
        let chat_id = row.chat.as_ref().map(|chat| chat.0.as_str());
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "INSERT INTO delivery_log
                     (bot, delivery_id, account, chat_id, event_kind, status, attempts,
                      latency_ms, error_class, logged_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                        &[
                            &row.bot.0,
                            &row.delivery_id,
                            &row.account.0,
                            &chat_id,
                            &event_kind_name(row.kind),
                            &row.status.as_str(),
                            &attempts,
                            &latency_ms,
                            &row.error_class,
                            &logged_at,
                        ],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn recent_deliveries(
        &self,
        bot: Option<&BotId>,
        limit: u32,
    ) -> Result<Vec<DeliveryLogRow>> {
        let bot = bot.map(|bot| bot.0.as_str());
        self.connections
            .call(async |client| {
                let rows = client
                    .query(
                        &format!(
                            "{DELIVERY_SELECT}
                     WHERE ($1::text IS NULL OR bot = $1)
                     ORDER BY logged_at DESC, id DESC
                     LIMIT $2"
                        ),
                        &[&bot, &i64::from(limit)],
                    )
                    .await?;
                rows.iter().map(delivery_from).collect()
            })
            .await
    }

    pub async fn trim_activity(&self, older_than: Timestamp) -> Result<u64> {
        let cutoff = to_system_time(older_than)?;
        let rows = self.delete_in_batches(TRIM_DELIVERIES, cutoff).await?;
        let chats = self.delete_in_batches(TRIM_UNMATCHED, cutoff).await?;
        Ok(rows + chats)
    }

    async fn delete_in_batches(&self, statement: &str, cutoff: SystemTime) -> Result<u64> {
        let batch = i64::from(self.trim_batch);
        let full = u64::from(self.trim_batch);
        let mut deleted = 0;
        loop {
            let removed = self
                .connections
                .call(async |client| Ok(client.execute(statement, &[&cutoff, &batch]).await?))
                .await?;
            deleted += removed;
            if removed < full {
                return Ok(deleted);
            }
        }
    }

    pub async fn record_unmatched(
        &self,
        account: &AccountId,
        chat: &ChatId,
        at: Timestamp,
    ) -> Result<()> {
        let seen = to_system_time(at)?;
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "INSERT INTO unmatched_events (account, chat_id, last_seen, count)
                 SELECT id, $2::text, $3::timestamptz, 1 FROM accounts WHERE id = $1
                 FOR KEY SHARE
                 ON CONFLICT (account, chat_id) DO UPDATE SET
                     last_seen = GREATEST(unmatched_events.last_seen, EXCLUDED.last_seen),
                     count = unmatched_events.count + 1",
                        &[&account.0, &chat.0, &seen],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn unmatched(&self, account: &AccountId, limit: u32) -> Result<Vec<UnmatchedRow>> {
        self.connections
            .call(async |client| {
                let rows = client
                    .query(
                        "SELECT chat_id, last_seen, count FROM unmatched_events
                 WHERE account = $1
                 ORDER BY last_seen DESC, chat_id
                 LIMIT $2",
                        &[&account.0, &i64::from(limit)],
                    )
                    .await?;
                rows.iter()
                    .map(|row| {
                        Ok(UnmatchedRow {
                            chat: ChatId(row.get("chat_id")),
                            last_seen: from_system_time(row.get("last_seen"))?,
                            count: u64::try_from(row.get::<_, i64>("count"))
                                .map_err(|_| StoreError::InvalidValue("unmatched count"))?,
                        })
                    })
                    .collect()
            })
            .await
    }

    fn account_from(&self, row: &Row) -> Result<Account> {
        let provider: String = row.get("provider");
        let base_url: String = row.get("base_url");
        Ok(Account {
            id: AccountId(row.get("id")),
            provider: provider.parse::<ProviderKind>()?,
            base_url: base_url
                .parse::<Url>()
                .map_err(|_| StoreError::InvalidValue("account base URL"))?,
            token: self.boxer.open(row.get("token"))?,
            webhook_secret: self.boxer.open(row.get("webhook_secret"))?,
            enabled: row.get("enabled"),
        })
    }

    fn bot_from(&self, row: &Row) -> Result<Bot> {
        let delivery_url: Option<String> = row.get("delivery_url");
        let format: String = row.get("format");
        let token_hash: Vec<u8> = row.get("token_hash");
        Ok(Bot {
            id: BotId(row.get("id")),
            name: row.get("name"),
            delivery: delivery_url
                .map(|url| {
                    url.parse::<Url>()
                        .map(|url| DeliveryTarget::Http { url })
                        .map_err(|_| StoreError::InvalidValue("bot delivery URL"))
                })
                .transpose()?,
            format: format.parse::<Format>()?,
            token_hash: token_hash
                .try_into()
                .map_err(|_| StoreError::InvalidValue("bot token hash"))?,
            signing_secret: self.boxer.open(row.get("signing_secret"))?,
            enabled: row.get("enabled"),
        })
    }
}

async fn read_routes(client: &impl GenericClient) -> Result<Vec<Route>> {
    let rows = client.query(ROUTE_SELECT, &[]).await?;
    rows.iter().map(route_from).collect()
}

async fn read_grants(client: &impl GenericClient) -> Result<Vec<SendGrant>> {
    let rows = client
        .query(
            "SELECT bot, account, matcher, chat_id FROM send_grants
             ORDER BY bot, account, matcher, chat_id",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(SendGrant {
                bot: BotId(row.get("bot")),
                account: AccountId(row.get("account")),
                matcher: matcher_from_columns(row.get("matcher"), row.get("chat_id"))?,
            })
        })
        .collect()
}

async fn read_raw_permissions(client: &impl GenericClient) -> Result<Vec<RawPermission>> {
    let rows = client
        .query(
            "SELECT bot, account, array_agg(operation ORDER BY operation) AS operations
             FROM raw_permissions
             GROUP BY bot, account
             ORDER BY bot, account",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let operations: Vec<String> = row.get("operations");
            RawPermission {
                bot: BotId(row.get("bot")),
                account: AccountId(row.get("account")),
                operations: operations.into_iter().map(RawOperation).collect(),
            }
        })
        .collect())
}

async fn read_lid_phones(client: &impl GenericClient) -> Result<Vec<(AccountId, LidPhone)>> {
    let rows = client
        .query(
            "SELECT account, lid, phone FROM lid_phones ORDER BY account, lid",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let pair = LidPhone {
                lid: ChatId(row.get("lid")),
                phone: ChatId(row.get("phone")),
            };
            (AccountId(row.get("account")), pair)
        })
        .collect())
}

fn route_from(row: &Row) -> Result<Route> {
    let id: i64 = row.get("id");
    let invalid = |reason: String| StoreError::InvalidConditions { route: id, reason };
    let document: Value = row.get("conditions");
    let conditions = serde_json::from_value::<Conditions>(document)
        .map_err(|error| invalid(error.to_string()))?
        .validate()
        .map_err(|error| invalid(error.to_string()))?;
    let bots: Vec<String> = row.get("bots");
    Ok(Route {
        id: RouteId(id),
        account: AccountId(row.get("account")),
        matcher: matcher_from_columns(row.get("matcher"), row.get("chat_id"))?,
        conditions,
        bots: bots.into_iter().map(BotId).collect(),
        enabled: row.get("enabled"),
    })
}

fn delivery_from(row: &Row) -> Result<DeliveryLogRow> {
    let kind: String = row.get("event_kind");
    let status: String = row.get("status");
    let chat_id: Option<String> = row.get("chat_id");
    Ok(DeliveryLogRow {
        bot: BotId(row.get("bot")),
        delivery_id: row.get("delivery_id"),
        account: AccountId(row.get("account")),
        chat: chat_id.map(ChatId),
        kind: serde_json::from_value(Value::String(kind))
            .map_err(|_| StoreError::InvalidValue("event kind"))?,
        status: DeliveryStatus::parse(&status)?,
        attempts: u32::try_from(row.get::<_, i32>("attempts"))
            .map_err(|_| StoreError::InvalidValue("attempts"))?,
        latency: Duration::from_millis(
            u64::try_from(row.get::<_, i64>("latency_ms"))
                .map_err(|_| StoreError::InvalidValue("latency"))?,
        ),
        error_class: row.get("error_class"),
        at: from_system_time(row.get("logged_at"))?,
    })
}

async fn set_route_bots(tx: &Transaction<'_>, route: i64, bots: &BTreeSet<BotId>) -> Result<()> {
    let bots: Vec<&str> = bots.iter().map(|bot| bot.0.as_str()).collect();
    tx.execute(
        "INSERT INTO route_bots (route, bot) SELECT $1, unnest($2::text[])",
        &[&route, &bots],
    )
    .await?;
    Ok(())
}

fn conditions_document(conditions: &CompiledConditions) -> Value {
    serde_json::to_value(conditions.source()).expect("conditions serialize to JSON")
}

fn matcher_columns(matcher: &ChatMatcher) -> (&'static str, Option<&str>) {
    match matcher {
        ChatMatcher::Chat(chat) => ("chat", Some(chat.0.as_str())),
        ChatMatcher::AllGroups => ("all_groups", None),
        ChatMatcher::AllDirect => ("all_direct", None),
        ChatMatcher::Account => ("account", None),
    }
}

fn matcher_from_columns(matcher: &str, chat_id: Option<String>) -> Result<ChatMatcher> {
    match (matcher, chat_id) {
        ("chat", Some(chat)) => Ok(ChatMatcher::Chat(ChatId(chat))),
        ("all_groups", None) => Ok(ChatMatcher::AllGroups),
        ("all_direct", None) => Ok(ChatMatcher::AllDirect),
        ("account", None) => Ok(ChatMatcher::Account),
        _ => Err(StoreError::InvalidValue("matcher")),
    }
}

fn event_kind_name(kind: EventKind) -> String {
    serde_json::to_string(&kind)
        .expect("an event kind serializes to its name")
        .trim_matches('"')
        .to_owned()
}

fn to_system_time(at: Timestamp) -> Result<SystemTime> {
    SystemTime::try_from(at).map_err(|_| StoreError::InvalidValue("timestamp"))
}

fn from_system_time(at: SystemTime) -> Result<Timestamp> {
    Timestamp::try_from(at).map_err(|_| StoreError::InvalidValue("timestamp"))
}
