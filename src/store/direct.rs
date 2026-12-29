use jiff::{SignedDuration, Timestamp};
use tokio_postgres::GenericClient;

use crate::direct::{DirectAccess, DirectPermission, DirectSession};
use crate::model::{AccountId, BotId, ChatId};

use super::{Result, Store, StoreError, from_system_time, to_system_time};

pub const OPEN_SESSIONS_LIMIT: i64 = 32;

const LOCK_BOT: &str = "SELECT 1 FROM bots WHERE id = $1 FOR NO KEY UPDATE";

pub struct SessionRequest {
    pub bot: BotId,
    pub account: AccountId,
    pub name: String,
    pub group: ChatId,
    pub people: Vec<ChatId>,
    pub wanted: Option<SignedDuration>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Opening {
    Open { until: Timestamp },
    NotPermitted,
    OfAnotherGroup,
    TooMany,
}

impl Store {
    pub async fn direct_permissions(&self) -> Result<Vec<DirectPermission>> {
        self.connections
            .call(async |client| read_permissions(&***client).await)
            .await
    }

    pub async fn direct_sessions(&self) -> Result<Vec<DirectSession>> {
        self.connections
            .call(async |client| read_sessions(&***client).await)
            .await
    }

    pub async fn set_direct_permission(&self, permission: &DirectPermission) -> Result<()> {
        let DirectPermission {
            bot,
            account,
            group,
            minutes,
        } = permission;
        let minutes = i32::from(*minutes);
        self.connections
            .call(async |client| {
                let tx = client.transaction().await?;
                tx.execute(LOCK_BOT, &[&bot.0]).await?;
                tx.execute(
                    "INSERT INTO direct_permissions (bot, account, group_id, minutes)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (bot, account, group_id) DO UPDATE SET
                         minutes = EXCLUDED.minutes",
                    &[&bot.0, &account.0, &group.0, &minutes],
                )
                .await?;
                tx.execute(
                    "UPDATE direct_sessions
                     SET expires_at = least(expires_at, opened_at + make_interval(mins => $4))
                     WHERE bot = $1 AND account = $2 AND group_id = $3",
                    &[&bot.0, &account.0, &group.0, &minutes],
                )
                .await?;
                tx.commit().await?;
                Ok(())
            })
            .await
    }

    pub async fn delete_direct_permission(
        &self,
        bot: &BotId,
        account: &AccountId,
        group: &ChatId,
    ) -> Result<()> {
        self.connections
            .call(async |client| {
                client
                    .execute(
                        "DELETE FROM direct_permissions
                         WHERE bot = $1 AND account = $2 AND group_id = $3",
                        &[&bot.0, &account.0, &group.0],
                    )
                    .await?;
                Ok(())
            })
            .await
    }

