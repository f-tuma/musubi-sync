//! Error reporting to a Sentry-compatible backend: the client, its tracing
//! layer and the scrubber every event and breadcrumb passes before it leaves
//! the process. Settings and what is sent: `config.rs`, section `sentry`.

use std::borrow::Cow;
use std::collections::BTreeMap;

use sentry::integrations::tracing::{BreadcrumbLayer, ErrorLayer};
use sentry::protocol::{Breadcrumb, Context, Event, Value};
use tracing::{Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, filter_fn};
use tracing_subscriber::registry::LookupSpan;

use crate::config::SentrySettings;

/// Starts the client when a DSN is set: `SENTRY_DSN`, else `s.dsn`. `None`
/// without one. The guard flushes queued events when it drops, so it lives
/// as long as the process.
pub fn init(s: &SentrySettings) -> Result<Option<sentry::ClientInitGuard>, String> {
    let env = std::env::var("SENTRY_DSN").ok().filter(|d| !d.is_empty());
    let Some(dsn) = env.or_else(|| s.dsn.clone()) else {
        return Ok(None);
    };
    let options = options(s, &dsn)?;
    // reqwest's `rustls-no-provider` takes the process default; Err means one is installed.
    let _ = rustls::crypto::ring::default_provider().install_default();
    Ok(Some(sentry::init(options)))
}

/// Client options for `dsn`: no default PII, every event and breadcrumb scrubbed.
pub fn options(s: &SentrySettings, dsn: &str) -> Result<sentry::ClientOptions, String> {
    // The parse error never repeats the DSN, which holds the project key.
    let dsn = dsn.parse().map_err(|e| format!("sentry.dsn: {e}"))?;
    if !(0.0..=1.0).contains(&s.traces_sample_rate) {
        return Err("sentry.traces_sample_rate must be between 0 and 1".into());
    }
    let mut o = sentry::ClientOptions::new()
        .traces_sample_rate(s.traces_sample_rate)
        .send_default_pii(false)
        .before_send(|e| Some(scrub_event(e)))
        .before_breadcrumb(|b| Some(scrub_breadcrumb(b)));
    o.dsn = Some(dsn);
    o.release = s
        .release
        .clone()
        .map(Cow::Owned)
        .or_else(|| sentry::release_name!());
    o.environment = s.environment.clone().map(Cow::Owned);
    Ok(o)
}

/// `error!` as an event, `warn!` and `info!` as breadcrumbs.
pub fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let crumbs = filter_fn(|m| matches!(*m.level(), Level::WARN | Level::INFO));
    ErrorLayer::new()
        .with_filter(LevelFilter::ERROR)
        .and_then(BreadcrumbLayer::new().with_filter(crumbs))
}

/// Where sentry-tracing puts a log's fields.
const FIELDS_CONTEXT: &str = "Rust Tracing Fields";
/// Contexts that may leave the process: the log's fields (scrubbed), its
/// module, file and line, and the trace ids.
const CONTEXTS: &[&str] = &[FIELDS_CONTEXT, "Rust Tracing Location", "trace"];
/// Log fields that may leave the process: ids, states and errors. Anything
/// else (item content, response bodies, decode reasons) is dropped.
const FIELDS: &[&str] = &[
    "tenant",
    "account",
    "provider",
    "collection",
    "entity",
    "placement",
    "pos",
    "job",
    "channel",
    "lane",
    "kind",
    "method",
    "status",
    "pass",
    "items",
    "released",
    "missing",
    "full_reads",
    "wait",
    "retry_in",
    "until",
    "key",
    "href",
    "url",
    "path",
    "dir",
    "error",
];
/// Fields that also become tags, so events group by tenant, account and provider.
const TAGS: &[&str] = &["tenant", "account", "provider"];

