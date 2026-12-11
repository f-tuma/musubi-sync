//! How long each request spent in a fake server: the log both fakes
//! ([`crate::google`], [`crate::dav`]) keep for benchmark Z2, which subtracts
//! the provider's time from a write's time to get the node's own.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;

/// One request a fake answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Served {
    /// `METHOD /path?query`.
    pub line: String,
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

/// The shared log a fake's [`record`] layer appends to.
#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<Served>>>);

impl Log {
    fn lock(&self) -> MutexGuard<'_, Vec<Served>> {
        // A push cannot leave the vector inconsistent.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every request answered so far, in the order the answers finished.
    pub(crate) fn all(&self) -> Vec<Served> {
        self.lock().clone()
    }
}

/// Middleware: times the whole route (the outermost layer of a fake).
pub(crate) async fn record(State(log): State<Log>, req: Request<Body>, next: Next) -> Response {
    let line = format!(
        "{} {}",
        req.method(),
        req.uri().path_and_query().map_or("/", |p| p.as_str())
    );
    let start = Instant::now();
    let resp = next.run(req).await;
    log.lock().push(Served {
        line,
        start,
        took: start.elapsed(),
    });
    resp
}
