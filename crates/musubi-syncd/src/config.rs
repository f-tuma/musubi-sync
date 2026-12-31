//! The configuration, read by every command: a file (JSON, `--config`), or
//! without one the environment (`env.rs`).
//!
//! ```json
//! {
//!   "listen": "127.0.0.1:8080",
//!   "data_dir": "/var/lib/musubi",
//!   "public_url": "https://sync.example.com",
//!   "admin_key": "<long random string>",
//!   "signing_key": "<base64 of 32 random bytes>",
//!   "token_key": "<base64 of 32 random bytes>",
//!   "google": { "client_id": "...", "client_secret": "..." },
//!   "dav": { "allow_private": false },
//!   "sync": { "active": { "min": 15, "max": 60 }, "rediscover_every": 21600,
//!             "retention_days": 30 },
//!   "sentry": { "dsn": "https://<key>@<host>/<project>", "environment": "production" }
//! }
//! ```
//!
//! `head -c 32 /dev/urandom | base64` makes a key (also a good `admin_key`,
//! which needs at least 32 characters). The file holds secrets: readable by the
//! service user only; `main` warns otherwise. `Debug` omits the secrets.
//!
//! # Error reporting (`sentry`, optional)
//!
//! Reports to Sentry or a Sentry-compatible backend. Without a DSN it is off:
//! no client, no tracing layer, nothing sent.
//!
//! - `dsn`: the project DSN, a secret. The environment variable `SENTRY_DSN`
//!   overrides it; an empty `SENTRY_DSN` counts as unset.
//! - `environment`: default `SENTRY_ENVIRONMENT`, else `production`
//!   (`development` in debug builds).
//! - `release`: default `musubi-syncd@<version>`.
//!
//! Sent: an event per `error!` log and per panic, with the last `warn!` and
//! `info!` logs as breadcrumbs (all subject to `MUSUBI_LOG`); the tenant,
//! account and provider fields of a log as tags; release, environment, the
//! log's module, file and line, and the panic's location and stack trace.
//!
//! Scrubbed before sending (`report.rs`), with `send_default_pii` off:
//!
//! - dropped: user, request and `extra` data; every log field outside a fixed
//!   list of ids, counts and states (item keys and hrefs, URLs and paths
//!   included); the text of every exception: a panic's message becomes
//!   `panic at <file>:<line>`, an error's source chain keeps only its types;
//! - redacted in what is left as free text (log messages, breadcrumb
//!   messages and `error` fields, which carry provider errors): any word
//!   holding `@` (emails, userinfo), URL query strings, the word after
//!   `Bearer`/`Basic` and values of words naming a token, password, secret,
//!   cookie or authorization. Other words of that text are sent as they are.

use std::fmt;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, de};

/// The whole file.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address the HTTP server binds.
    pub listen: SocketAddr,
    /// Data directory: `control.db`, `tenants/`, `musubi.lock`.
    pub data_dir: PathBuf,
    /// Accept-log directory (docs/plan/phase3.md 3.1); optional, default
    /// `<data_dir>/accept-log`. It may lie on another disk (R13).
    #[serde(default)]
    pub accept_log_dir: Option<PathBuf>,
    /// Tenant outboxes kept open, about 6 file descriptors each; default what
    /// the soft limit of open files (`ulimit -n`) leaves room for, 64 to 1024.
    /// A tenant beyond them works too, its outbox is opened for each write.
    #[serde(default)]
    pub open_outboxes: Option<NonZeroUsize>,
    /// External base URL of this node; the OAuth redirect is
    /// `<public_url>/v1/oauth/google/callback`.
    pub public_url: String,
    /// Instance administrator credential (admin routes only).
    #[serde(deserialize_with = "secret")]
    pub admin_key: String,
    /// Ed25519 seed for short-lived tokens, standard base64 of 32 bytes.
    #[serde(deserialize_with = "secret")]
    pub signing_key: String,
    /// AES-256-GCM key sealing account tokens, standard base64 of 32 bytes.
    #[serde(deserialize_with = "secret")]
    pub token_key: String,
    /// Google OAuth client and endpoints.
    pub google: GoogleSettings,
    /// DAV accounts; optional.
    #[serde(default)]
    pub dav: DavSettings,
    /// Adaptive polling, rediscovery and page size; optional.
    #[serde(default)]
    pub sync: SyncSettings,
    /// Error reporting; optional, off without a DSN.
    #[serde(default)]
    pub sentry: SentrySettings,
}

