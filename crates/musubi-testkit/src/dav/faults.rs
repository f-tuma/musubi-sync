//! Write-side controls of the fake DAV server (plan, chapter 8): holding
//! writes, jitter, and reading what the server stores without DAV.

use std::time::Duration;

use tokio::sync::watch;

use super::{FakeDav, split_object};

/// Holds `PUT` and `DELETE` until [`FakeDav::release`] and counts the ones
/// waiting.
pub(super) struct Gate {
    held: watch::Sender<bool>,
    in_flight: watch::Sender<usize>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            held: watch::Sender::new(false),
            in_flight: watch::Sender::new(0),
        }
    }
}

impl Gate {
    /// Waits while writes are held, counted in flight.
    pub(super) async fn pass(&self) {
        self.in_flight.send_modify(|n| *n += 1);
        let mut held = self.held.subscribe();
        // The sender lives in `self`.
        held.wait_for(|h| !h).await.expect("gate alive");
        self.in_flight.send_modify(|n| *n -= 1);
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

    /// Waits until `n` writes are held.
    pub async fn reached(&self, n: usize) {
        let mut rx = self.inner.gate.in_flight.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        rx.wait_for(|c| *c >= n).await.expect("gate alive");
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
