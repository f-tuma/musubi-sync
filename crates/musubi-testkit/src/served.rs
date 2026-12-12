//! How long each request spent in a fake server: the log both fakes
//! ([`crate::google`], [`crate::dav`]) keep for benchmark Z2, which subtracts
//! the provider's time from a write's time to get the node's own.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use tokio::sync::watch;

/// One request a fake answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    /// `GET`, `PUT`, `REPORT`, …
    pub method: String,
    /// The request path as sent, without the query.
    pub path: String,
    /// The decoded paths a DAV multiget asked for; empty for other requests.
    pub names: Vec<String>,
    /// When the fake received it.
    pub start: Instant,
    /// From receipt to the finished answer: latency, holds and handler.
    pub took: Duration,
}

impl Served {
    /// When the answer was finished.
    pub fn end(&self) -> Instant {
        self.start + self.took
    }
}

/// What a handler puts in its response's extensions to fill
/// [`Served::names`].
#[derive(Clone)]
pub(crate) struct Names(pub(crate) Vec<String>);

/// The shared log a fake's [`record`] layer appends to, and the number of
/// requests it is still timing.
#[derive(Clone)]
pub(crate) struct Log {
    served: Arc<Mutex<Vec<Served>>>,
    open: watch::Sender<usize>,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            served: Arc::default(),
            open: watch::Sender::new(0),
        }
    }
}

impl Log {
    fn lock(&self) -> MutexGuard<'_, Vec<Served>> {
        // A push cannot leave the vector inconsistent.
        self.served.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until no request is being answered, then takes every request
    /// answered since the last call, in the order the answers finished.
    pub(crate) async fn take(&self) -> Vec<Served> {
        let mut rx = self.open.subscribe();
        // The sender lives in `self`.
        rx.wait_for(|n| *n == 0).await.expect("log alive");
        std::mem::take(&mut *self.lock())
    }
}

/// Counts one request in [`record`] until dropped (a cancelled one included).
struct Open<'a>(&'a watch::Sender<usize>);

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// Middleware: times the whole route (the outermost layer of a fake).
pub(crate) async fn record(State(log): State<Log>, req: Request<Body>, next: Next) -> Response {
    log.open.send_modify(|n| *n += 1);
    let _open = Open(&log.open);
    let method = req.method().to_string();
    let path = req.uri().path().to_owned();
    let start = Instant::now();
    let mut resp = next.run(req).await;
    let took = start.elapsed();
    let names = resp
        .extensions_mut()
        .remove::<Names>()
        .map_or_else(Vec::new, |n| n.0);
    // Pushed before `_open` drops, so `take` after idle sees it.
    log.lock().push(Served {
        method,
        path,
        names,
        start,
        took,
    });
    resp
}