/// Error reporting to a Sentry-compatible backend (see the module docs).
#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SentrySettings {
    /// Project DSN, a secret; `SENTRY_DSN` overrides it.
    #[serde(default, deserialize_with = "optional_secret")]
    pub dsn: Option<String>,
    /// Environment name; default `SENTRY_ENVIRONMENT`, else Sentry's.
    pub environment: Option<String>,
    /// Release name; default `musubi-syncd@<version>`.
    pub release: Option<String>,
}

/// Adaptive polling bounds per interest level (plan 7.2) and the
/// rediscovery interval, in seconds, the page size asked of providers, and
/// how long deleted items and the change journal are kept.
/// A missing field keeps the engine's default (the plan's numbers).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncSettings {
    /// Bounds while the tenant is active (`POST /v1/interest` lately).
    pub active: Option<Bounds>,
    /// Bounds while the tenant is neither active nor sleeping.
    pub normal: Option<Bounds>,
    /// Bounds of a tenant without interest for 7 days.
    pub sleeping: Option<Bounds>,
    /// Rediscovery of an account's collections.
    pub rediscover_every: Option<f64>,
    /// Seconds after a full read before `POST /v1/reread` begins another;
    /// default 60.
    pub reread_every: Option<f64>,
    /// Items per page of a read (below the provider's own cap).
    pub page_size: Option<NonZeroU32>,
    /// Days deleted items and the change journal are kept, 1 to 3650;
    /// default 30. A client whose `since` is older gets `410` and needs a new
    /// initial sync.
    pub retention_days: Option<u32>,
}

/// Interval right after a change (`min`) and after many quiet reads (`max`).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bounds {
    /// Seconds.
    pub min: f64,
    /// Seconds.
    pub max: f64,
}

impl SyncSettings {
    /// `base` with these settings applied.
    pub(crate) fn engine(
        &self,
        mut base: musubi_engine::Config,
    ) -> Result<musubi_engine::Config, String> {
        let secs = |name: &str, s: f64| interval(&format!("sync.{name}"), s);
        for (name, bounds, slot) in [
            ("active", self.active, &mut base.poll_active),
            ("normal", self.normal, &mut base.poll_normal),
            ("sleeping", self.sleeping, &mut base.poll_sleeping),
        ] {
            if let Some(b) = bounds {
                let (min, max) = (secs(name, b.min)?, secs(name, b.max)?);
                if min > max {
                    return Err(format!("sync.{name}: min is above max"));
                }
                *slot = musubi_engine::PollBounds { min, max };
            }
        }
        if let Some(s) = self.rediscover_every {
            base.rediscover_every = secs("rediscover_every", s)?;
        }
        if let Some(s) = self.reread_every {
            base.reread_every = secs("reread_every", s)?;
        }
        if let Some(d) = self.retention_days {
            base.retention = retention("sync.retention_days", d)?;
        }
        base.page_size = self.page_size.or(base.page_size);
        Ok(base)
    }
}

/// DAV accounts (`POST /v1/accounts/dav`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DavSettings {
    /// Lets DAV accounts reach private addresses and `http` on loopback (a
    /// server on the LAN, tests with Radicale). Off: only public addresses
    /// over `https`.
    #[serde(default)]
    pub allow_private: bool,
    /// Test-only: points profile `icloud` at a fake server (the fake DAV in
    /// `icloud` mode) instead of Apple's fixed entries. Everything else of
    /// the profile stays. Needs `allow_private`; never read from the API.
    #[serde(default)]
    pub icloud_test_entries: Option<IcloudTestEntries>,
}

/// `dav.icloud_test_entries`: the URLs `DavSetup::icloud()` would hold.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IcloudTestEntries {
    /// In place of `https://caldav.icloud.com/`.
    pub caldav: String,
    /// In place of `https://contacts.icloud.com/`.
    pub carddav: String,
    /// The fake's partition hosts, in place of iCloud's host pattern.
    #[serde(default)]
    pub allow_origins: Vec<String>,
}

