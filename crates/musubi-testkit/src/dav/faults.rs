//! Write-side controls of the fake DAV server (plan, chapter 8): holding
//! writes, jitter, and reading what the server stores without DAV.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::watch;

use super::FakeDav;
use super::state::split_object;

/// Holds `PUT` and `DELETE` until [`FakeDav::release`] and counts the
/// requests waiting, those of [`FakeDav::hold_next`] included.
pub(super) struct Gate {
    held: watch::Sender<bool>,
    in_flight: watch::Sender<usize>,
    dropping: AtomicBool,
    /// Answers of handled writes wait ([`FakeDav::hold_answers`]).
    answers: watch::Sender<bool>,
    answering: watch::Sender<usize>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            held: watch::Sender::new(false),
            in_flight: watch::Sender::new(0),
            dropping: AtomicBool::new(false),
            answers: watch::Sender::new(false),
            answering: watch::Sender::new(0),
        }
    }
}

/// Counts a write as waiting for its lifetime: also when its connection
/// closes meanwhile and its handler is dropped.
struct Waiting<'a>(&'a watch::Sender<usize>);

impl<'a> Waiting<'a> {
    fn enter(count: &'a watch::Sender<usize>) -> Self {
        count.send_modify(|n| *n += 1);
        Self(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl Gate {
    /// Waits while writes are held, counted in flight; whether the write is
    /// to be done ([`FakeDav::drop_held`] ends it undone).
    pub(super) async fn pass(&self) -> bool {
        let _waiting = Waiting::enter(&self.in_flight);
        let mut held = self.held.subscribe();
        // The sender lives in `self`.
        held.wait_for(|h| !h).await.expect("gate alive");
        !self.dropping.load(Ordering::SeqCst)
    }

    /// Waits until the sender of `hold` is dropped, counted in flight.
    pub(super) async fn wait(&self, mut hold: watch::Receiver<()>) {
        let _waiting = Waiting::enter(&self.in_flight);
        // Nothing is sent: it ends when the sender is dropped.
        let _ = hold.changed().await;
    }

    /// Waits while answers are held, counted as answering.
    pub(super) async fn answer(&self) {
        let mut held = self.answers.subscribe();
        let _waiting = Waiting::enter(&self.answering);
        // The sender lives in `self`.
        held.wait_for(|h| !h).await.expect("gate alive");
    }
}

impl FakeDav {
    /// Makes every `PUT` and `DELETE` wait before it is handled, counted in
    /// flight, until [`FakeDav::release`]. Reads go on.
    pub fn hold(&self) {
        self.inner.gate.held.send_replace(true);
    }

    /// Lets held writes go on.
    pub fn release(&self) {
        self.inner.gate.held.send_replace(false);
    }

    /// Makes the next `n` requests matching `req` wait before they are
    /// handled, counted in flight, until [`FakeDav::release_next`]; other
    /// requests go on.
    pub fn hold_next(&self, req: super::Req, n: u32) {
        self.inner.lock().hold_next = Some((req, n, watch::Sender::new(())));
    }

    /// Lets the requests held by [`FakeDav::hold_next`] go on and holds no
    /// more of them.
    pub fn release_next(&self) {
        self.inner.lock().hold_next = None;
    }

    /// Ends the held writes without doing them, as if they never arrived
    /// (they answer `503`), and stops holding. Returns once none waits.
    pub async fn drop_held(&self) {
        self.inner.gate.dropping.store(true, Ordering::SeqCst);
        self.release();
        let mut rx = self.inner.gate.in_flight.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        rx.wait_for(|c| *c == 0).await.expect("gate alive");
        self.inner.gate.dropping.store(false, Ordering::SeqCst);
    }

    /// Waits until `n` requests are held.
    pub async fn reached(&self, n: usize) {
        let mut rx = self.inner.gate.in_flight.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        rx.wait_for(|c| *c >= n).await.expect("gate alive");
    }

    /// Makes the answer of every `PUT` and `DELETE` wait after the write was
    /// done, until [`FakeDav::release_answers`].
    pub fn hold_answers(&self) {
        self.inner.gate.answers.send_replace(true);
    }

    /// Sends the held answers.
    pub fn release_answers(&self) {
        self.inner.gate.answers.send_replace(false);
    }

    /// Waits until `n` writes are done and their answers held.
    pub async fn answering(&self, n: usize) {
        let mut rx = self.inner.gate.answering.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        rx.wait_for(|c| *c >= n).await.expect("gate alive");
    }

    /// Drops every fault set by [`FakeDav::fail`].
    pub fn clear_faults(&self) {
        self.inner.lock().faults.clear();
    }

    /// Changes the spread of the delay: each response waits
    /// `latency ± jitter` from now on (`google::jittered`).
    pub fn set_jitter(&self, jitter: Duration) {
        self.inner.lock().jitter = jitter;
    }

    /// The stored body of a live object, as `GET` serves it.
    pub fn body(&self, path: &str) -> Option<String> {
        let s = self.inner.lock();
        let (col, name) = split_object(path);
        s.collections.get(col)?.objects.get(name)?.body.clone()
    }

    /// Paths of the live objects of a collection, sorted.
    pub fn objects(&self, collection: &str) -> Vec<String> {
        let s = self.inner.lock();
        s.collections
            .get(collection)
            .map(|c| {
                c.objects
                    .iter()
                    .filter(|(_, o)| o.body.is_some())
                    .map(|(n, _)| format!("{collection}{n}"))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// `body` with the first `property` line (`NAME:` or `NAME;…:`) replaced by
/// `NAME:value`, or such a line added before the end of the first component
/// that is not a time zone or an alarm when there is none.
pub fn set_property(body: &str, property: &str, value: &str) -> String {
    let line = format!("{property}:{value}");
    let mut lines: Vec<&str> = body.lines().collect();
    let named = |l: &&str| {
        l.strip_prefix(property)
            .is_some_and(|r| r.starts_with(':') || r.starts_with(';'))
    };
    if let Some(i) = lines.iter().position(named) {
        lines[i] = &line;
    } else {
        let end = lines.iter().position(|l| {
            l.starts_with("END:")
                && !matches!(
                    *l,
                    "END:VTIMEZONE" | "END:STANDARD" | "END:DAYLIGHT" | "END:VALARM"
                )
        });
        lines.insert(end.unwrap_or(lines.len()), &line);
    }
    lines.join("\r\n") + "\r\n"
}

#[cfg(test)]
mod tests {
    use super::set_property;

    #[test]
    fn set_property_replaces_the_first_line_or_adds_one_in_the_component() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY;LANGUAGE=en:a\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(
            set_property(ics, "SUMMARY", "b"),
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:b\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        assert_eq!(
            set_property(ics, "DESCRIPTION", "d"),
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY;LANGUAGE=en:a\r\nDESCRIPTION:d\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        // `SUMMARYX` is another property.
        let x = "BEGIN:VCARD\r\nSUMMARYX:a\r\nEND:VCARD\r\n";
        assert_eq!(
            set_property(x, "SUMMARY", "b"),
            "BEGIN:VCARD\r\nSUMMARYX:a\r\nSUMMARY:b\r\nEND:VCARD\r\n"
        );
    }
}
