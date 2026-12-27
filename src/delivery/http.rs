use std::time::Duration;

use axum::body::Bytes;
use reqwest::{Client, StatusCode};

use crate::crypto;
use crate::delivery::{Delivery, DeliveryError};
use crate::model::DeliveryTarget;
use crate::secret::Secret;

pub struct HttpDelivery {
    client: Client,
    attempt_timeout: Duration,
}

impl HttpDelivery {
    pub fn new(client: Client, attempt_timeout: Duration) -> Self {
        Self {
            client,
            attempt_timeout,
        }
    }
}

impl Delivery for HttpDelivery {
    async fn deliver(
        &self,
        target: &DeliveryTarget,
        signing: &Secret,
        delivery_id: &str,
        body: Bytes,
    ) -> Result<(), DeliveryError> {
        let DeliveryTarget::Http { url } = target;
        let response = self
            .client
            .post(url.clone())
            .timeout(self.attempt_timeout)
            .header("content-type", "application/json")
            .header("x-delivery-id", delivery_id)
            .header("x-signature-sha256", crypto::sign(signing, &body))
            .body(body)
            .send()
            .await
            .map_err(transport_error)?;
        status_result(response.status())
    }
}

fn transport_error(error: reqwest::Error) -> DeliveryError {
    let class = match (error.is_timeout(), error.is_connect()) {
        (true, _) => "timeout",
        (_, true) => "connect",
        _ => "network",
    };
    DeliveryError::Retryable(class.to_owned())
}

fn status_result(status: StatusCode) -> Result<(), DeliveryError> {
    if status.is_success() {
        return Ok(());
    }
    let class = format!("status {}", status.as_u16());
    if status.is_server_error() {
        return Err(DeliveryError::Retryable(class));
    }
    Err(DeliveryError::Permanent(class))
}
