//! Error reporting end to end over the test transport: the client options and
//! tracing layer `main` installs turn one `error!` into one scrubbed event.

use musubi_syncd::config::SentrySettings;
use tracing_subscriber::layer::SubscriberExt as _;

#[test]
fn an_error_log_becomes_one_scrubbed_event_with_breadcrumbs() {
    let settings = SentrySettings::default();
    let options = musubi_syncd::report::options(&settings, "http://key@127.0.0.1:9/1").unwrap();
    let events = sentry::test::with_captured_events_options(
        || {
            let logs = tracing_subscriber::registry().with(musubi_syncd::report::layer());
            tracing::subscriber::with_default(logs, || {
                tracing::debug!("not sent");
                tracing::info!(collection = 3, "sync started");
                tracing::warn!(account = 9, body = "BEGIN:VEVENT", "retrying");
                tracing::error!(
                    tenant = "t-1",
                    account = 9,
                    error =
                        "refresh failed: Authorization: Bearer planted-secret for ann@example.com",
                    "replaying accepted mutations"
                );
            });
        },
        options,
    );
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    let json = serde_json::to_string(e).unwrap();
    for gone in [
        "planted-secret",
        "ann@example.com",
        "BEGIN:VEVENT",
        "not sent",
    ] {
        assert!(!json.contains(gone), "{gone} in {json}");
    }
    assert_eq!(e.message.as_deref(), Some("replaying accepted mutations"));
    assert_eq!(e.tags.get("tenant").map(String::as_str), Some("t-1"));
    assert_eq!(e.tags.get("account").map(String::as_str), Some("9"));
    assert_eq!(e.release.as_deref(), Some("musubi-syncd@0.0.0"));
    let crumbs: Vec<_> = e
        .breadcrumbs
        .iter()
        .filter_map(|b| b.message.as_deref())
        .collect();
    assert_eq!(crumbs, ["sync started", "retrying"]);
}

#[test]
fn a_panic_is_reported_with_its_location_but_without_its_message() {
    let options =
        musubi_syncd::report::options(&SentrySettings::default(), "http://key@127.0.0.1:9/1")
            .unwrap();
    let events = sentry::test::with_captured_events_options(
        || {
            let item = "BEGIN:VEVENT\nSUMMARY:Dentist with Ann\nEND:VEVENT";
            let r = std::panic::catch_unwind(|| {
                panic!("byte index 7 is not a char boundary in `{item}`");
            });
            assert!(r.is_err());
        },
        options,
    );
    assert_eq!(events.len(), 1, "{events:?}");
    let json = serde_json::to_string(&events[0]).unwrap();
    for gone in ["Dentist", "VEVENT", "char boundary"] {
        assert!(!json.contains(gone), "{gone} in {json}");
    }
    let x = &events[0].exception.values[0];
    let at = x.value.as_deref().unwrap_or_default();
    assert!(
        at.starts_with("panic at ") && at.contains("tests/report.rs:"),
        "{at}"
    );
    assert!(x.stacktrace.is_some(), "stack trace kept");
}

#[test]
fn bad_settings_are_refused_without_echoing_the_dsn() {
    let e = musubi_syncd::report::options(&SentrySettings::default(), "not-a-dsn-key")
        .expect_err("invalid DSN refused");
    assert!(
        e.starts_with("invalid DSN") && !e.contains("not-a-dsn-key"),
        "{e}"
    );
}
