// The warnings an engine logs: part of the harness, which installs the
// subscriber.

/// The WARN messages logged on this thread while the guard lives.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

thread_local! {
    /// Where this thread's warnings go.
    static CAPTURING: std::cell::RefCell<Option<Warnings>> = const { std::cell::RefCell::new(None) };
}

/// Ends the capture.
struct Capture;

impl Drop for Capture {
    fn drop(&mut self) {
        CAPTURING.set(None);
    }
}

impl Warnings {
    fn capture() -> (Self, Capture) {
        PerThread::install();
        let w = Self::default();
        CAPTURING.set(Some(w.clone()));
        (w, Capture)
    }

    /// (outages started, outages ended).
    fn outages(&self) -> (usize, usize) {
        let l = self.0.lock().unwrap();
        let n = |s: &str| l.iter().filter(|m| m.contains(s)).count();
        (n("deliveries of the account fail in passing"), n("no delivery of the account fails"))
    }
}

/// The subscriber of the whole test binary: hands each warning to the
/// capture of the thread that logs it.
///
/// tracing asks once, on the thread that reaches a log statement first,
/// whether anybody wants it, and keeps the answer for the process. With a
/// subscriber per thread (`set_default`) that thread may be another test's
/// that has none, and the statement stays silent for all. This one is global
/// and [`engine_for`] installs it before any engine exists.
struct PerThread;

impl PerThread {
    fn install() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::subscriber::set_global_default(PerThread).unwrap());
    }
}

struct Message<'a>(&'a mut String);

impl tracing::field::Visit for Message<'_> {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        if f.name() == "message" {
            *self.0 = format!("{v:?}");
        }
    }
}

impl tracing::Subscriber for PerThread {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        *m.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        CAPTURING.with_borrow(|c| {
            if let Some(w) = c {
                let mut m = String::new();
                e.record(&mut Message(&mut m));
                w.0.lock().unwrap().push(m);
            }
        });
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
