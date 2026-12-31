//! The configuration from environment variables: what a command without
//! `--config` reads. With `--config` only the file counts, and a variable of
//! this module that is set anyway is named in a warning ([`unused`]).
//!
//! A setting of the file is the variable `MUSUBI_` + its dotted name in
//! capitals with `_`: `google.client_id` is `MUSUBI_GOOGLE_CLIENT_ID`. The
//! exceptions are `SENTRY_DSN`, `SENTRY_ENVIRONMENT` and `SENTRY_RELEASE`,
//! Sentry's own names, and `dav.icloud_test_entries`, which is for tests and
//! only in the file.
//!
//! - An empty variable counts as unset.
//! - A secret is given as `X` or as `X_FILE`, the path of a file holding it
//!   (one line; the line end is not part of it). Both at once are refused.
//! - Every problem is found in one run, one line each, naming the variable.
//!   No message repeats a value, a path included: a secret in the wrong
//!   variable must not reach a log.
//! - An unknown `MUSUBI_` variable is refused, like an unknown field of the file.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;

use reqwest::Url;
use tracing_subscriber::filter::LevelFilter;

use crate::config::{
    self, Bounds, Config, DavSettings, GoogleSettings, SentrySettings, SyncSettings,
};

const PREFIX: &str = "MUSUBI_";

/// Read with a configuration file too: `main.rs`, `report.rs`.
const ALWAYS: [&str; 3] = ["MUSUBI_LOG", "SENTRY_DSN", "SENTRY_ENVIRONMENT"];

/// The configuration the environment of this process holds; an error names
/// every setting that is missing or wrong.
pub fn load() -> Result<Config, String> {
    from(std::env::vars_os())
}

/// The variables of [`load`] that are set although a file is used, so nothing
/// reads them.
pub fn unused() -> Vec<String> {
    let mut r = Reader::default();
    // Without a variable only the names it asks for matter.
    let _ = settings(&mut r);
    let names = r.asked.into_iter();
    names
        .filter(|n| !ALWAYS.contains(&n.as_str()))
        .filter(|n| std::env::var_os(n).is_some_and(|v| !v.is_empty()))
        .collect()
}

/// Warns about each file of a secret that group or others may read, by the
/// variable that names it. Separate from [`load`], as
/// [`Config::warn_if_shared`] is.
pub fn warn_if_shared() {
    let mut r = Reader::default();
    let _ = settings(&mut r);
    for name in r.asked.iter().filter(|n| n.ends_with("_FILE")) {
        if std::env::var_os(name).is_some_and(|p| config::shared(p.as_ref())) {
            tracing::warn!(
                "{name}: the file it names holds a secret but is readable by group or others; \
                 chmod 600 it"
            );
        }
    }
}

fn from(vars: impl Iterator<Item = (OsString, OsString)>) -> Result<Config, String> {
    let mut r = Reader {
        vars: vars
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v)))
            .filter(|(_, v)| !v.is_empty())
            .collect(),
        ..Reader::default()
    };
    let config = settings(&mut r);
    for name in r.vars.keys() {
        if name.starts_with(PREFIX) && !r.asked.contains(name) {
            r.problems
                .push(format!("{name} is not a setting of this node"));
        }
    }
    match (config, r.problems.as_slice()) {
        (Ok(c), []) => Ok(c),
        (_, problems) => Err(format!(
            "the settings in the environment are missing or wrong:\n  {}",
            problems.join("\n  ")
        )),
    }
}

/// A setting whose problem is in [`Reader::problems`].
struct Noted;

type Read<T> = Result<T, Noted>;

/// Asks for every setting before it fails, so that `r` has every problem.
fn settings(r: &mut Reader) -> Read<Config> {
    let listen = r.required("MUSUBI_LISTEN", address);
    let data_dir = r.required("MUSUBI_DATA_DIR", path);
    let accept_log_dir = r.optional("MUSUBI_ACCEPT_LOG_DIR", path);
    let open_outboxes = r.optional("MUSUBI_OPEN_OUTBOXES", |n, v| {
        parsed(n, v, "a whole number above 0")
    });
    let public_url = r.required("MUSUBI_PUBLIC_URL", web);
    let admin_key = r.required_secret("MUSUBI_ADMIN_KEY", |n, v| {
        config::strong(n, v).map(|()| v.to_owned())
    });
    let signing_key = r.required_secret("MUSUBI_SIGNING_KEY", key);
    let token_key = r.required_secret("MUSUBI_TOKEN_KEY", key);
    let google = google(r);
    let allow_private = r.optional("MUSUBI_DAV_ALLOW_PRIVATE", |n, v| {
        parsed(n, v, "true or false")
    });
    let sync = sync(r);
    let sentry = sentry(r);
    // `main.rs` reads it itself, and takes `info` for a level it does not know.
    let log = r.optional("MUSUBI_LOG", |n, v| {
        parsed::<LevelFilter>(n, v, "one of off, error, warn, info, debug and trace")
    });
    log?;
    Ok(Config {
        listen: listen?,
        data_dir: data_dir?,
        accept_log_dir: accept_log_dir?,
        open_outboxes: open_outboxes?,
        public_url: public_url?,
        admin_key: admin_key?,
        signing_key: signing_key?,
        token_key: token_key?,
        google: google?,
        dav: DavSettings {
            allow_private: allow_private?.unwrap_or_default(),
            icloud_test_entries: None,
        },
        sync: sync?,
        sentry: sentry?,
    })
}

