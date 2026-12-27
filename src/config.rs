use std::net::SocketAddr;

use argon2::PasswordHash;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jiff::{SignedDuration, Timestamp};
use reqwest::Url;

use crate::secret::Secret;

const SECRETS_KEY_LEN: usize = 32;
const DEFAULT_RETENTION: SignedDuration = SignedDuration::from_hours(7 * 24);

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is not set")]
    Missing(&'static str),
    #[error("{name} is invalid: {reason}")]
    Invalid {
        name: &'static str,
        reason: &'static str,
    },
}

pub struct Config {
    pub database_url: Secret,
    pub listen_addr: SocketAddr,
    pub admin_password_hash: Secret,
    pub secrets_key: Secret,
    pub public_base_url: Option<Url>,
    pub delivery_log_retention: SignedDuration,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let get = |name: &str| lookup(name).filter(|value| !value.is_empty());
        let required = |name: &'static str| get(name).ok_or(ConfigError::Missing(name));

        let database_url = required("DATABASE_URL")?;
        let admin_password_hash = required("ADMIN_PASSWORD_HASH")?;
        check_admin_password_hash(&admin_password_hash)?;
        let secrets_key = required("SECRETS_KEY")?;
        check_secrets_key(&secrets_key)?;

        let listen_addr = get("LISTEN_ADDR")
            .map(|raw| parse_listen_addr(&raw))
            .transpose()?
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 8080)));
        let public_base_url = get("PUBLIC_BASE_URL")
            .map(|raw| parse_public_base_url(&raw))
            .transpose()?;
        let delivery_log_retention = get("DELIVERY_LOG_RETENTION_DAYS")
            .map(|raw| parse_retention_days(&raw))
            .transpose()?
            .unwrap_or(DEFAULT_RETENTION);

        Ok(Self {
            database_url: Secret::new(database_url),
            listen_addr,
            admin_password_hash: Secret::new(admin_password_hash),
            secrets_key: Secret::new(secrets_key),
            public_base_url,
            delivery_log_retention,
        })
    }
}

fn check_secrets_key(raw: &str) -> Result<(), ConfigError> {
    let invalid = |reason| ConfigError::Invalid {
        name: "SECRETS_KEY",
        reason,
    };
    let bytes = STANDARD
        .decode(raw)
        .map_err(|_| invalid("expected standard base64"))?;
    if bytes.len() != SECRETS_KEY_LEN {
        return Err(invalid("expected 32 bytes"));
    }
    Ok(())
}

fn check_admin_password_hash(raw: &str) -> Result<(), ConfigError> {
    let invalid = || ConfigError::Invalid {
        name: "ADMIN_PASSWORD_HASH",
        reason: "expected an argon2 PHC string",
    };
    let hash = PasswordHash::new(raw).map_err(|_| invalid())?;
    if !hash.algorithm.as_str().starts_with("argon2") {
        return Err(invalid());
    }
    Ok(())
}

fn parse_listen_addr(raw: &str) -> Result<SocketAddr, ConfigError> {
    raw.parse().map_err(|_| ConfigError::Invalid {
        name: "LISTEN_ADDR",
        reason: "expected ip:port",
    })
}

fn parse_public_base_url(raw: &str) -> Result<Url, ConfigError> {
    Url::parse(raw).map_err(|_| ConfigError::Invalid {
        name: "PUBLIC_BASE_URL",
        reason: "expected an absolute URL",
    })
}

fn parse_retention_days(raw: &str) -> Result<SignedDuration, ConfigError> {
    raw.parse::<u32>()
        .ok()
        .filter(|days| *days > 0)
        .map(|days| SignedDuration::from_hours(i64::from(days) * 24))
        .filter(|retention| Timestamp::now().checked_sub(*retention).is_ok())
        .ok_or(ConfigError::Invalid {
            name: "DELIVERY_LOG_RETENTION_DAYS",
            reason: "expected a positive number of days within the calendar",
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;

    use jiff::SignedDuration;

    use super::{Config, ConfigError};

    const SECRETS_KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const ADMIN_PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$ZXhhbXBsZS1zYWx0$T62MihkefSHICRl+S2dZLE0PROyNrkvdz/AFJd5Qs94";

    fn required() -> HashMap<&'static str, String> {
        HashMap::from([
            (
                "DATABASE_URL",
                "postgres://user:pw@db/zaporteiro".to_owned(),
            ),
            ("ADMIN_PASSWORD_HASH", ADMIN_PASSWORD_HASH.to_owned()),
            ("SECRETS_KEY", SECRETS_KEY.to_owned()),
        ])
    }

    fn load(vars: &HashMap<&'static str, String>) -> Result<Config, ConfigError> {
        Config::from_lookup(|name| vars.get(name).cloned())
    }

    fn load_error(vars: &HashMap<&'static str, String>) -> ConfigError {
        let Err(error) = load(vars) else {
            panic!("expected the configuration to be rejected");
        };
        error
    }

    #[test]
    fn rejects_short_secrets_key() {
        let mut vars = required();
        vars.insert("SECRETS_KEY", "c2hvcnQ=".to_owned());

        let message = load_error(&vars).to_string();

        assert!(message.contains("SECRETS_KEY"));
        assert!(!message.contains("c2hvcnQ="));
    }

    #[test]
    fn rejects_malformed_admin_password_hash() {
        let malformed = [
            "not-a-hash",
            "$scrypt$ln=17,r=8,p=1$ZXhhbXBsZS1zYWx0$T62MihkefSHICRl+S2dZLE0PROyNrkvdz/AFJd5Qs94",
        ];
        for value in malformed {
            let mut vars = required();
            vars.insert("ADMIN_PASSWORD_HASH", value.to_owned());

            let message = load_error(&vars).to_string();

            assert!(message.contains("ADMIN_PASSWORD_HASH"));
            assert!(!message.contains(value));
        }
    }

    #[test]
    fn defaults_listen_addr_and_retention() {
        let config = load(&required()).unwrap_or_else(|error| panic!("{error}"));

        assert_eq!(config.listen_addr, SocketAddr::from(([0, 0, 0, 0], 8080)));
        assert_eq!(
            config.delivery_log_retention,
            SignedDuration::from_secs(7 * 24 * 60 * 60)
        );
        assert!(config.public_base_url.is_none());
    }

    #[test]
    fn rejects_a_retention_reaching_before_the_earliest_instant() {
        let mut vars = required();
        vars.insert("DELIVERY_LOG_RETENTION_DAYS", "5000000".to_owned());

        let message = load_error(&vars).to_string();

        assert!(message.contains("DELIVERY_LOG_RETENTION_DAYS"));
    }

    #[test]
    fn missing_database_url_names_the_variable() {
        let mut vars = required();
        vars.remove("DATABASE_URL");

        let message = load_error(&vars).to_string();

        assert!(message.contains("DATABASE_URL"));
    }
}
