use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::fixtures::wuzapi;
use crate::harness::{Harness, LIMITS};

pub async fn holding_answers() -> Option<(Harness, Arc<Semaphore>)> {
    let release = Arc::new(Semaphore::new(0));
    let held = release.clone();
    let respond = move |path: &str, body: &str| {
        let (release, answer) = (held.clone(), wuzapi(path, body));
        async move {
            release.acquire().await.unwrap().forget();
            answer
        }
    };
    let harness = Harness::serving(respond, LIMITS).await?;
    Some((harness, release))
}