fn google(r: &mut Reader) -> Read<GoogleSettings> {
    let client_id = r.required("MUSUBI_GOOGLE_CLIENT_ID", text);
    let client_secret = r.required_secret("MUSUBI_GOOGLE_CLIENT_SECRET", text);
    let auth_url = r.optional("MUSUBI_GOOGLE_AUTH_URL", web);
    let token_url = r.optional("MUSUBI_GOOGLE_TOKEN_URL", web);
    let revoke_url = r.optional("MUSUBI_GOOGLE_REVOKE_URL", web);
    let api_base = r.optional("MUSUBI_GOOGLE_API_BASE", web);
    let tasks_api_base = r.optional("MUSUBI_GOOGLE_TASKS_API_BASE", web);
    let people_api_base = r.optional("MUSUBI_GOOGLE_PEOPLE_API_BASE", web);
    let requests_per_minute = r.optional("MUSUBI_GOOGLE_REQUESTS_PER_MINUTE", |n, v| {
        parsed(n, v, "a whole number")
    });
    Ok(GoogleSettings {
        client_id: client_id?,
        client_secret: client_secret?,
        auth_url: auth_url?.unwrap_or_else(config::default_auth_url),
        token_url: token_url?.unwrap_or_else(config::default_token_url),
        revoke_url: revoke_url?.unwrap_or_else(config::default_revoke_url),
        api_base: api_base?.unwrap_or_else(config::default_api_base),
        tasks_api_base: tasks_api_base?.unwrap_or_else(config::default_tasks_api_base),
        people_api_base: people_api_base?.unwrap_or_else(config::default_people_api_base),
        requests_per_minute: requests_per_minute?
            .unwrap_or_else(config::default_requests_per_minute),
    })
}

fn sync(r: &mut Reader) -> Read<SyncSettings> {
    let active = bounds(r, "MUSUBI_SYNC_ACTIVE_MIN", "MUSUBI_SYNC_ACTIVE_MAX");
    let normal = bounds(r, "MUSUBI_SYNC_NORMAL_MIN", "MUSUBI_SYNC_NORMAL_MAX");
    let sleeping = bounds(r, "MUSUBI_SYNC_SLEEPING_MIN", "MUSUBI_SYNC_SLEEPING_MAX");
    let rediscover_every = r.optional("MUSUBI_SYNC_REDISCOVER_EVERY", seconds);
    let reread_every = r.optional("MUSUBI_SYNC_REREAD_EVERY", seconds);
    let page_size = r.optional("MUSUBI_SYNC_PAGE_SIZE", |n, v| {
        parsed(n, v, "a whole number above 0")
    });
    let retention_days = r.optional("MUSUBI_SYNC_RETENTION_DAYS", |n, v| {
        let days = parsed(n, v, "a whole number of days")?;
        config::retention(n, days).map(|_| days)
    });
    Ok(SyncSettings {
        active: active?,
        normal: normal?,
        sleeping: sleeping?,
        rediscover_every: rediscover_every?,
        reread_every: reread_every?,
        page_size: page_size?,
        retention_days: retention_days?,
    })
}

fn sentry(r: &mut Reader) -> Read<SentrySettings> {
    let dsn = r.secret("SENTRY_DSN", |n, v| {
        // The parse error does not repeat the DSN (`report.rs`).
        let dsn = v.parse::<sentry::types::Dsn>();
        dsn.map_err(|e| format!("{n}: invalid DSN: {e}"))?;
        Ok(v.to_owned())
    });
    let environment = r.optional("SENTRY_ENVIRONMENT", text);
    let release = r.optional("SENTRY_RELEASE", text);
    Ok(SentrySettings {
        dsn: dsn?,
        environment: environment?,
        release: release?,
    })
}

