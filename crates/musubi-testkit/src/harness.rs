//! Whole-binary harness: `musubi-syncd` as a child process over [`FakeGoogle`]
//! (the crash tests of `musubi-syncd/tests/crash.rs` and the `bench` binary).
//!
//! [`Daemon`] collects the child's stderr, waits for lines in it (the
//! `listening on` banner, `musubi-crashpoint:` markers) and sends SIGKILL on
//! demand and on drop. [`Api`] is the HTTP client side: tenants, keys, the
//! OAuth sign-in against the fake, `/v1/changes`. [`Sse`] follows
//! `/v1/stream`, the signal a test waits on for committed changes. [`Rng`]
//! makes every random choice reproducible from a printed seed.

use std::io::{BufRead, BufReader, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::google::FakeGoogle;

/// Instance admin key of [`config`].
pub const ADMIN_KEY: &str = "instance-admin-key-for-tests-0123456789";

/// Prefix of the line a crash point prints before it blocks.
pub const CRASH_MARK: &str = "musubi-crashpoint: ";

/// A `musubi-syncd` configuration listening on `listen` over `data`, signing
/// in against `g`.
pub fn config(listen: SocketAddr, data: &Path, g: &FakeGoogle) -> Value {
    json!({
        "listen": listen.to_string(),
        "data_dir": data,
        "public_url": format!("http://{listen}/"),
        "admin_key": ADMIN_KEY,
        "signing_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=",
        "token_key": "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=",
        "google": {
            "client_id": "musubi-test.apps.example",
            "client_secret": "test-secret",
            "auth_url": g.auth_url(),
            "token_url": g.token_url(),
            "api_base": g.calendar_api(),
            "tasks_api_base": g.tasks_api(),
            "people_api_base": g.people_api(),
        },
    })
}

/// An address for a server the caller starts, restarts included: no other
/// call, test process or outgoing connection gets it meanwhile.
///
/// Linux only: the IP is this process's own, and only Linux answers on all of
/// `127.0.0.0/8` without setup. A port the system hands out on `127.0.0.1`
/// never collides with it. The port is below the range the system hands out,
/// past those a server on `0.0.0.0` has.
pub fn free_addr() -> SocketAddr {
    static PORT: AtomicU16 = AtomicU16::new(10_000);
    // A pid has at most 22 bits (`PID_MAX_LIMIT`).
    let [_, a, b, c] = std::process::id().to_be_bytes();
    let ip = Ipv4Addr::new(127, 128 | a, b, c);
    loop {
        let addr = SocketAddr::from((ip, PORT.fetch_add(1, Ordering::Relaxed)));
        match TcpListener::bind(addr) {
            Ok(_) => return addr,
            Err(e) if e.kind() == ErrorKind::AddrInUse => {}
            Err(e) => panic!("bind {addr}: {e}"),
        }
    }
}

#[derive(Default)]
struct Log {
    lines: Vec<String>,
    closed: bool,
}

/// A child process whose stderr is collected; killed (SIGKILL) on drop. A drop
/// by a panic prints the end of its log: a failed request says only "internal".
pub struct Daemon {
    child: Child,
    log: Arc<(Mutex<Log>, Condvar)>,
}

impl Daemon {
    /// Starts `cmd` with stdin and stdout closed and stderr collected.
    pub fn spawn(mut cmd: Command) -> std::io::Result<Self> {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let log = Arc::new((Mutex::new(Log::default()), Condvar::new()));
        let stderr = child.stderr.take().expect("piped");
        let sink = log.clone();
        std::thread::spawn(move || {
            let lines = BufReader::new(stderr).lines();
            for line in lines.map_while(Result::ok) {
                sink.0.lock().expect("log").lines.push(line);
                sink.1.notify_all();
            }
            sink.0.lock().expect("log").closed = true;
            sink.1.notify_all();
        });
        Ok(Self { child, log })
    }

    /// Starts `musubi-syncd serve` and waits until it listens.
    pub fn serve(bin: &Path, config: &Path, env: &[(&str, String)]) -> Self {
        let mut cmd = Command::new(bin);
        cmd.arg("serve").arg("--config").arg(config);
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        let d = Self::spawn(cmd).expect("spawn musubi-syncd");
        assert!(
            d.wait_line("musubi-syncd: listening on", Duration::from_secs(30))
                .is_some(),
            "musubi-syncd did not start:\n{}",
            d.tail(40)
        );
        d
    }

    /// Waits for a stderr line containing `needle` (from the start of the
    /// log); `None` on timeout or when the process closed stderr.
    pub fn wait_line(&self, needle: &str, timeout: Duration) -> Option<String> {
        self.wait_any(&[needle], timeout)
    }

    /// Waits for the first stderr line containing any of `needles` (from the
    /// start of the log); `None` on timeout or when the process closed stderr.
    pub fn wait_any(&self, needles: &[&str], timeout: Duration) -> Option<String> {
        wait_any(&self.log, needles, timeout)
    }

    /// [`Self::wait_any`] on a blocking thread, so a test can race it
    /// against a request (`tokio::select!`).
    pub async fn wait_any_async(&self, needles: &[&str], timeout: Duration) -> Option<String> {
        let log = self.log.clone();
        let needles: Vec<String> = needles.iter().map(|n| (*n).to_owned()).collect();
        tokio::task::spawn_blocking(move || {
            let needles: Vec<&str> = needles.iter().map(String::as_str).collect();
            wait_any(&log, &needles, timeout)
        })
        .await
        .expect("log waiter")
    }

    /// Whether the node started by [`Self::serve`] writes the WAL of `main.db`
    /// ahead with zeros, which it says before it listens; `None` if it does
    /// not say.
    pub fn writes_wal_ahead(&self) -> Option<bool> {
        const SAYS: &str = "musubi-syncd: WAL of main.db written ahead: ";
        let line = self.wait_line(SAYS, Duration::ZERO)?;
        let (_, ahead) = line.split_once(SAYS).expect("the line has it");
        let ahead = ahead.split(' ').next().expect("a word");
        Some(ahead.parse().expect("true or false"))
    }

    /// The last `n` stderr lines.
    pub fn tail(&self, n: usize) -> String {
        let log = self.log.0.lock().expect("log");
        log.lines[log.lines.len().saturating_sub(n)..].join("\n")
    }

    /// Kills the process and returns everything it wrote to stderr.
    pub fn into_log(mut self) -> String {
        self.kill();
        let (log, closed) = &*self.log;
        let log = log.lock().expect("log");
        let log = closed.wait_while(log, |l| !l.closed).expect("log");
        log.lines.join("\n")
    }

    /// Process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Resident set size in KiB (Linux `/proc`).
    pub fn rss_kib(&self) -> Option<u64> {
        let s = std::fs::read_to_string(format!("/proc/{}/status", self.pid())).ok()?;
        let line = s.lines().find(|l| l.starts_with("VmRSS:"))?;
        line.split_whitespace().nth(1)?.parse().ok()
    }

    /// Sends SIGKILL and reaps the process.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Waits for the process to exit by itself.
    pub fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait()
    }
}