    pub async fn open_direct_session(
        &self,
        request: &SessionRequest,
        now: Timestamp,
    ) -> Result<Opening> {
        let SessionRequest {
            bot,
            account,
            name,
            group,
            people,
            wanted,
        } = request;
        let people: Vec<&str> = people.iter().map(|person| person.0.as_str()).collect();
        // Postgres keeps microseconds, and the answer must name the end that is stored.
        let now = Timestamp::from_microsecond(now.as_microsecond())
            .map_err(|_| StoreError::InvalidValue("timestamp"))?;
        let at = to_system_time(now)?;
        self.connections
            .call(async |client| {
                let tx = client.transaction().await?;
                tx.execute(LOCK_BOT, &[&bot.0]).await?;
                let permission = tx
                    .query_opt(
                        "SELECT minutes FROM direct_permissions
                         WHERE bot = $1 AND account = $2 AND group_id = $3
                         FOR SHARE",
                        &[&bot.0, &account.0, &group.0],
                    )
                    .await?;
                let Some(permission) = permission else {
                    return Ok(Opening::NotPermitted);
                };
                let open = tx
                    .query(
                        "SELECT name, group_id, opened_at FROM direct_sessions
                         WHERE bot = $1 AND account = $2 AND expires_at > $3",
                        &[&bot.0, &account.0, &at],
                    )
                    .await?;
                let same = open
                    .iter()
                    .find(|row| row.get::<_, &str>("name") == name.as_str());
                if same.is_some_and(|row| row.get::<_, &str>("group_id") != group.0) {
                    return Ok(Opening::OfAnotherGroup);
                }
                if same.is_none() && open.len() as i64 >= OPEN_SESSIONS_LIMIT {
                    return Ok(Opening::TooMany);
                }
                let opened_at = match same {
                    Some(row) => from_system_time(row.get("opened_at"))?,
                    None => now,
                };
                let limit = SignedDuration::from_mins(i64::from(permission.get::<_, i32>(0)));
                let until = ending(opened_at, limit, now, *wanted)
                    .ok_or(StoreError::InvalidValue("session end"))?;
                tx.execute(
                    "INSERT INTO direct_sessions
                         (bot, account, name, group_id, people, opened_at, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (bot, account, name) DO UPDATE SET
                         group_id = EXCLUDED.group_id,
                         people = EXCLUDED.people,
                         opened_at = EXCLUDED.opened_at,
                         expires_at = EXCLUDED.expires_at",
                    &[
                        &bot.0,
                        &account.0,
                        name,
                        &group.0,
                        &people,
                        &to_system_time(opened_at)?,
                        &to_system_time(until)?,
                    ],
                )
                .await?;
                tx.commit().await?;
                Ok(Opening::Open { until })
            })
            .await
    }

    pub async fn close_direct_session(
        &self,
        bot: &BotId,
        account: &AccountId,
        name: &str,
    ) -> Result<bool> {
        self.connections
            .call(async |client| {
                let closed = client
                    .execute(
                        "DELETE FROM direct_sessions
                         WHERE bot = $1 AND account = $2 AND name = $3",
                        &[&bot.0, &account.0, &name],
                    )
                    .await?;
                Ok(closed > 0)
            })
            .await
    }

    pub async fn trim_direct_sessions(&self, now: Timestamp) -> Result<u64> {
        let now = to_system_time(now)?;
        self.connections
            .call(async |client| {
                Ok(client
                    .execute(
                        "DELETE FROM direct_sessions
                         WHERE (bot, account, name) IN (
                             SELECT bot, account, name FROM direct_sessions
                             WHERE expires_at <= $1
                             FOR UPDATE SKIP LOCKED
                         )",
                        &[&now],
                    )
                    .await?)
            })
            .await
    }
}

fn ending(
    opened_at: Timestamp,
    limit: SignedDuration,
    now: Timestamp,
    wanted: Option<SignedDuration>,
) -> Option<Timestamp> {
    let latest = opened_at.checked_add(limit).ok()?;
    let Some(wanted) = wanted else {
        return Some(latest);
    };
    Some(latest.min(now.checked_add(wanted).ok()?))
}

pub(super) async fn read_direct_access(client: &impl GenericClient) -> Result<DirectAccess> {
    let (permissions, sessions) =
        tokio::try_join!(read_permissions(client), read_sessions(client))?;
    Ok(DirectAccess::new(permissions, sessions))
}

async fn read_permissions(client: &impl GenericClient) -> Result<Vec<DirectPermission>> {
    let rows = client
        .query(
            "SELECT bot, account, group_id, minutes FROM direct_permissions
             ORDER BY bot, account, group_id",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            Ok(DirectPermission {
                bot: BotId(row.get("bot")),
                account: AccountId(row.get("account")),
                group: ChatId(row.get("group_id")),
                minutes: u16::try_from(row.get::<_, i32>("minutes"))
                    .map_err(|_| StoreError::InvalidValue("direct permission minutes"))?,
            })
        })
        .collect()
}

async fn read_sessions(client: &impl GenericClient) -> Result<Vec<DirectSession>> {
    let rows = client
        .query(
            "SELECT bot, account, name, group_id, people, opened_at, expires_at
             FROM direct_sessions
             ORDER BY bot, account, opened_at, name",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let people: Vec<String> = row.get("people");
            Ok(DirectSession {
                bot: BotId(row.get("bot")),
                account: AccountId(row.get("account")),
                name: row.get("name"),
                group: ChatId(row.get("group_id")),
                people: people.into_iter().map(ChatId).collect(),
                opened_at: from_system_time(row.get("opened_at"))?,
                expires_at: from_system_time(row.get("expires_at"))?,
            })
        })
        .collect()
}
