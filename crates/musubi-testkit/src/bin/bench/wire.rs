//! A loopback TCP proxy between the node and a provider server that counts
//! the bytes and requests of plain HTTP/1.1 connections, so it serves the
//! fakes and Radicale alike.

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// How much of a request is kept to name it.
const HEAD: usize = 8192;

/// One request and the size of its exchange (heads and bodies, before TLS).
#[derive(Default)]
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

/// Whether the proxy still has to reach its target.
#[derive(Default)]
enum Link {
    #[default]
    Up,
    /// The first connection the target did not take: the numbers are void.
    Broken(String),
    /// The run is over, so the target may be gone before the node.
    Stopped,
}

#[derive(Default)]
struct Shared {
    /// Every exchange from its first byte on: a connection may stay idle after
    /// its last one, which must not wait for the next.
    log: Mutex<Vec<Arc<Mutex<Exchange>>>>,
    link: Mutex<Link>,
}

/// The counting proxy; it accepts connections as long as the runtime lives.
pub(super) struct Wire {
    addr: SocketAddr,
    shared: Arc<Shared>,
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
            shared: Arc::default(),
        };
        let shared = w.shared.clone();
        tokio::spawn(async move {
            loop {
                let (client, _) = l.accept().await.expect("proxy accept");
                tokio::spawn(forward(client, target, shared.clone()));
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
    /// Panics if the target refused a connection.
    pub(super) fn take(&self) -> BTreeMap<String, Sum> {
        if let Link::Broken(why) = &*self.shared.link() {
            panic!("{why}");
        }
        let mut out = BTreeMap::<String, Sum>::new();
        for e in self.shared.log().drain(..) {
            let e = e.lock().expect("exchange");
            out.entry(label(&e.head)).or_default().add(Sum {
                requests: 1,
                up: e.up,
                down: e.down,
            });
        }
        out
    }

    /// The run is over: from now on the target may be gone. Panics if it was
    /// before, unless the thread already does.
    pub(super) fn stop(&self) {
        let before = std::mem::replace(&mut *self.shared.link(), Link::Stopped);
        if let Link::Broken(why) = before
            && !std::thread::panicking()
        {
            panic!("{why}");
        }
    }
}

impl Shared {
    fn log(&self) -> MutexGuard<'_, Vec<Arc<Mutex<Exchange>>>> {
        self.log.lock().expect("proxy log")
    }

    /// Stays usable after the panic of [`Wire::take`], for the stop that follows.
    fn link(&self) -> MutexGuard<'_, Link> {
        self.link.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that `target` did not take a connection, which only a stopped
    /// run may see. Printed at once, as the phase may wait long for its end.
    fn unreachable(&self, target: SocketAddr, e: &std::io::Error) {
        let mut link = self.link();
        if matches!(*link, Link::Up) {
            let why = format!("the provider at {target} took no connection during the run: {e}");
            eprintln!("{why}");
            *link = Link::Broken(why);
        }
    }
}

/// Whether `chunk` starts a request: HTTP/1.1 clients do not pipeline, so a
/// request line only ever begins a chunk.
fn starts_request(chunk: &[u8]) -> bool {
    let line = chunk.split(|&b| b == b'\r').next().unwrap_or_default();
    line.ends_with(b" HTTP/1.1")
}

async fn forward(mut client: TcpStream, target: SocketAddr, shared: Arc<Shared>) {
    let mut server = match TcpStream::connect(target).await {
        Ok(s) => s,
        Err(e) => return shared.unreachable(target, &e),
    };
    client.set_nodelay(true).expect("nodelay");
    server.set_nodelay(true).expect("nodelay");
    let (mut up, mut down) = (vec![0; 65536], vec![0; 65536]);
    let mut cur: Option<Arc<Mutex<Exchange>>> = None;
    loop {
        // An error on either side ends the connection for both, as a close does.
        tokio::select! {
            n = client.read(&mut up) => {
                let Ok(n @ 1..) = n else { break };
                if starts_request(&up[..n]) {
                    cur = Some(Arc::default());
                    shared.log().extend(cur.clone());
                }
                {
                    let e = cur.as_ref().expect("a connection begins with a request");
                    let mut e = e.lock().expect("exchange");
                    e.up += n as u64;
                    let keep = n.min(HEAD - e.head.len());
                    e.head.extend_from_slice(&up[..keep]);
                }
                if server.write_all(&up[..n]).await.is_err() { break }
            }
            n = server.read(&mut down) => {
                let Ok(n @ 1..) = n else { break };
                if let Some(e) = &cur {
                    e.lock().expect("exchange").down += n as u64;
                }
                if client.write_all(&down[..n]).await.is_err() { break }
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A proxy whose target is gone.
    fn dangling() -> Wire {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        Wire::start(l.local_addr().expect("addr"))
    }

    /// Connects through `w` and waits until the proxy gave the connection up.
    async fn refused(w: &Wire) {
        let mut c = TcpStream::connect(w.addr).await.expect("proxy");
        assert_eq!(c.read(&mut [0]).await.expect("closed"), 0);
    }

    /// The connection stays open and idle between the two phases.
    #[tokio::test]
    async fn an_exchange_counts_in_the_phase_it_ran_in() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let w = Wire::start(l.local_addr().expect("addr"));
        let mut c = TcpStream::connect(w.addr).await.expect("proxy");
        let (mut s, _) = l.accept().await.expect("accept");
        for method in ["PUT", "DELETE"] {
            let request = format!("{method} / HTTP/1.1\r\n\r\n");
            c.write_all(request.as_bytes()).await.expect("request");
            let mut got = vec![0; request.len()];
            s.read_exact(&mut got).await.expect("request");
            s.write_all(b"ok").await.expect("answer");
            c.read_exact(&mut [0; 2]).await.expect("answer");
            let net = w.take();
            assert_eq!(net.keys().collect::<Vec<_>>(), [method]);
            let e = net[method];
            assert_eq!((e.requests, e.up, e.down), (1, request.len() as u64, 2));
        }
    }

    #[tokio::test]
    #[should_panic(expected = "took no connection during the run")]
    async fn a_target_gone_during_a_phase_fails_its_count() {
        let w = dangling();
        refused(&w).await;
        w.take();
    }

    #[tokio::test]
    #[should_panic(expected = "took no connection during the run")]
    async fn a_target_gone_after_the_last_count_fails_the_stop() {
        let w = dangling();
        refused(&w).await;
        w.stop();
    }

    #[tokio::test]
    async fn a_target_gone_after_the_stop_is_expected() {
        let w = dangling();
        w.stop();
        refused(&w).await;
        assert!(w.take().is_empty());
        w.stop();
    }
}