/// The first line of `log` containing any of `needles`; `None` on timeout or
/// when the process closed stderr.
fn wait_any(log: &(Mutex<Log>, Condvar), needles: &[&str], timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let (m, cv) = log;
    let mut log = m.lock().expect("log");
    loop {
        let hit = |l: &&String| needles.iter().any(|n| l.contains(n));
        if let Some(l) = log.lines.iter().find(hit) {
            return Some(l.clone());
        }
        let left = deadline.checked_duration_since(Instant::now())?;
        if log.closed {
            return None;
        }
        log = cv.wait_timeout(log, left).expect("log").0;
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill();
        if std::thread::panicking() {
            // Killed, so the reader comes to the end of the log.
            if let Ok(log) = self.log.0.lock()
                && let Ok(log) = self.log.1.wait_while(log, |l| !l.closed)
            {
                let from = log.lines.len().saturating_sub(40);
                eprintln!(
                    "log of process {}:\n{}",
                    self.pid(),
                    log.lines[from..].join("\n")
                );
            }
        }
    }
}

/// SplitMix64: small, seedable, good enough to pick kill points and changes.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    /// A generator from `seed`.
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// The next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (`n > 0`).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// A client of `/v1/stream`: each event is a committed journal head.
pub struct Sse {
    resp: reqwest::Response,
    buf: String,
}

impl Sse {
    /// Opens the stream of the tenant whose read credential is `token`.
    /// Open it before the action whose commits it waits for.
    pub async fn open(api: &Api, token: &str) -> Self {
        let resp = api
            .http
            .get(format!("{}/v1/stream", api.base))
            .bearer_auth(token)
            // The client's 60 s cap covers the whole body; callers bound each wait.
            .timeout(Duration::from_secs(24 * 3600))
            .send()
            .await
            .expect("stream");
        assert_eq!(resp.status(), 200, "stream");
        Self {
            resp,
            buf: String::new(),
        }
    }

