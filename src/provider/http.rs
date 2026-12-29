use axum::body::Bytes;
use reqwest::{Response, Url};

use crate::model::Account;
use crate::provider::ProviderError;

pub(super) fn endpoint(account: &Account, path: &[&str]) -> Result<Url, ProviderError> {
    let mut url = account.base_url.clone();
    url.path_segments_mut()
        .map_err(|()| ProviderError::InvalidBaseUrl)?
        .pop_if_empty()
        .extend(path);
    Ok(url)
}

pub(super) fn transport_error(error: reqwest::Error) -> ProviderError {
    match (error.is_timeout(), error.is_connect()) {
        (true, _) => ProviderError::Timeout,
        (_, true) => ProviderError::Connect,
        _ => ProviderError::Network,
    }
}

pub(super) async fn read(mut response: Response, limit: usize) -> Result<Bytes, ProviderError> {
    let declared = match response.content_length() {
        Some(length) => usize::try_from(length)
            .ok()
            .filter(|length| *length <= limit)
            .ok_or(ProviderError::TooLarge)?,
        None => 0,
    };
    let mut buffer = Vec::with_capacity(declared);
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > limit - buffer.len() {
            return Err(ProviderError::TooLarge);
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer.into())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    use super::*;

    const LIMIT: usize = 4;
    const CHUNKED: &str = "transfer-encoding: chunked";

    async fn answering(framing: String, body: &'static str) -> Response {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]).unwrap();
            let answer = format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n{body}");
            stream.write_all(answer.as_bytes()).unwrap();
            let _ = stream.read(&mut [0; 1]);
        });
        reqwest::Client::new()
            .get(url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .unwrap()
    }

    fn length(length: usize) -> String {
        format!("content-length: {length}")
    }

    #[tokio::test]
    async fn an_answer_up_to_the_limit_is_read_whole() {
        let declared = answering(length(LIMIT), "abcd").await;
        let chunked = answering(CHUNKED.to_owned(), "4\r\nabcd\r\n0\r\n\r\n").await;

        assert_eq!(read(declared, LIMIT).await, Ok(Bytes::from("abcd")));
        assert_eq!(read(chunked, LIMIT).await, Ok(Bytes::from("abcd")));
    }

    #[tokio::test]
    async fn an_answer_without_a_length_that_goes_over_the_limit_is_too_large() {
        let chunked = answering(CHUNKED.to_owned(), "4\r\nabcd\r\n1\r\ne\r\n0\r\n\r\n").await;

        assert_eq!(read(chunked, LIMIT).await, Err(ProviderError::TooLarge));
    }

    #[tokio::test]
    async fn a_declared_length_over_the_limit_is_too_large_before_the_body() {
        let declared = answering(length(LIMIT + 1), "").await;

        assert_eq!(read(declared, LIMIT).await, Err(ProviderError::TooLarge));
    }
}