fn scrub_event(mut e: Event<'static>) -> Event<'static> {
    e.user = None;
    e.request = None;
    e.extra.clear();
    e.message = e.message.as_deref().map(scrub_text);
    if let Some(l) = &mut e.logentry {
        l.message = scrub_text(&l.message);
        l.params.clear();
    }
    for x in &mut e.exception.values {
        x.value = x.value.as_deref().map(scrub_text);
    }
    e.tags.retain(|k, _| TAGS.contains(&k.as_str()));
    e.contexts.retain(|k, _| CONTEXTS.contains(&k.as_str()));
    if let Some(Context::Other(fields)) = e.contexts.get_mut(FIELDS_CONTEXT) {
        scrub_fields(fields);
        for (k, v) in fields.iter().filter(|(k, _)| TAGS.contains(&k.as_str())) {
            let v = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            e.tags.insert(k.clone(), v);
        }
    }
    let crumbs = std::mem::take(&mut e.breadcrumbs.values);
    e.breadcrumbs.values = crumbs.into_iter().map(scrub_breadcrumb).collect();
    e
}

fn scrub_breadcrumb(mut b: Breadcrumb) -> Breadcrumb {
    b.message = b.message.as_deref().map(scrub_text);
    scrub_fields(&mut b.data);
    b
}

fn scrub_fields(fields: &mut BTreeMap<String, Value>) {
    fields.retain(|k, _| FIELDS.contains(&k.as_str()));
    fields.values_mut().for_each(scrub_value);
}

fn scrub_value(v: &mut Value) {
    match v {
        Value::String(s) => *s = scrub_text(s),
        Value::Array(a) => a.iter_mut().for_each(scrub_value),
        Value::Object(o) => o.values_mut().for_each(scrub_value),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

const REDACTED: &str = "[redacted]";
/// Words naming a secret: their inline value (`token=…`, `"password":"…"`)
/// or, when they end in `:` or `=`, the next word is redacted.
const SECRET_WORDS: &[&str] = &[
    "token",
    "password",
    "passwd",
    "secret",
    "authorization",
    "cookie",
    "credential",
    "api_key",
    "apikey",
];

/// `s` with emails, userinfo, URL queries and credentials replaced, word by word.
fn scrub_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let (mut redact_next, mut prev_secret) = (false, false);
    for part in s.split_inclusive(char::is_whitespace) {
        let word = part.trim_end_matches(char::is_whitespace);
        let lower = word.to_ascii_lowercase();
        let names_secret = SECRET_WORDS.iter().any(|w| lower.contains(w));
        let value_follows = (names_secret
            && lower.trim_end_matches(['"', '\'']).ends_with([':', '=']))
            || lower.trim_matches(|c: char| !c.is_ascii_alphanumeric()) == "bearer"
            || word == "Basic";
        if word.is_empty() {
        } else if word.chars().all(|c| matches!(c, ':' | '=')) {
            // A lone `=` or `:` between a secret's name and its value.
            out.push_str(word);
            redact_next |= prev_secret;
        } else if redact_next || lower.contains('@') || lower.contains("%40") {
            out.push_str(REDACTED);
            redact_next = value_follows;
        } else if let (true, Some(q)) = (lower.contains("://"), word.find('?')) {
            out.push_str(&word[..=q]);
            out.push_str(REDACTED);
            redact_next = false;
        } else if names_secret && !value_follows && lower.contains([':', '=']) {
            out.push_str(REDACTED);
            redact_next = false;
        } else {
            out.push_str(word);
            redact_next = value_follows;
        }
        if !word.is_empty() {
            prev_secret = names_secret;
        }
        out.push_str(&part[word.len()..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_loses_emails_credentials_and_queries() {
        for (input, want) in [
            ("sent by ann@example.com today", "sent by [redacted] today"),
            ("/dav/calendars/ann%40example.com/home/", "[redacted]"),
            (
                "Authorization: Bearer at-abc",
                "Authorization: [redacted] [redacted]",
            ),
            ("header Basic dXNlcjpwYXNz", "header Basic [redacted]"),
            ("token=abc next", "[redacted] next"),
            (r#"{"access_token":"at-x","n":1}"#, "[redacted]"),
            (
                r#""refresh_token": "1//x""#,
                r#""refresh_token": [redacted]"#,
            ),
            ("password = hunter2 ok", "password = [redacted] ok"),
            (
                "GET https://h/v3/events?syncToken=s1 failed",
                "GET https://h/v3/events?[redacted] failed",
            ),
            (
                "contacts token rejected; full read",
                "contacts token rejected; full read",
            ),
            ("HTTP 500 Internal\n", "HTTP 500 Internal\n"),
        ] {
            assert_eq!(scrub_text(input), want, "{input}");
        }
    }

    #[test]
    fn events_keep_ids_and_lose_everything_else() {
        let fields = BTreeMap::from([
            ("tenant".to_owned(), Value::from("t1")),
            ("account".to_owned(), Value::from(7)),
            (
                "error".to_owned(),
                Value::from("HTTP 401 for bob@example.com"),
            ),
            ("summary".to_owned(), Value::from("Dentist")),
            ("body".to_owned(), Value::from("BEGIN:VCALENDAR")),
        ]);
        let mut e = Event {
            message: Some("token=t0ps3cret failed".into()),
            user: Some(Default::default()),
            extra: BTreeMap::from([("x".to_owned(), Value::from("secret"))]),
            tags: BTreeMap::from([("cookie".to_owned(), "c".to_owned())]),
            contexts: BTreeMap::from([
                (FIELDS_CONTEXT.to_owned(), Context::Other(fields)),
                ("custom".to_owned(), Context::Other(BTreeMap::new())),
            ]),
            ..Default::default()
        };
        e.breadcrumbs.values.push(Breadcrumb {
            message: Some("ok for eve@example.com".into()),
            data: BTreeMap::from([("password".to_owned(), Value::from("p"))]),
            ..Default::default()
        });
        let e = scrub_event(e);
        let json = serde_json::to_string(&e).unwrap();
        for gone in [
            "t0ps3cret",
            "bob@",
            "eve@",
            "Dentist",
            "VCALENDAR",
            "secret",
            "cookie",
            "custom",
            "\"p\"",
        ] {
            assert!(!json.contains(gone), "{gone} in {json}");
        }
        assert!(e.user.is_none());
        assert_eq!(e.tags.get("tenant").map(String::as_str), Some("t1"));
        assert_eq!(e.tags.get("account").map(String::as_str), Some("7"));
        assert!(json.contains("HTTP 401 for [redacted]"), "{json}");
    }
}
