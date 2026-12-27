pub mod http;
pub mod queue;

use std::future::Future;

use axum::body::Bytes;

use crate::model::DeliveryTarget;
use crate::secret::Secret;

use self::http::HttpDelivery;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DeliveryError {
    #[error("retryable delivery failure: {0}")]
    Retryable(String),
    #[error("permanent delivery failure: {0}")]
    Permanent(String),
}

impl DeliveryError {
    pub fn class(&self) -> &str {
        match self {
            DeliveryError::Retryable(class) | DeliveryError::Permanent(class) => class,
        }
    }
}

pub trait Delivery {
    fn deliver(
        &self,
        target: &DeliveryTarget,
        signing: &Secret,
        delivery_id: &str,
        body: Bytes,
    ) -> impl Future<Output = Result<(), DeliveryError>> + Send;
}

pub struct Deliveries {
    http: HttpDelivery,
}

impl Deliveries {
    pub fn new(http: HttpDelivery) -> Self {
        Self { http }
    }
}

impl Delivery for Deliveries {
    async fn deliver(
        &self,
        target: &DeliveryTarget,
        signing: &Secret,
        delivery_id: &str,
        body: Bytes,
    ) -> Result<(), DeliveryError> {
        match target {
            DeliveryTarget::Http { .. } => {
                self.http.deliver(target, signing, delivery_id, body).await
            }
        }
    }
}
