//! How long each request spent in a fake server: the log both fakes
//! ([`crate::google`], [`crate::dav`]) keep for benchmark Z2, which subtracts
//! the provider's time from a write's time to get the node's own. It also
//! keeps what broke a fake, so a test ends with that instead of the connection
//! error a client sees.

use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::Poll;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use tokio::net::TcpListener;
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
    /// The first thing that broke the fake.
    broken: Arc<OnceLock<String>>,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            served: Arc::default(),
            open: watch::Sender::new(0),
            broken: Arc::default(),
        }
    }
}

impl Log {
    fn lock(&self) -> MutexGuard<'_, Vec<Served>> {
        // A push cannot leave the vector inconsistent.
        self.served.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Panics when a request handler panicked or the server ended: from then on
    /// the fake's answers mean nothing.
    pub(crate) fn check(&self) {
        if let Some(why) = self.broken.get() {
            panic!("the fake is broken: {why}");
        }
    }

    /// [`Log::check`] for the drop of a fake, silent in a test that already
    /// fails.
    pub(crate) fn check_on_drop(&self) {
        if !std::thread::panicking() {
            self.check();
        }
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

/// The payload of [`lose_answer`].
struct AnswerLost;

/// Ends a request's connection without an answer, past the panic hook (and
/// its message); the one unwind of a handler that does not break the fake.
pub(crate) fn lose_answer() -> ! {
    resume_unwind(Box::new(AnswerLost))
}

/// What `next`, a route or a task of the fake, gives; a panic in it breaks the
/// fake and goes on, so the client of a route loses its connection.
pub(crate) async fn guard<T>(log: &Log, name: &str, next: impl Future<Output = T>) -> T {
    let mut next = pin!(next);
    let caught = poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| next.as_mut().poll(cx))) {
            Ok(polled) => polled.map(Ok),
            Err(panic) => Poll::Ready(Err(panic)),
        },
    );
    match caught.await {
        Ok(r) => r,
        Err(panic) => {
            if !panic.is::<AnswerLost>() {
                let why = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("its message is on stderr");
                log.broken.get_or_init(|| format!("{name} panicked: {why}"));
            }
            resume_unwind(panic)
        }
    }
}

/// Serves `app` until the task is aborted; an end by itself breaks the fake.
pub(crate) async fn serve(listener: TcpListener, app: Router, log: Log) {
    let end = axum::serve(listener, app).await;
    log.broken
        .get_or_init(|| format!("its server ended: {end:?}"));
}

/// Middleware: times the whole route (the outermost layer of a fake).
pub(crate) async fn record(State(log): State<Log>, req: Request<Body>, next: Next) -> Response {
    log.open.send_modify(|n| *n += 1);
    let _open = Open(&log.open);
    let method = req.method().to_string();
    let path = req.uri().path().to_owned();
    let start = Instant::now();
    let mut resp = guard(&log, &format!("{method} {path}"), next.run(req)).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[should_panic(expected = "the fake is broken: the notifier panicked: no channel 7")]
    async fn a_panic_in_a_task_breaks_the_fake() {
        let log = Log::default();
        let task = log.clone();
        let work = async { panic!("no channel {}", 7) };
        let run = tokio::spawn(async move { guard::<()>(&task, "the notifier", work).await });
        run.await.expect_err("the panic goes on");
        log.check();
    }
}
