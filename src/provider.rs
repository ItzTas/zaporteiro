pub mod wuzapi;

use axum::http::HeaderMap;

use crate::envelope::Envelope;
use crate::model::{Account, ProviderKind};

use self::wuzapi::WuzApi;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WebhookError {
    #[error("the webhook signature is missing or does not match")]
    BadSignature,
    #[error("the webhook body could not be parsed: {0}")]
    Unparseable(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub groups: bool,
    pub reactions: bool,
    pub polls: bool,
    pub participants: bool,
    pub presence: bool,
    pub media_image: bool,
    pub media_audio: bool,
    pub media_video: bool,
    pub media_document: bool,
    pub media_sticker: bool,
}

pub trait Provider {
    fn kind(&self) -> ProviderKind;

    fn capabilities(&self) -> Capabilities;

    fn parse_webhook(
        &self,
        account: &Account,
        headers: &HeaderMap,
        body: &[u8],
        received_at: jiff::Timestamp,
    ) -> impl Future<Output = Result<Vec<Envelope>, WebhookError>> + Send;
}

#[cfg(test)]
pub struct TestProvider {
    capabilities: Capabilities,
}

#[cfg(test)]
impl TestProvider {
    pub fn new(capabilities: Capabilities) -> Self {
        Self { capabilities }
    }
}

#[cfg(test)]
impl Provider for TestProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Test
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    async fn parse_webhook(
        &self,
        _account: &Account,
        _headers: &HeaderMap,
        _body: &[u8],
        _received_at: jiff::Timestamp,
    ) -> Result<Vec<Envelope>, WebhookError> {
        Ok(Vec::new())
    }
}

pub enum AnyProvider {
    WuzApi(WuzApi),
    #[cfg(test)]
    Test(TestProvider),
}

impl Provider for AnyProvider {
    fn kind(&self) -> ProviderKind {
        match self {
            AnyProvider::WuzApi(provider) => provider.kind(),
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.kind(),
        }
    }

    fn capabilities(&self) -> Capabilities {
        match self {
            AnyProvider::WuzApi(provider) => provider.capabilities(),
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.capabilities(),
        }
    }

    async fn parse_webhook(
        &self,
        account: &Account,
        headers: &HeaderMap,
        body: &[u8],
        received_at: jiff::Timestamp,
    ) -> Result<Vec<Envelope>, WebhookError> {
        match self {
            AnyProvider::WuzApi(provider) => {
                provider
                    .parse_webhook(account, headers, body, received_at)
                    .await
            }
            #[cfg(test)]
            AnyProvider::Test(provider) => {
                provider
                    .parse_webhook(account, headers, body, received_at)
                    .await
            }
        }
    }
}

pub struct Providers {
    wuzapi: AnyProvider,
    #[cfg(test)]
    test: AnyProvider,
}

impl Providers {
    pub fn new() -> Self {
        Self {
            wuzapi: AnyProvider::WuzApi(WuzApi::new()),
            #[cfg(test)]
            test: AnyProvider::Test(TestProvider::new(Capabilities::default())),
        }
    }

    pub fn for_kind(&self, kind: ProviderKind) -> &AnyProvider {
        match kind {
            ProviderKind::WuzApi => &self.wuzapi,
            #[cfg(test)]
            ProviderKind::Test => &self.test,
        }
    }
}

impl Default for Providers {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_kind_returns_the_provider_of_that_kind() {
        let providers = Providers::new();
        for kind in [ProviderKind::WuzApi, ProviderKind::Test] {
            assert_eq!(providers.for_kind(kind).kind(), kind);
        }
    }

    #[test]
    fn any_provider_reports_the_capabilities_of_its_variant() {
        let capabilities = Capabilities {
            polls: true,
            media_sticker: true,
            ..Capabilities::default()
        };
        let provider = AnyProvider::Test(TestProvider::new(capabilities));
        assert_eq!(provider.capabilities(), capabilities);
        assert_eq!(
            Providers::new()
                .for_kind(ProviderKind::WuzApi)
                .capabilities(),
            WuzApi::new().capabilities()
        );
    }
}
