use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;

#[derive(Default)]
pub struct Flow {
    pub accepted: usize,
    pub stalled: bool,
    pub stranded_below: usize,
    pub mute_after: Option<Vec<u8>>,
    pub muted: bool,
}

impl Flow {
    fn passes(&self, connection: usize, to_the_database: bool) -> bool {
        connection >= self.stranded_below && !self.stalled && (to_the_database || !self.muted)
    }

    fn mutes(&self, sent: &[u8]) -> bool {
        self.mute_after
            .as_ref()
            .is_some_and(|text| sent.windows(text.len()).any(|window| window == text))
    }
}

pub struct Relay {
    pub url: String,
    flow: Arc<watch::Sender<Flow>>,
    accepting: JoinHandle<()>,
}

impl Relay {
    pub async fn start(database_url: &str) -> Self {
        let mut url = Url::parse(database_url).expect("the test database URL is a URL");
        let host = url.host_str().expect("the test database URL has a host");
        let database = format!("{host}:{}", url.port().unwrap_or(5432));
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind the relay");
        let port = listener.local_addr().expect("the relay address").port();
        url.set_ip_host(Ipv4Addr::LOCALHOST.into())
            .expect("point the URL at the relay");
        url.set_port(Some(port)).expect("set the relay port");
        let flow = Arc::new(watch::Sender::new(Flow::default()));
        let accepting = tokio::spawn(accept(listener, database, flow.clone()));
        Self {
            url: url.into(),
            flow,
            accepting,
        }
    }

    pub fn change(&self, change: impl FnOnce(&mut Flow)) {
        self.flow.send_modify(change);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

async fn accept(listener: TcpListener, database: String, flow: Arc<watch::Sender<Flow>>) {
    loop {
        let (router, _) = listener.accept().await.expect("accept at the relay");
        let server = TcpStream::connect(&database)
            .await
            .expect("connect the relay to the database");
        let connection = flow.borrow().accepted;
        flow.send_modify(|flow| flow.accepted += 1);
        let (from_router, to_router) = router.into_split();
        let (from_server, to_server) = server.into_split();
        tokio::spawn(pump(from_router, to_server, flow.clone(), connection, true));
        tokio::spawn(pump(
            from_server,
            to_router,
            flow.clone(),
            connection,
            false,
        ));
    }
}

async fn pump(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    flow: Arc<watch::Sender<Flow>>,
    connection: usize,
    to_the_database: bool,
) {
    let mut watching = flow.subscribe();
    let mut buffer = vec![0; 16 * 1024];
    loop {
        let read = from.read(&mut buffer).await.unwrap_or(0);
        let passing = watching.wait_for(|flow| flow.passes(connection, to_the_database));
        if passing.await.is_err() || read == 0 {
            return;
        }
        if to_the_database && flow.borrow().mutes(&buffer[..read]) {
            flow.send_modify(|flow| flow.muted = true);
        }
        if to.write_all(&buffer[..read]).await.is_err() {
            return;
        }
    }
}