/// Google OAuth client. Endpoints default to Google's production ones.
///
/// Deployment: enable Google Calendar API, Tasks API and People API in the
/// client's Cloud project. A disabled Tasks or People API leaves that kind
/// unauthorised, not an error.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoogleSettings {
    /// OAuth client id.
    pub client_id: String,
    /// OAuth client secret.
    #[serde(deserialize_with = "secret")]
    pub client_secret: String,
    /// Consent page.
    #[serde(default = "default_auth_url")]
    pub auth_url: String,
    /// Token endpoint.
    #[serde(default = "default_token_url")]
    pub token_url: String,
    /// Revocation endpoint (`DELETE /v1/accounts/{id}?revoke=true`).
    #[serde(default = "default_revoke_url")]
    pub revoke_url: String,
    /// Calendar API root.
    #[serde(default = "default_api_base")]
    pub api_base: String,
    /// Tasks API root.
    #[serde(default = "default_tasks_api_base")]
    pub tasks_api_base: String,
    /// People API root.
    #[serde(default = "default_people_api_base")]
    pub people_api_base: String,
    /// Requests per minute per account (Google's documented 600). 0 turns
    /// pacing off: only for benchmarks against a fake (K10 Z7).
    #[serde(default = "default_requests_per_minute")]
    pub requests_per_minute: u32,
}

pub(crate) fn default_auth_url() -> String {
    "https://accounts.google.com/o/oauth2/v2/auth".into()
}
pub(crate) fn default_token_url() -> String {
    "https://oauth2.googleapis.com/token".into()
}
pub(crate) fn default_revoke_url() -> String {
    "https://oauth2.googleapis.com/revoke".into()
}
pub(crate) fn default_api_base() -> String {
    "https://www.googleapis.com/calendar/v3".into()
}
pub(crate) fn default_tasks_api_base() -> String {
    "https://tasks.googleapis.com/tasks/v1".into()
}
pub(crate) fn default_people_api_base() -> String {
    "https://people.googleapis.com/v1".into()
}
pub(crate) fn default_requests_per_minute() -> u32 {
    600
}

const REDACTED: &str = "[redacted]";

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("data_dir", &self.data_dir)
            .field("open_outboxes", &self.open_outboxes)
            .field("public_url", &self.public_url)
            .field("admin_key", &REDACTED)
            .field("signing_key", &REDACTED)
            .field("token_key", &REDACTED)
            .field("google", &self.google)
            .field("dav", &self.dav)
            .field("sync", &self.sync)
            .field("sentry", &self.sentry)
            .finish()
    }
}

impl fmt::Debug for SentrySettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SentrySettings")
            .field("dsn", &self.dsn.as_ref().map(|_| REDACTED))
            .field("environment", &self.environment)
            .field("release", &self.release)
            .finish()
    }
}

impl fmt::Debug for GoogleSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleSettings")
            .field("client_id", &self.client_id)
            .field("client_secret", &REDACTED)
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("revoke_url", &self.revoke_url)
            .field("api_base", &self.api_base)
            .field("tasks_api_base", &self.tasks_api_base)
            .field("people_api_base", &self.people_api_base)
            .field("requests_per_minute", &self.requests_per_minute)
            .finish()
    }
}

impl Config {
    /// The accept-log directory: `accept_log_dir` or `<data_dir>/accept-log`.
    pub fn accept_log_dir(&self) -> PathBuf {
        self.accept_log_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("accept-log"))
    }

    /// Reads and parses `path`.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read(path).map_err(|e| {
            let env = match e.kind() {
                ErrorKind::NotFound => "; without --config the settings come from the environment",
                _ => "",
            };
            format!("{}: {e}{env}", path.display())
        })?;
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Warns when the file at `path` is readable by group or others. Separate
    /// from `load`: logging starts only once the configuration is read.
    pub fn warn_if_shared(path: &Path) {
        if shared(path) {
            tracing::warn!(
                path = %path.display(),
                "the configuration holds secrets but is readable by group or others; chmod 600 it"
            );
        }
    }

    /// Rejects values that would weaken the node.
    pub(crate) fn check(&self) -> Result<(), String> {
        strong("admin_key", &self.admin_key)?;
        if self.dav.icloud_test_entries.is_some() && !self.dav.allow_private {
            return Err(
                "dav.icloud_test_entries is test-only and needs dav.allow_private = true".into(),
            );
        }
        Ok(())
    }
}

/// Whether group or others may use the file at `path`.
#[cfg(unix)]
pub(crate) fn shared(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0)
}

/// Not known here.
#[cfg(not(unix))]
pub(crate) fn shared(_: &Path) -> bool {
    false
}

