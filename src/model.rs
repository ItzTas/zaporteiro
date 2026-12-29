use std::fmt;
use std::str::FromStr;

use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::secret::Secret;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ModelError {
    #[error("unknown provider: {0}")]
    UnknownProvider(String),
    #[error("unknown format: {0}")]
    UnknownFormat(String),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AccountId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BotId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChatId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RouteId(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChatKind {
    Group,
    Direct,
    Other,
}

impl ChatId {
    pub fn kind(&self) -> ChatKind {
        const SUFFIXES: [(&str, ChatKind); 3] = [
            ("@g.us", ChatKind::Group),
            ("@s.whatsapp.net", ChatKind::Direct),
            ("@lid", ChatKind::Direct),
        ];
        SUFFIXES
            .iter()
            .find(|(suffix, _)| self.0.ends_with(suffix))
            .map_or(ChatKind::Other, |(_, kind)| *kind)
    }

    pub(crate) fn is_person(&self) -> bool {
        self.kind() == ChatKind::Direct && self.is_canonical()
    }

    pub fn is_canonical(&self) -> bool {
        let digits =
            |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        let Some((user, server)) = self.0.split_once('@') else {
            return false;
        };
        match server {
            "g.us" => user.split_once('-').map_or_else(
                || digits(user),
                |(creator, created)| digits(creator) && digits(created),
            ),
            "s.whatsapp.net" | "lid" | "newsletter" => digits(user),
            _ => false,
        }
    }
}

pub(crate) fn mime_essence(mime_type: &str) -> &str {
    mime_type.split(';').next().unwrap_or_default().trim()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    WuzApi,
    Gowa,
    #[cfg(test)]
    Test,
}

impl ProviderKind {
    const ALL: &'static [ProviderKind] = &[
        ProviderKind::WuzApi,
        ProviderKind::Gowa,
        #[cfg(test)]
        ProviderKind::Test,
    ];

    fn as_str(self) -> &'static str {
        match self {
            ProviderKind::WuzApi => "wuzapi",
            ProviderKind::Gowa => "gowa",
            #[cfg(test)]
            ProviderKind::Test => "test",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = ModelError;

    fn from_str(raw: &str) -> Result<Self, ModelError> {
        Self::ALL
            .iter()
            .find(|provider| provider.as_str() == raw)
            .copied()
            .ok_or_else(|| ModelError::UnknownProvider(raw.to_owned()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    Canonical,
    Raw(ProviderKind),
    Both(ProviderKind),
}

impl Format {
    pub fn accepts(self, provider: ProviderKind) -> bool {
        match self {
            Format::Canonical => true,
            Format::Raw(raw) | Format::Both(raw) => raw == provider,
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Format::Canonical => f.write_str("canonical"),
            Format::Raw(provider) => write!(f, "raw:{provider}"),
            Format::Both(provider) => write!(f, "canonical+raw:{provider}"),
        }
    }
}

impl FromStr for Format {
    type Err = ModelError;

    fn from_str(raw: &str) -> Result<Self, ModelError> {
        if raw == "canonical" {
            return Ok(Format::Canonical);
        }
        if let Some(provider) = raw.strip_prefix("canonical+raw:") {
            return provider.parse().map(Format::Both);
        }
        if let Some(provider) = raw.strip_prefix("raw:") {
            return provider.parse().map(Format::Raw);
        }
        Err(ModelError::UnknownFormat(raw.to_owned()))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum DeliveryTarget {
    Http { url: Url },
}

pub struct Account {
    pub id: AccountId,
    pub provider: ProviderKind,
    pub base_url: Url,
    pub token: Secret,
    pub webhook_secret: Secret,
    pub enabled: bool,
}

#[derive(Clone)]
pub struct Bot {
    pub id: BotId,
    pub name: String,
    pub delivery: Option<DeliveryTarget>,
    pub format: Format,
    pub token_hash: [u8; 32],
    pub signing_secret: Secret,
    pub enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(raw: &str) -> ChatId {
        ChatId(raw.to_owned())
    }

    #[test]
    fn chat_kind_from_suffix() {
        assert_eq!(chat("120363000000000000@g.us").kind(), ChatKind::Group);
        assert_eq!(
            chat("5500000000000@s.whatsapp.net").kind(),
            ChatKind::Direct
        );
        assert_eq!(chat("100000000000000@lid").kind(), ChatKind::Direct);
        assert_eq!(chat("status@broadcast").kind(), ChatKind::Other);
    }

    #[test]
    fn only_complete_ids_are_canonical() {
        for id in [
            "120363000000000000@g.us",
            "5500000000000-1600000000@g.us",
            "5500000000000@s.whatsapp.net",
            "100000000000000@lid",
            "900000000000000000@newsletter",
        ] {
            assert!(chat(id).is_canonical(), "{id}");
        }
        for id in [
            "",
            "5500000000000",
            "+5500000000000@s.whatsapp.net",
            "5500000000000:3@s.whatsapp.net",
            "5500000000000.0:3@s.whatsapp.net",
            "55 00000000000@s.whatsapp.net",
            " 5500000000000@s.whatsapp.net",
            "5500000000000@s.whatsapp.net ",
            "5500000000000@c.us",
            "5500000000000@@s.whatsapp.net",
            "5500000000000-1600000000@s.whatsapp.net",
            "-1600000000@g.us",
            "5500000000000-@g.us",
            "1-2-3@g.us",
            "@lid",
            "status@broadcast",
        ] {
            assert!(!chat(id).is_canonical(), "{id}");
        }
    }

    #[test]
    fn provider_kind_parses_and_prints() {
        for (provider, text) in [
            (ProviderKind::WuzApi, "wuzapi"),
            (ProviderKind::Gowa, "gowa"),
            (ProviderKind::Test, "test"),
        ] {
            assert_eq!(provider.to_string(), text);
            assert_eq!(text.parse::<ProviderKind>(), Ok(provider));
        }
    }

    #[test]
    fn format_parses_and_prints() {
        for (format, text) in [
            (Format::Canonical, "canonical"),
            (Format::Raw(ProviderKind::WuzApi), "raw:wuzapi"),
            (Format::Both(ProviderKind::WuzApi), "canonical+raw:wuzapi"),
        ] {
            assert_eq!(format.to_string(), text);
            assert_eq!(text.parse::<Format>(), Ok(format));
        }
    }

    #[test]
    fn format_rejects_unknown_text() {
        assert_eq!(
            "raw:other".parse::<Format>(),
            Err(ModelError::UnknownProvider("other".to_owned()))
        );
        assert_eq!(
            "plain".parse::<Format>(),
            Err(ModelError::UnknownFormat("plain".to_owned()))
        );
    }

    #[test]
    fn format_accepts() {
        assert!(Format::Canonical.accepts(ProviderKind::WuzApi));
        assert!(Format::Canonical.accepts(ProviderKind::Test));
        for format in [
            Format::Raw(ProviderKind::WuzApi),
            Format::Both(ProviderKind::WuzApi),
        ] {
            assert!(format.accepts(ProviderKind::WuzApi));
            assert!(!format.accepts(ProviderKind::Test));
        }
    }

    #[test]
    fn ids_serialize_as_their_inner_value() {
        assert_eq!(
            serde_json::to_string(&chat("120363000000000000@g.us")).unwrap(),
            r#""120363000000000000@g.us""#
        );
        assert_eq!(serde_json::to_string(&RouteId(5)).unwrap(), "5");
        assert_eq!(
            serde_json::from_str::<BotId>(r#""bot-a""#).unwrap(),
            BotId("bot-a".to_owned())
        );
    }
}
