use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const IDLE: Duration = Duration::from_secs(1);
const WALL_CLOCK_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub struct Server(SocketAddr);

impl Server {
    pub async fn start(app: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the router");
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self(address)
    }

    pub async fn post(self, path: &str, headers: &[(&str, &str)], length: Option<usize>) -> Client {
        let framing = match length {
            Some(length) => format!("content-length: {length}"),
            None => "transfer-encoding: chunked".to_owned(),
        };
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nhost: router.invalid\r\nexpect: 100-continue\r\n{framing}\r\n"
        );
        for (name, value) in headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut client = Client {
            stream: TcpStream::connect(self.0).await.expect("reach the router"),
            received: Vec::new(),
            chunked: length.is_none(),
        };
        client.write(&head).await;
        client
    }
}

pub struct Client {
    stream: TcpStream,
    received: Vec<u8>,
    chunked: bool,
}

impl Client {
    pub async fn admitted(&mut self) {
        let head = self.head().await;
        assert!(head.starts_with("HTTP/1.1 100 "), "{head}");
    }

    pub async fn waiting(&mut self) {
        assert!(self.received.is_empty(), "an answer is already there");
        tokio::select! {
            biased;
            read = receive(&self.stream, &mut self.received) => {
                let text = String::from_utf8_lossy(&self.received);
                panic!("the request did not wait: {read} bytes: {text}");
            }
            () = tokio::time::sleep(IDLE) => {}
        }
    }

    pub async fn finish(&mut self, body: &str) {
        if !self.chunked {
            self.write(body).await;
            return;
        }
        let chunks = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        self.write(&chunks).await;
    }

    pub async fn answer(&mut self) -> (u16, String) {
        let head = self.head().await;
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |length| length.parse().unwrap());
        while self.received.len() < length {
            self.read().await;
        }
        let body = self.received.drain(..length).collect();
        (status, String::from_utf8(body).unwrap())
    }

    async fn head(&mut self) -> String {
        loop {
            let end = self
                .received
                .windows(4)
                .position(|bytes| bytes == b"\r\n\r\n");
            if let Some(end) = end {
                let head = self.received.drain(..end + 4).collect();
                return String::from_utf8(head).unwrap();
            }
            self.read().await;
        }
    }

    async fn write(&mut self, text: &str) {
        let mut rest = text.as_bytes();
        while !rest.is_empty() {
            self.stream.writable().await.expect("send to the router");
            match self.stream.try_write(rest) {
                Ok(written) => rest = &rest[written..],
                Err(error) => assert_eq!(error.kind(), ErrorKind::WouldBlock),
            }
        }
    }

    async fn read(&mut self) {
        let (expired, deadline) = oneshot::channel();
        std::thread::spawn(move || {
            std::thread::sleep(WALL_CLOCK_LIMIT);
            let _ = expired.send(());
        });
        tokio::select! {
            read = receive(&self.stream, &mut self.received) => {
                assert!(read > 0, "the router closed the connection");
            }
            _ = deadline => panic!("the router did not answer"),
        }
    }
}

async fn receive(stream: &TcpStream, received: &mut Vec<u8>) -> usize {
    let mut buffer = [0u8; 4096];
    loop {
        stream.readable().await.expect("read from the router");
        match stream.try_read(&mut buffer) {
            Ok(read) => {
                received.extend_from_slice(&buffer[..read]);
                return read;
            }
            Err(error) => assert_eq!(error.kind(), ErrorKind::WouldBlock),
        }
    }
}
