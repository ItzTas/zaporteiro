use std::env;
use std::fmt::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio_postgres::{Client, NoTls};
use zaporteiro::crypto::SecretBox;
use zaporteiro::secret::Secret;
use zaporteiro::store::{Store, StoreLimits};

pub struct TestDb {
    base_url: String,
    schema: String,
}

impl TestDb {
    pub async fn create() -> Option<Self> {
        let Some(base_url) = env::var("TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.is_empty())
        else {
            return unavailable();
        };
        let schema = fresh_schema_name();
        let admin = connect(&base_url).await;
        admin
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .expect("create the test schema");
        Some(Self { base_url, schema })
    }

    pub fn url(&self) -> String {
        scoped_url(&self.base_url, &self.schema)
    }

    pub async fn store(&self) -> Store {
        let url = Secret::new(self.url());
        Store::connect(&url, secret_box(), StoreLimits::default())
            .await
            .expect("connect the store to the test schema")
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let panicking = std::thread::panicking();
        let base_url = self.base_url.clone();
        let statement = format!("DROP SCHEMA {} CASCADE", self.schema);
        let cleanup = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build the cleanup runtime");
            runtime.block_on(drop_schema(&base_url, &statement))
        });
        let outcome = cleanup.join();
        if panicking {
            return;
        }
        outcome
            .expect("clean up the test schema")
            .expect("drop the test schema");
    }
}

pub fn secret_box() -> SecretBox {
    let key = Secret::new(STANDARD.encode([7u8; 32]));
    SecretBox::new(&key).expect("build the test secret box")
}

fn unavailable() -> Option<TestDb> {
    if env::var_os("CI").is_some_and(|value| !value.is_empty()) {
        panic!("TEST_DATABASE_URL is required when CI is set");
    }
    eprintln!("skipping: TEST_DATABASE_URL is not set");
    None
}

fn fresh_schema_name() -> String {
    let mut bytes = [0u8; 8];
    rand::fill(&mut bytes);
    bytes.iter().fold("test_".to_owned(), |mut name, byte| {
        write!(name, "{byte:02x}").expect("writing into a String cannot fail");
        name
    })
}

fn scoped_url(base_url: &str, schema: &str) -> String {
    let separator = if base_url.contains('?') { '&' } else { '?' };
    format!("{base_url}{separator}options=-c%20search_path%3D{schema}")
}

async fn drop_schema(base_url: &str, statement: &str) -> Result<(), tokio_postgres::Error> {
    let admin = try_connect(base_url).await?;
    admin.batch_execute("SET lock_timeout = '10s'").await?;
    admin.batch_execute(statement).await
}

async fn connect(url: &str) -> Client {
    try_connect(url)
        .await
        .expect("connect to the test database")
}

async fn try_connect(url: &str) -> Result<Client, tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}
