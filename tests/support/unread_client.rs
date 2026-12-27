use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::{sleep, timeout};

const RECEIVE_BUFFER: u32 = 64 * 1024;
const BOUND: Duration = Duration::from_secs(10);

pub struct Unread(TcpStream);

pub struct Received {
    pub head: String,
    pub declared: usize,
    pub body: Vec<u8>,
}

impl Unread {
    pub async fn post(router: SocketAddr, path: &str, body: &str) -> Self {
        let socket = TcpSocket::new_v4().expect("a socket");
        socket
            .set_recv_buffer_size(RECEIVE_BUFFER)
            .expect("shrink the receive buffer");
        let mut stream = timeout(BOUND, socket.connect(router))
            .await
            .expect("timed out: the connection")
            .expect("reach the router");
        let request = format!(
            "POST {path} HTTP/1.1\r\nhost: router.invalid\r\nauthorization: Bearer alpha-token\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        timeout(BOUND, stream.write_all(request.as_bytes()))
            .await
            .expect("timed out: the request")
            .expect("send to the router");
        Self(stream)
    }

    pub async fn answer(self) -> Received {
        self.read_every(Duration::ZERO).await
    }

    pub async fn read_every(mut self, pause: Duration) -> Received {
        const STEP: usize = 512 * 1024;
        let mut received = Vec::new();
        let mut buffer = vec![0; STEP];
        let mut next_pause = STEP;
        loop {
            if let Some(answer) = complete(&received) {
                return answer;
            }
            let read = timeout(BOUND, self.0.read(&mut buffer))
                .await
                .expect("timed out: the answer");
            let Ok(read @ 1..) = read else {
                return split(&received).expect("an answer head before the end");
            };
            received.extend_from_slice(&buffer[..read]);
            if received.len() >= next_pause {
                next_pause += STEP;
                sleep(pause).await;
            }
        }
    }
}

fn split(received: &[u8]) -> Option<Received> {
    let end = received.windows(4).position(|bytes| bytes == b"\r\n\r\n")?;
    let head = String::from_utf8(received[..end].to_vec()).expect("a text head");
    let declared = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .expect("the answer declares its length")
        .parse()
        .expect("a length");
    Some(Received {
        head,
        declared,
        body: received[end + 4..].to_vec(),
    })
}

fn complete(received: &[u8]) -> Option<Received> {
    split(received).filter(|answer| answer.body.len() >= answer.declared)
}
