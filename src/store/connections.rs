use std::time::Duration;

use deadpool_postgres::{Client, Manager, Object, Pool, PoolError, TimeoutType};
use tokio::time::{Instant, timeout_at};
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

use super::{Result, StoreError};

const POOL_SIZE: usize = 4;

pub(super) struct Connections {
    pool: Pool,
    limit: Duration,
}

struct Lent(Option<Client>);

impl Drop for Lent {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            drop(Object::take(client));
        }
    }
}

impl Connections {
    pub(super) fn new(mut config: tokio_postgres::Config, limit: Duration) -> Result<Self> {
        let millis = limit.as_millis();
        let server_limits = format!(
            "-c statement_timeout={millis} -c idle_in_transaction_session_timeout={millis}"
        );
        let options = match config.get_options() {
            Some(options) => format!("{options} {server_limits}"),
            None => server_limits,
        };
        config.options(options);
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(POOL_SIZE)
            .build()?;
        Ok(Self { pool, limit })
    }

    pub(super) async fn call<T>(
        &self,
        work: impl AsyncFnOnce(&mut Client) -> Result<T>,
    ) -> Result<T> {
        self.call_within(self.limit, work).await
    }

    pub(super) async fn call_within<T>(
        &self,
        limit: Duration,
        work: impl AsyncFnOnce(&mut Client) -> Result<T>,
    ) -> Result<T> {
        let deadline = Instant::now() + limit;
        let client = timeout_at(deadline, self.pool.get())
            .await
            .map_err(|_| PoolError::Timeout(TimeoutType::Wait))??;
        let mut lent = Lent(Some(client));
        let client = lent.0.as_mut().expect("the connection is still lent");
        let answer = timeout_at(deadline, work(client))
            .await
            .map_err(|_| StoreError::Unanswered)?;
        drop(lent.0.take());
        answer.map_err(|error| match error {
            StoreError::Database(cause) if cause.code() == Some(&SqlState::QUERY_CANCELED) => {
                StoreError::Unanswered
            }
            other => other,
        })
    }
}
