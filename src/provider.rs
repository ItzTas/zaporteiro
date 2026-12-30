pub mod gowa;
mod http;
mod whatsmeow;
pub mod wuzapi;

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use reqwest::Client;

use crate::contract::v1;
use crate::contract::v1::command::Kind;
use crate::contract::v1::command_result::Outcome;
use crate::envelope::Envelope;
use crate::identity::LidPhone;
use crate::model::{Account, ChatId, ProviderKind};
use crate::rules::RawOperation;

use self::gowa::Gowa;
use self::wuzapi::WuzApi;

pub use self::wuzapi::RawCall;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const MEDIA_LIMIT: u64 = 48 * 1024 * 1024;
const MEDIA_TOO_LARGE: &str = "the media is larger than the 48 MiB limit";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WebhookError {
    #[error("the webhook signature is missing or does not match")]
    BadSignature,
    #[error("the webhook body could not be parsed: {0}")]
    Unparseable(String),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProviderError {
    #[error("timeout")]
    Timeout,
    #[error("connect")]
    Connect,
    #[error("network")]
    Network,
    #[error("status {0}")]
    Status(u16),
    #[error("invalid response")]
    InvalidResponse,
    #[error("response too large")]
    TooLarge,
    #[error("invalid base URL")]
    InvalidBaseUrl,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ExecuteError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Call(#[from] ProviderError),
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub command: Duration,
    pub slow: Duration,
    pub answer_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            command: Duration::from_secs(10),
            slow: Duration::from_secs(30),
            answer_bytes: 65 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub groups: bool,
    pub reactions: bool,
    pub polls: bool,
    pub participants: bool,
    pub presence: bool,
    pub presence_recording: bool,
    pub media_image: bool,
    pub media_audio: bool,
    pub media_video: bool,
    pub media_document: bool,
    pub media_sticker: bool,
    pub media_gif: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RawTarget {
    Chat(ChatId),
    NoChat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawReach {
    GrantedChats,
    Account,
    AddressBook,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ListedRawOperation {
    pub operation: RawOperation,
    pub reach: RawReach,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Connection {
    pub connected: bool,
    pub logged_in: bool,
}

pub struct RawAnswer {
    pub status: StatusCode,
    pub content_type: Option<HeaderValue>,
    pub body: Bytes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: ChatId,
    pub pair: Option<LidPhone>,
}

fn chat_id(chat: &Option<v1::Chat>) -> &str {
    chat.as_ref().map_or("", |chat| &chat.id)
}

fn sender(id: &str, pair: Option<LidPhone>) -> v1::Sender {
    let (id, lid) = pair.map_or_else(
        || (id.to_owned(), String::new()),
        |pair| (pair.phone.0, pair.lid.0),
    );
    v1::Sender {
        id,
        push_name: String::new(),
        lid,
    }
}

struct Participant {
    member: Member,
    admin: bool,
    super_admin: bool,
}

fn group_result(
    id: String,
    subject: String,
    description: String,
    locked: bool,
    people: impl Iterator<Item = Participant>,
) -> v1::get_group_info::Result {
    let mut result = v1::get_group_info::Result {
        chat: Some(v1::Chat {
            id,
            kind: v1::ChatKind::Group as i32,
        }),
        subject,
        description,
        locked,
        ..Default::default()
    };
    for person in people {
        let sender = sender(&person.member.id.0, person.member.pair);
        if person.admin || person.super_admin {
            result.admin_ids.push(sender.id.clone());
        }
        if person.super_admin {
            result.super_admin_ids.push(sender.id.clone());
        }
        result.participants.push(sender);
    }
    result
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

    fn lookup_lid(
        &self,
        account: &Account,
        phone: &ChatId,
    ) -> impl Future<Output = Result<Option<LidPhone>, ProviderError>> + Send;

    fn find_people(
        &self,
        account: &Account,
        numbers: &[String],
    ) -> impl Future<Output = Result<Vec<Option<ChatId>>, ProviderError>> + Send;

    fn group_members(
        &self,
        account: &Account,
        group: &ChatId,
    ) -> impl Future<Output = Result<Vec<Member>, ProviderError>> + Send;

    fn connection(
        &self,
        account: &Account,
    ) -> impl Future<Output = Result<Connection, ProviderError>> + Send;

    fn execute(
        &self,
        account: &Account,
        command: &Kind,
    ) -> impl Future<Output = Result<Outcome, ExecuteError>> + Send;

    fn raw_call(&self, method: &Method, path: &str) -> Option<RawCall>;

    fn raw_operations(&self) -> Vec<ListedRawOperation>;

    fn forward_raw(
        &self,
        account: &Account,
        call: &RawCall,
        query: Option<&str>,
        body: Bytes,
    ) -> impl Future<Output = Result<RawAnswer, ProviderError>> + Send;
}

#[cfg(test)]
pub struct TestProvider {
    capabilities: Capabilities,
    calls: AtomicUsize,
}

#[cfg(test)]
impl TestProvider {
    pub fn new(capabilities: Capabilities) -> Self {
        Self {
            capabilities,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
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

    async fn lookup_lid(
        &self,
        _account: &Account,
        _phone: &ChatId,
    ) -> Result<Option<LidPhone>, ProviderError> {
        Ok(None)
    }

    async fn find_people(
        &self,
        _account: &Account,
        _numbers: &[String],
    ) -> Result<Vec<Option<ChatId>>, ProviderError> {
        Err(ProviderError::InvalidResponse)
    }

    async fn group_members(
        &self,
        _account: &Account,
        _group: &ChatId,
    ) -> Result<Vec<Member>, ProviderError> {
        Err(ProviderError::InvalidResponse)
    }

    async fn connection(&self, _account: &Account) -> Result<Connection, ProviderError> {
        Err(ProviderError::InvalidResponse)
    }

    async fn execute(&self, _account: &Account, _command: &Kind) -> Result<Outcome, ExecuteError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Outcome::SetPresence(Default::default()))
    }

    fn raw_call(&self, _method: &Method, _path: &str) -> Option<RawCall> {
        None
    }

    fn raw_operations(&self) -> Vec<ListedRawOperation> {
        Vec::new()
    }

    async fn forward_raw(
        &self,
        _account: &Account,
        _call: &RawCall,
        _query: Option<&str>,
        _body: Bytes,
    ) -> Result<RawAnswer, ProviderError> {
        Err(ProviderError::InvalidResponse)
    }
}

pub enum AnyProvider {
    WuzApi(WuzApi),
    Gowa(Gowa),
    #[cfg(test)]
    Test(TestProvider),
}

impl Provider for AnyProvider {
    fn kind(&self) -> ProviderKind {
        match self {
            AnyProvider::WuzApi(provider) => provider.kind(),
            AnyProvider::Gowa(provider) => provider.kind(),
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.kind(),
        }
    }

    fn capabilities(&self) -> Capabilities {
        match self {
            AnyProvider::WuzApi(provider) => provider.capabilities(),
            AnyProvider::Gowa(provider) => provider.capabilities(),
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
            AnyProvider::Gowa(provider) => {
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

    async fn lookup_lid(
        &self,
        account: &Account,
        phone: &ChatId,
    ) -> Result<Option<LidPhone>, ProviderError> {
        match self {
            AnyProvider::WuzApi(provider) => provider.lookup_lid(account, phone).await,
            AnyProvider::Gowa(provider) => provider.lookup_lid(account, phone).await,
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.lookup_lid(account, phone).await,
        }
    }

    async fn find_people(
        &self,
        account: &Account,
        numbers: &[String],
    ) -> Result<Vec<Option<ChatId>>, ProviderError> {
        match self {
            AnyProvider::WuzApi(provider) => provider.find_people(account, numbers).await,
            AnyProvider::Gowa(provider) => provider.find_people(account, numbers).await,
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.find_people(account, numbers).await,
        }
    }

    async fn group_members(
        &self,
        account: &Account,
        group: &ChatId,
    ) -> Result<Vec<Member>, ProviderError> {
        match self {
            AnyProvider::WuzApi(provider) => provider.group_members(account, group).await,
            AnyProvider::Gowa(provider) => provider.group_members(account, group).await,
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.group_members(account, group).await,
        }
    }

    async fn connection(&self, account: &Account) -> Result<Connection, ProviderError> {
        match self {
            AnyProvider::WuzApi(provider) => provider.connection(account).await,
            AnyProvider::Gowa(provider) => provider.connection(account).await,
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.connection(account).await,
        }
    }

    async fn execute(&self, account: &Account, command: &Kind) -> Result<Outcome, ExecuteError> {
        match self {
            AnyProvider::WuzApi(provider) => provider.execute(account, command).await,
            AnyProvider::Gowa(provider) => provider.execute(account, command).await,
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.execute(account, command).await,
        }
    }

    fn raw_call(&self, method: &Method, path: &str) -> Option<RawCall> {
        match self {
            AnyProvider::WuzApi(provider) => provider.raw_call(method, path),
            AnyProvider::Gowa(provider) => provider.raw_call(method, path),
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.raw_call(method, path),
        }
    }

    fn raw_operations(&self) -> Vec<ListedRawOperation> {
        match self {
            AnyProvider::WuzApi(provider) => provider.raw_operations(),
            AnyProvider::Gowa(provider) => provider.raw_operations(),
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.raw_operations(),
        }
    }

    async fn forward_raw(
        &self,
        account: &Account,
        call: &RawCall,
        query: Option<&str>,
        body: Bytes,
    ) -> Result<RawAnswer, ProviderError> {
        match self {
            AnyProvider::WuzApi(provider) => provider.forward_raw(account, call, query, body).await,
            AnyProvider::Gowa(provider) => provider.forward_raw(account, call, query, body).await,
            #[cfg(test)]
            AnyProvider::Test(provider) => provider.forward_raw(account, call, query, body).await,
        }
    }
}

pub struct Providers {
    wuzapi: AnyProvider,
    gowa: AnyProvider,
    #[cfg(test)]
    test: AnyProvider,
}

impl Providers {
    pub fn new(client: Client, limits: Limits) -> Self {
        Self {
            wuzapi: AnyProvider::WuzApi(WuzApi::new(client.clone(), limits)),
            gowa: AnyProvider::Gowa(Gowa::new(client, limits)),
            #[cfg(test)]
            test: AnyProvider::Test(TestProvider::new(Capabilities::default())),
        }
    }

    pub fn for_kind(&self, kind: ProviderKind) -> &AnyProvider {
        match kind {
            ProviderKind::WuzApi => &self.wuzapi,
            ProviderKind::Gowa => &self.gowa,
            #[cfg(test)]
            ProviderKind::Test => &self.test,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        command: Duration::from_secs(10),
        slow: Duration::from_secs(30),
        answer_bytes: 64 * 1024 * 1024,
    };

    #[test]
    fn for_kind_returns_the_provider_of_that_kind() {
        let providers = Providers::new(Client::new(), LIMITS);
        for kind in [ProviderKind::WuzApi, ProviderKind::Gowa, ProviderKind::Test] {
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
            Providers::new(Client::new(), LIMITS)
                .for_kind(ProviderKind::WuzApi)
                .capabilities(),
            WuzApi::new(Client::new(), LIMITS).capabilities()
        );
    }
}
