//! A loopback TCP proxy between the node and a provider server that counts
//! the bytes and requests of plain HTTP/1.1 connections, so it serves the
//! fakes and Radicale alike.

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// How much of a request is kept to name it.
const HEAD: usize = 8192;

/// One request and the size of its exchange (heads and bodies, before TLS).
struct Exchange {
    head: Vec<u8>,
    up: u64,
    down: u64,
}

/// Count and bytes of the requests with one label.
#[derive(Default, Clone, Copy)]
pub(super) struct Sum {
    pub(super) requests: u64,
    pub(super) up: u64,
    pub(super) down: u64,
}

impl Sum {
    pub(super) fn add(&mut self, o: Sum) {
        self.requests += o.requests;
        self.up += o.up;
        self.down += o.down;
    }
}

/// The counting proxy; it accepts connections as long as the runtime lives.
#[derive(Clone)]
pub(super) struct Wire {
    addr: SocketAddr,
    log: Arc<Mutex<Vec<Exchange>>>,
}

impl Wire {
    /// Listens on a free loopback port and forwards to `target`. Must run
    /// inside a tokio runtime.
    pub(super) fn start(target: SocketAddr) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        l.set_nonblocking(true).expect("nonblocking");
        let addr = l.local_addr().expect("proxy addr");
        let l = tokio::net::TcpListener::from_std(l).expect("proxy listener");
        let w = Self {
            addr,
            log: Arc::default(),
        };
        let log = w.log.clone();
        tokio::spawn(async move {
            loop {
                let (client, _) = l.accept().await.expect("proxy accept");
                tokio::spawn(forward(client, target, log.clone()));
            }
        });
        w
    }

    /// `url` (`http://host:port/…`) through a new proxy: the proxy and the URL.
    pub(super) fn before(url: &str) -> (Self, String) {
        let u = reqwest::Url::parse(url).expect("url");
        let target = format!(
            "{}:{}",
            u.host_str().expect("host"),
            u.port_or_known_default().expect("port")
        );
        let w = Self::start(target.parse().expect("loopback address"));
        let through = w.rewrite(url);
        (w, through)
    }

    /// `url` with its host and port replaced by the proxy's.
    pub(super) fn rewrite(&self, url: &str) -> String {
        let mut u = reqwest::Url::parse(url).expect("url");
        u.set_ip_host(self.addr.ip()).expect("host");
        u.set_port(Some(self.addr.port())).expect("port");
        u.to_string()
    }

    /// The exchanges since the last call by label. The caller waits for the
    /// node to be done first; an exchange still running counts as far as it got.
    pub(super) fn take(&self) -> BTreeMap<String, Sum> {
        let mut out = BTreeMap::<String, Sum>::new();
        for e in lock(&self.log).drain(..) {
            out.entry(label(&e.head)).or_default().add(Sum {
                requests: 1,
                up: e.up,
                down: e.down,
            });
        }
        out
    }
}

fn lock(log: &Mutex<Vec<Exchange>>) -> MutexGuard<'_, Vec<Exchange>> {
    log.lock().expect("proxy log")
}

/// Whether `chunk` starts a request: HTTP/1.1 clients do not pipeline, so a
/// request line only ever begins a chunk.
fn starts_request(chunk: &[u8]) -> bool {
    let line = chunk.split(|&b| b == b'\r').next().unwrap_or_default();
    line.ends_with(b" HTTP/1.1")
}

async fn forward(mut client: TcpStream, target: SocketAddr, log: Arc<Mutex<Vec<Exchange>>>) {
    let mut server = TcpStream::connect(target).await.expect("proxy target");
    client.set_nodelay(true).expect("nodelay");
    server.set_nodelay(true).expect("nodelay");
    let (mut up, mut down) = (vec![0; 65536], vec![0; 65536]);
    let mut cur: Option<Exchange> = None;
    loop {
        // An error on either side ends the connection for both, as a close does.
        tokio::select! {
            n = client.read(&mut up) => {
                let Ok(n @ 1..) = n else { break };
                if starts_request(&up[..n]) {
                    lock(&log).extend(cur.take());
                    cur = Some(Exchange { head: Vec::new(), up: 0, down: 0 });
                }
                let e = cur.as_mut().expect("a connection begins with a request");
                e.up += n as u64;
                let keep = n.min(HEAD - e.head.len());
                e.head.extend_from_slice(&up[..keep]);
                if server.write_all(&up[..n]).await.is_err() { break }
            }
            n = server.read(&mut down) => {
                let Ok(n @ 1..) = n else { break };
                if let Some(e) = cur.as_mut() {
                    e.down += n as u64;
                }
                if client.write_all(&down[..n]).await.is_err() { break }
            }
        }
    }
    lock(&log).extend(cur);
}

/// The kind of request: the method with a `REPORT`'s root element or a
/// `PROPFIND`'s depth, and for Google the endpoint and how it reads.
fn label(head: &[u8]) -> String {
    let text = String::from_utf8_lossy(head);
    let mut line = text.lines().next().unwrap_or_default().split(' ');
    let (method, target) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if method == "REPORT" {
        for r in [
            "sync-collection",
            "calendar-multiget",
            "addressbook-multiget",
            "calendar-query",
        ] {
            if text.contains(&format!(":{r}")) {
                return format!("REPORT {r}");
            }
        }
    }
    if method == "PROPFIND" {
        let depth = text.lines().find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("depth: ")
                .map(str::to_owned)
        });
        return format!("PROPFIND depth {}", depth.unwrap_or_default());
    }
    if method != "GET" || !target.contains('?') {
        return method.to_owned();
    }
    let kind = path.rsplit('/').next().unwrap_or_default();
    let how = if query.contains("syncToken=") {
        "delta"
    } else {
        "full"
    };
    format!("GET {kind} {how}")
}
