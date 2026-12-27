use std::sync::Arc;

use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

use crate::admin_harness::{BOUND, Harness};
use crate::admin_seed;
use crate::fake_wuzapi_server::FakeWuzApiServer;

#[derive(Clone)]
pub struct Provider {
    groups: Option<Value>,
    users: Option<Value>,
    held: Option<(&'static str, Arc<Semaphore>)>,
}

impl Provider {
    pub fn with_groups(groups: &[(&str, &str)]) -> Self {
        let groups: Vec<Value> = groups
            .iter()
            .map(|(id, name)| json!({"JID": id, "Name": name}))
            .collect();
        Self {
            groups: Some(json!({"Groups": groups})),
            users: None,
            held: None,
        }
    }

    pub fn with_users(users: &[(&str, bool, &str)]) -> Self {
        let users: Vec<Value> = users
            .iter()
            .map(|(query, found, jid)| {
                json!({"Query": query, "IsInWhatsapp": found, "JID": jid, "VerifiedName": ""})
            })
            .collect();
        Self {
            users: Some(json!({"Users": users})),
            ..Self::with_groups(&[])
        }
    }

    pub fn down() -> Self {
        Self {
            groups: None,
            users: None,
            held: None,
        }
    }

    pub fn holding(self, path: &'static str) -> (Self, Arc<Semaphore>) {
        let release = Arc::new(Semaphore::new(0));
        let provider = Self {
            held: Some((path, release.clone())),
            ..self
        };
        (provider, release)
    }

    fn answer(&self, path: &str) -> (StatusCode, String) {
        let data = match path {
            "/api/group/list" => self.groups.clone(),
            "/api/user/check" => self.users.clone(),
            _ => None,
        };
        let Some(data) = data else {
            return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
        };
        let body = json!({"code": 200, "success": true, "data": data});
        (StatusCode::OK, body.to_string())
    }
}

pub struct Calls(UnboundedReceiver<Request<String>>);

impl Calls {
    pub fn to(&mut self, path: &str) -> Vec<String> {
        std::iter::from_fn(|| self.0.try_recv().ok())
            .filter(|request| request.uri().path() == path)
            .map(Request::into_body)
            .collect()
    }

    pub async fn next(&mut self) -> Request<String> {
        timeout(BOUND, self.0.recv())
            .await
            .expect("timed out: a call to the provider")
            .unwrap()
    }
}

impl Harness {
    pub async fn provider(&self, provider: Provider) -> Calls {
        let (base_url, calls) = FakeWuzApiServer::start(move |path, _| {
            let answer = provider.answer(path);
            let held = provider.held.clone().filter(|(held, _)| *held == path);
            async move {
                if let Some((_, release)) = held {
                    release.acquire().await.unwrap().forget();
                }
                answer
            }
        })
        .await;
        let account = admin_seed::account(base_url);
        self.store.upsert_account(&account).await.unwrap();
        self.reload().await;
        Calls(calls)
    }
}