    /// The id (head seq) of the next event.
    pub async fn next_id(&mut self) -> u64 {
        loop {
            if let Some(i) = self.buf.find("\n\n") {
                let ev: String = self.buf.drain(..i + 2).collect();
                if let Some(id) = ev.lines().find_map(|l| l.strip_prefix("id: ")) {
                    return id.trim().parse().expect("seq");
                }
                continue;
            }
            let chunk = self
                .resp
                .chunk()
                .await
                .expect("stream")
                .expect("stream open");
            self.buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    /// Waits for an event past `last`; returns its id.
    pub async fn past(&mut self, last: u64) -> u64 {
        loop {
            let id = tokio::time::timeout(Duration::from_secs(120), self.next_id())
                .await
                .expect("no SSE event");
            if id > last {
                return id;
            }
        }
    }

    /// `check` now and after each event until it returns a value; panics
    /// with `what` when `timeout` passes first.
    pub async fn until<T>(
        &mut self,
        what: &str,
        timeout: Duration,
        mut check: impl AsyncFnMut() -> Option<T>,
    ) -> T {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(v) = check().await {
                return v;
            }
            tokio::time::timeout_at(deadline, self.next_id())
                .await
                .unwrap_or_else(|_| panic!("no {what} within {timeout:?}"));
        }
    }
}

/// HTTP client of one node.
#[derive(Clone)]
pub struct Api {
    /// `http://host:port`.
    pub base: String,
    /// The client (no redirects, so the fake's consent redirect can be read).
    pub http: reqwest::Client,
}

impl Api {
    /// A client of the node at `addr`.
    pub fn new(addr: SocketAddr) -> Self {
        // reqwest's `rustls-no-provider` needs a process default; another
        // caller may have installed it already.
        let _ = rustls::crypto::ring::default_provider().install_default();
        Self {
            base: format!("http://{addr}"),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .build()
                .expect("client"),
        }
    }

    /// Sends a request; the status and the JSON body (`null` if none).
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<Value>,
    ) -> reqwest::Result<(u16, Value)> {
        self.call_with(method, path, auth, body, &[]).await
    }

    /// [`Api::call`] with extra request headers (`Idempotency-Key`).
    pub async fn call_with(
        &self,
        method: &str,
        path: &str,
        auth: Option<&str>,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> reqwest::Result<(u16, Value)> {
        let url = if path.starts_with("http") {
            path.to_owned()
        } else {
            format!("{}{path}", self.base)
        };
        let mut r = self.http.request(method.parse().expect("method"), url);
        if let Some(a) = auth {
            r = r.bearer_auth(a);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        let resp = r.send().await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
    }

    async fn ok(&self, method: &str, path: &str, auth: Option<&str>, body: Option<Value>) -> Value {
        let (s, v) = self.call(method, path, auth, body).await.expect("request");
        assert!((200..300).contains(&s), "{method} {path}: {s} {v}");
        v
    }

    /// Creates a tenant; returns its id.
    pub async fn tenant(&self) -> String {
        let v = self
            .ok("POST", "/v1/admin/tenants", Some(ADMIN_KEY), None)
            .await;
        v["id"].as_str().expect("id").to_owned()
    }

    /// Creates an API key with `scope` (`read` or `admin`).
    pub async fn key(&self, tenant: &str, scope: &str) -> String {
        let path = format!("/v1/admin/tenants/{tenant}/keys");
        let v = self
            .ok(
                "POST",
                &path,
                Some(ADMIN_KEY),
                Some(json!({ "scope": scope })),
            )
            .await;
        v["key"].as_str().expect("key").to_owned()
    }

    /// Signs in to the fake Google with the tenant's admin key: consent,
    /// then the callback. Returns the account id.
    pub async fn connect(&self, admin: &str) -> String {
        let callback = self.consent(admin).await;
        let v = self.ok("GET", &callback, None, None).await;
        v["account"].as_str().expect("account").to_owned()
    }

    /// Starts connecting an account and consents at the fake: the OAuth
    /// callback URL, not yet followed (it does the token exchange).
    pub async fn consent(&self, admin: &str) -> String {
        let v = self
            .ok(
                "POST",
                "/v1/accounts",
                Some(admin),
                Some(json!({ "provider": "google" })),
            )
            .await;
        let consent = self
            .http
            .get(v["authorization_url"].as_str().expect("url"))
            .send()
            .await
            .expect("consent");
        consent.headers()["location"]
            .to_str()
            .expect("ascii")
            .to_owned()
    }

    /// `GET /v1/changes?since=…&limit=…`.
    pub async fn changes(
        &self,
        key: &str,
        since: u64,
        limit: u32,
    ) -> reqwest::Result<(u16, Value)> {
        let path = format!("/v1/changes?since={since}&limit={limit}");
        self.call("GET", &path, Some(key), None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_free_address_stays_free() {
        let addr = free_addr();
        let _same_port = TcpListener::bind(("127.0.0.1", addr.port()));
        let _any: Vec<_> = (0..200)
            .map(|_| TcpListener::bind("127.0.0.1:0").expect("bind"))
            .collect();
        let _others: Vec<_> = (0..200)
            .map(|_| TcpListener::bind(free_addr()).expect("bind"))
            .collect();
        TcpListener::bind(addr).expect("still free");
    }
}