/// A secret in the file. The error for another type does not quote the value,
/// as serde's own does.
fn secret<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    optional_secret(d)?.ok_or_else(|| de::Error::custom(NOT_A_STRING))
}

/// As [`secret`]; `null` is a secret not given.
fn optional_secret<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Ok(Some(s)),
        serde_json::Value::Null => Ok(None),
        _ => Err(de::Error::custom(NOT_A_STRING)),
    }
}

const NOT_A_STRING: &str = "a secret must be a string";

/// An interval of the engine, from seconds.
pub(crate) fn interval(name: &str, s: f64) -> Result<Duration, String> {
    // 30 days keeps `Duration::from_secs_f64` and `now + interval` far from overflow.
    const MAX_SECS: f64 = 30.0 * 24.0 * 3600.0;
    (s > 0.0 && s <= MAX_SECS)
        .then(|| Duration::from_secs_f64(s))
        .ok_or_else(|| format!("{name} must be seconds above 0, at most 30 days"))
}

/// How long deleted items and the journal are kept, from days.
pub(crate) fn retention(name: &str, days: u32) -> Result<Duration, String> {
    (1..=3650)
        .contains(&days)
        .then(|| Duration::from_secs(u64::from(days) * 86_400))
        .ok_or_else(|| format!("{name} must be 1 to 3650 days"))
}

/// Refuses an admin key that can be guessed or taken for another credential.
pub(crate) fn strong(name: &str, key: &str) -> Result<(), String> {
    if key.chars().count() < 32 {
        return Err(format!("{name} must have at least 32 characters"));
    }
    // Such a key would be taken for a tenant key or a token.
    if key.starts_with("mk_") || key.starts_with("mt1.") {
        return Err(format!("{name} must not start with mk_ or mt1."));
    }
    Ok(())
}