/// Both ends of a polling interval, or neither.
fn bounds(r: &mut Reader, min: &str, max: &str) -> Read<Option<Bounds>> {
    let (low, high) = (r.optional(min, seconds), r.optional(max, seconds));
    match (low?, high?) {
        (None, None) => Ok(None),
        (Some(low), Some(high)) if low <= high => Ok(Some(Bounds {
            min: low,
            max: high,
        })),
        (Some(_), Some(_)) => r.note(format!("{min} is above {max}")),
        (Some(_), None) => r.note(format!("{max} is not set, but {min} is")),
        (None, Some(_)) => r.note(format!("{min} is not set, but {max} is")),
    }
}

/// The variables, what was asked of them and what was wrong.
#[derive(Default)]
struct Reader {
    /// Without the empty ones.
    vars: BTreeMap<String, OsString>,
    asked: BTreeSet<String>,
    problems: Vec<String>,
}

impl Reader {
    fn note<T>(&mut self, problem: String) -> Read<T> {
        self.problems.push(problem);
        Err(Noted)
    }

    fn get(&mut self, name: &str) -> Read<Option<String>> {
        self.asked.insert(name.to_owned());
        match self.vars.get(name).cloned().map(OsString::into_string) {
            None => Ok(None),
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(_)) => self.note(format!("{name} is not valid UTF-8")),
        }
    }

    /// `parse` gets the name for its message, which must not hold the value.
    fn optional<T>(
        &mut self,
        name: &str,
        parse: impl FnOnce(&str, &str) -> Result<T, String>,
    ) -> Read<Option<T>> {
        match self.get(name)? {
            None => Ok(None),
            Some(v) => parse(name, &v).map(Some).or_else(|e| self.note(e)),
        }
    }

    fn required<T>(
        &mut self,
        name: &str,
        parse: impl FnOnce(&str, &str) -> Result<T, String>,
    ) -> Read<T> {
        match self.optional(name, parse)? {
            Some(v) => Ok(v),
            None => self.note(format!("{name} is not set")),
        }
    }

    /// `name`, or the content of the file `<name>_FILE` names.
    fn secret<T>(
        &mut self,
        name: &str,
        parse: impl FnOnce(&str, &str) -> Result<T, String>,
    ) -> Read<Option<T>> {
        let by_file = format!("{name}_FILE");
        let (direct, file) = (self.get(name), self.get(&by_file));
        let (name, v) = match (direct?, file?) {
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => {
                return self.note(format!("{name} and {by_file} are both set; keep one"));
            }
            (Some(v), None) => (name, v),
            (None, Some(path)) => match std::fs::read_to_string(path) {
                Err(e) => return self.note(format!("{by_file}: the file it names: {e}")),
                Ok(v) => match v.trim_end_matches(['\r', '\n']) {
                    "" => return self.note(format!("{by_file}: the file it names is empty")),
                    v => (by_file.as_str(), v.to_owned()),
                },
            },
        };
        parse(name, &v).map(Some).or_else(|e| self.note(e))
    }

    fn required_secret<T>(
        &mut self,
        name: &str,
        parse: impl FnOnce(&str, &str) -> Result<T, String>,
    ) -> Read<T> {
        match self.secret(name, parse)? {
            Some(v) => Ok(v),
            None => self.note(format!("{name} is not set, nor is {name}_FILE")),
        }
    }
}

fn text(_: &str, v: &str) -> Result<String, String> {
    Ok(v.to_owned())
}

fn path(_: &str, v: &str) -> Result<PathBuf, String> {
    Ok(v.into())
}

fn parsed<T: FromStr>(name: &str, v: &str, what: &str) -> Result<T, String> {
    v.parse().map_err(|_| format!("{name} must be {what}"))
}

fn address(name: &str, v: &str) -> Result<SocketAddr, String> {
    parsed(name, v, "an address and a port, such as 0.0.0.0:8080")
}

fn web(name: &str, v: &str) -> Result<String, String> {
    match Url::parse(v) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => Ok(v.to_owned()),
        _ => Err(format!("{name} must be an http or https URL")),
    }
}

fn key(name: &str, v: &str) -> Result<String, String> {
    config::key32(name, v).map(|_| v.to_owned())
}

fn seconds(name: &str, v: &str) -> Result<f64, String> {
    let s = parsed(name, v, "a number of seconds")?;
    config::interval(name, s).map(|_| s)
}

#[cfg(test)]
#[path = "env_tests.rs"]
mod tests;