/// Decodes a 32-byte key given as standard base64.
pub(crate) fn key32(name: &str, v: &str) -> Result<[u8; 32], String> {
    STANDARD
        .decode(v.trim())
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| format!("{name} must be standard base64 of exactly 32 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_admin_keys_and_secrets_in_debug_are_refused() {
        let c = |admin: &str| Config {
            listen: "127.0.0.1:1".parse().unwrap(),
            data_dir: "/d".into(),
            accept_log_dir: None,
            open_outboxes: None,
            public_url: "http://x/".into(),
            admin_key: admin.into(),
            signing_key: "signing-secret".into(),
            token_key: "token-secret".into(),
            google: GoogleSettings {
                client_id: "id".into(),
                client_secret: "client-secret".into(),
                auth_url: default_auth_url(),
                token_url: default_token_url(),
                revoke_url: default_revoke_url(),
                api_base: default_api_base(),
                tasks_api_base: default_tasks_api_base(),
                people_api_base: default_people_api_base(),
                requests_per_minute: default_requests_per_minute(),
            },
            dav: DavSettings::default(),
            sync: SyncSettings::default(),
            sentry: SentrySettings {
                dsn: Some("https://dsn-secret@o1.example/2".into()),
                ..SentrySettings::default()
            },
        };
        let long = "a".repeat(32);
        assert!(c(&long).check().is_ok());
        assert!(c(&long[1..]).check().is_err(), "31 characters");
        assert!(c(&format!("mk_{long}")).check().is_err());
        assert!(c(&format!("mt1.{long}")).check().is_err());
        let mut fake_icloud = c(&long);
        fake_icloud.dav.icloud_test_entries = Some(IcloudTestEntries {
            caldav: "http://127.0.0.1:1/".into(),
            carddav: "http://127.0.0.1:2/".into(),
            allow_origins: Vec::new(),
        });
        let e = fake_icloud.check().unwrap_err();
        assert!(e.contains("dav.allow_private"), "{e}");
        fake_icloud.dav.allow_private = true;
        assert!(fake_icloud.check().is_ok());
        let debug = format!("{:?}", c(&long));
        for secret in [
            long.as_str(),
            "signing-secret",
            "token-secret",
            "client-secret",
            "dsn-secret",
        ] {
            assert!(!debug.contains(secret), "{debug}");
        }
    }

    #[test]
    fn a_secret_of_another_type_is_not_quoted() {
        let google = |secret: &str| {
            let text = format!(r#"{{"client_id":"id","client_secret":{secret}}}"#);
            serde_json::from_str::<GoogleSettings>(&text)
        };
        assert_eq!(google(r#""s""#).expect("a string").client_secret, "s");
        let e = google("90210").expect_err("a number").to_string();
        assert!(
            e.contains("must be a string") && !e.contains("90210"),
            "{e}"
        );
        let e = serde_json::from_str::<SentrySettings>(r#"{"dsn":["https://key@h/1"]}"#);
        let e = e.map(|_| ()).expect_err("a list").to_string();
        assert!(e.contains("must be a string") && !e.contains("key"), "{e}");
        let off = serde_json::from_str::<SentrySettings>(r#"{"dsn":null}"#);
        assert!(off.expect("null").dsn.is_none());
    }

    #[test]
    fn sentry_section_is_optional_and_parsed() {
        let base = serde_json::json!({
            "listen": "127.0.0.1:1", "data_dir": "/d", "public_url": "http://x/",
            "admin_key": "a", "signing_key": "s", "token_key": "t",
            "google": { "client_id": "id", "client_secret": "cs" }
        });
        let parse = |sentry: Option<serde_json::Value>| {
            let mut v = base.clone();
            if let Some(s) = sentry {
                v["sentry"] = s;
            }
            serde_json::from_value::<Config>(v).map(|c| c.sentry)
        };
        let off = parse(None).expect("without the section");
        assert!(off.dsn.is_none() && off.environment.is_none() && off.release.is_none());
        let on = parse(Some(serde_json::json!({
            "dsn": "https://k@h/1", "environment": "staging",
            "release": "r1"
        })))
        .expect("with the section");
        assert_eq!(on.dsn.as_deref(), Some("https://k@h/1"));
        assert_eq!(on.environment.as_deref(), Some("staging"));
        assert_eq!(on.release.as_deref(), Some("r1"));
        let debug = format!("{on:?}");
        assert!(
            !debug.contains("https://k@h/1") && debug.contains("staging"),
            "{debug}"
        );
        assert!(
            parse(Some(serde_json::json!({ "dns": "x" }))).is_err(),
            "typo refused"
        );
    }

    #[test]
    fn sync_settings_override_only_what_it_names_and_rejects_bad_bounds() {
        let p = |v: serde_json::Value| -> SyncSettings { serde_json::from_value(v).unwrap() };
        let base = musubi_engine::Config::default();
        let c = p(serde_json::json!({ "active": { "min": 0.5, "max": 2 }, "rediscover_every": 3, "page_size": 20 }))
            .engine(base.clone())
            .expect("valid");
        assert_eq!(c.poll_active.min, Duration::from_millis(500));
        assert_eq!(c.poll_active.max, Duration::from_secs(2));
        assert_eq!(c.rediscover_every, Duration::from_secs(3));
        assert_eq!(c.page_size, NonZeroU32::new(20));
        assert_eq!(c.poll_normal, base.poll_normal);
        assert_eq!(c.retention, Duration::from_secs(30 * 86_400), "default");
        for days in [1, 3650] {
            let kept = p(serde_json::json!({ "retention_days": days })).engine(base.clone());
            let want = Duration::from_secs(days * 86_400);
            assert_eq!(kept.expect("valid").retention, want);
        }
        for bad in ["-1", "1.5", "\"30\""] {
            let v = format!(r#"{{"retention_days":{bad}}}"#);
            assert!(serde_json::from_str::<SyncSettings>(&v).is_err(), "{bad}");
        }
        let month = p(serde_json::json!({ "sleeping": { "min": 1, "max": 2_592_000 } }));
        assert!(month.engine(base.clone()).is_ok(), "30 days is allowed");
        for bad in [
            serde_json::json!({ "normal": { "min": 10, "max": 5 } }),
            serde_json::json!({ "sleeping": { "min": 0, "max": 5 } }),
            serde_json::json!({ "rediscover_every": -1 }),
            serde_json::json!({ "active": { "min": 1, "max": 1e300 } }),
            serde_json::json!({ "sleeping": { "min": 1, "max": 2_592_001 } }),
            serde_json::json!({ "rediscover_every": 1e20 }),
            serde_json::json!({ "retention_days": 0 }),
            serde_json::json!({ "retention_days": 3651 }),
        ] {
            assert!(p(bad.clone()).engine(base.clone()).is_err(), "{bad}");
        }
    }
}
