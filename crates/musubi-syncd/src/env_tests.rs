use super::*;

const SEED: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
const ADMIN: &str = "an-admin-key-of-at-least-32-characters";

/// What a node cannot start without.
const REQUIRED: [(&str, &str); 8] = [
    ("MUSUBI_LISTEN", "0.0.0.0:8080"),
    ("MUSUBI_DATA_DIR", "/data"),
    ("MUSUBI_PUBLIC_URL", "https://sync.example.com"),
    ("MUSUBI_ADMIN_KEY", ADMIN),
    ("MUSUBI_SIGNING_KEY", SEED),
    ("MUSUBI_TOKEN_KEY", SEED),
    ("MUSUBI_GOOGLE_CLIENT_ID", "id"),
    ("MUSUBI_GOOGLE_CLIENT_SECRET", "client-secret"),
];

/// [`REQUIRED`] with `more` over it.
fn with(more: &[(&str, &str)]) -> Result<Config, String> {
    let vars: BTreeMap<_, _> = REQUIRED.iter().chain(more).copied().collect();
    from(vars.into_iter().map(|(k, v)| (k.into(), v.into())))
}

/// The problems of `more` over [`REQUIRED`], without the heading.
fn problems(more: &[(&str, &str)]) -> Vec<String> {
    let e = with(more).expect_err("refused");
    e.lines().skip(1).map(|l| l.trim().to_owned()).collect()
}

#[test]
fn the_required_settings_alone_equal_the_same_file() {
    let file = serde_json::json!({
        "listen": "0.0.0.0:8080",
        "data_dir": "/data",
        "public_url": "https://sync.example.com",
        "admin_key": ADMIN,
        "signing_key": SEED,
        "token_key": SEED,
        "google": { "client_id": "id", "client_secret": "client-secret" },
    });
    let file: Config = serde_json::from_value(file).expect("file");
    let env = with(&[]).expect("environment");
    assert_eq!(format!("{env:?}"), format!("{file:?}"));
    assert_eq!(env.accept_log_dir, file.accept_log_dir);
}

#[test]
fn every_setting_lands_in_its_field() {
    let c = with(&[
        ("MUSUBI_SIGNING_KEY", SEED),
        (
            "MUSUBI_TOKEN_KEY",
            "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=",
        ),
        ("MUSUBI_ACCEPT_LOG_DIR", "/log"),
        ("MUSUBI_OPEN_OUTBOXES", "7"),
        ("MUSUBI_GOOGLE_AUTH_URL", "https://g.example/auth"),
        ("MUSUBI_GOOGLE_TOKEN_URL", "https://g.example/token"),
        ("MUSUBI_GOOGLE_REVOKE_URL", "https://g.example/revoke"),
        ("MUSUBI_GOOGLE_API_BASE", "https://g.example/api"),
        ("MUSUBI_GOOGLE_TASKS_API_BASE", "https://g.example/tasks"),
        ("MUSUBI_GOOGLE_PEOPLE_API_BASE", "https://g.example/people"),
        ("MUSUBI_GOOGLE_REQUESTS_PER_MINUTE", "8"),
        ("MUSUBI_DAV_ALLOW_PRIVATE", "true"),
        ("MUSUBI_SYNC_ACTIVE_MIN", "1"),
        ("MUSUBI_SYNC_ACTIVE_MAX", "2.5"),
        ("MUSUBI_SYNC_NORMAL_MIN", "3"),
        ("MUSUBI_SYNC_NORMAL_MAX", "4"),
        ("MUSUBI_SYNC_SLEEPING_MIN", "5"),
        ("MUSUBI_SYNC_SLEEPING_MAX", "6"),
        ("MUSUBI_SYNC_REDISCOVER_EVERY", "9"),
        ("MUSUBI_SYNC_REREAD_EVERY", "10"),
        ("MUSUBI_SYNC_PAGE_SIZE", "11"),
        ("MUSUBI_SYNC_RETENTION_DAYS", "12"),
        ("MUSUBI_LOG", "debug"),
        ("SENTRY_DSN", "https://key@o1.example/2"),
        ("SENTRY_ENVIRONMENT", "staging"),
        ("SENTRY_RELEASE", "r1"),
    ]);
    let c = c.expect("environment");
    let file = serde_json::json!({
        "listen": "0.0.0.0:8080",
        "data_dir": "/data",
        "accept_log_dir": "/log",
        "open_outboxes": 7,
        "public_url": "https://sync.example.com",
        "admin_key": ADMIN,
        "signing_key": SEED,
        "token_key": "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=",
        "google": {
            "client_id": "id",
            "client_secret": "client-secret",
            "auth_url": "https://g.example/auth",
            "token_url": "https://g.example/token",
            "revoke_url": "https://g.example/revoke",
            "api_base": "https://g.example/api",
            "tasks_api_base": "https://g.example/tasks",
            "people_api_base": "https://g.example/people",
            "requests_per_minute": 8,
        },
        "dav": { "allow_private": true },
        "sync": {
            "active": { "min": 1, "max": 2.5 },
            "normal": { "min": 3, "max": 4 },
            "sleeping": { "min": 5, "max": 6 },
            "rediscover_every": 9,
            "reread_every": 10,
            "page_size": 11,
            "retention_days": 12,
        },
        "sentry": {
            "dsn": "https://key@o1.example/2", "environment": "staging", "release": "r1",
        },
    });
    let file: Config = serde_json::from_value(file).expect("file");
    assert_eq!(format!("{c:?}"), format!("{file:?}"));
    // `Debug` leaves these out.
    let hidden = |c: Config| {
        let secrets = [c.admin_key, c.signing_key, c.token_key];
        (
            secrets,
            c.google.client_secret,
            c.sentry.dsn,
            c.accept_log_dir,
        )
    };
    assert_eq!(hidden(c), hidden(file));
}

#[test]
fn an_empty_environment_names_every_missing_setting_once() {
    let e = from(std::iter::empty()).expect_err("refused");
    let lines: Vec<&str> = e.lines().skip(1).map(str::trim).collect();
    assert_eq!(
        lines,
        [
            "MUSUBI_LISTEN is not set",
            "MUSUBI_DATA_DIR is not set",
            "MUSUBI_PUBLIC_URL is not set",
            "MUSUBI_ADMIN_KEY is not set, nor is MUSUBI_ADMIN_KEY_FILE",
            "MUSUBI_SIGNING_KEY is not set, nor is MUSUBI_SIGNING_KEY_FILE",
            "MUSUBI_TOKEN_KEY is not set, nor is MUSUBI_TOKEN_KEY_FILE",
            "MUSUBI_GOOGLE_CLIENT_ID is not set",
            "MUSUBI_GOOGLE_CLIENT_SECRET is not set, nor is MUSUBI_GOOGLE_CLIENT_SECRET_FILE",
        ]
    );
}

/// Every variable holds the same wrong value, as if a secret had been put in
/// the wrong one: each that can be wrong is named once, the value never.
#[test]
fn a_wrong_value_is_named_once_and_never_repeated() {
    let mut names = Reader::default();
    let _ = settings(&mut names);
    let anything = [
        "MUSUBI_DATA_DIR",
        "MUSUBI_ACCEPT_LOG_DIR",
        "MUSUBI_GOOGLE_CLIENT_ID",
        "MUSUBI_GOOGLE_CLIENT_SECRET",
        "SENTRY_ENVIRONMENT",
        "SENTRY_RELEASE",
    ];
    for files in [false, true] {
        let secrets: Vec<_> = names
            .asked
            .iter()
            .filter_map(|n| n.strip_suffix("_FILE"))
            .collect();
        let set: Vec<(&str, &str)> = names
            .asked
            .iter()
            .map(String::as_str)
            .filter(|n| match n.strip_suffix("_FILE") {
                Some(_) => files,
                None => !(files && secrets.contains(n)),
            })
            .map(|n| (n, "hunter2"))
            .collect();
        let e = from(set.iter().map(|(k, v)| (k.into(), v.into()))).expect_err("refused");
        assert!(!e.contains("hunter2"), "{e}");
        for (name, _) in set.iter().filter(|(n, _)| !anything.contains(n)) {
            let lines = e.lines().map(str::trim);
            let of = lines.filter(|l| {
                l.strip_prefix(name)
                    .is_some_and(|r| r.starts_with([' ', ':']))
            });
            assert_eq!(of.count(), 1, "{name} in {e}");
        }
    }
}

#[test]
fn a_secret_comes_from_its_file_without_the_line_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = |name: &str, text: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, text).expect("write");
        p.to_str().expect("UTF-8").to_owned()
    };
    let (good, empty) = (file("good", &format!("{ADMIN}2\r\n")), file("empty", "\n"));
    let absent = dir.path().join("absent");
    let absent = absent.to_str().expect("UTF-8");

    let by_file = with(&[
        ("MUSUBI_ADMIN_KEY", ""),
        ("MUSUBI_ADMIN_KEY_FILE", good.as_str()),
    ]);
    let by_file = by_file.expect("an empty variable is unset");
    assert_eq!(by_file.admin_key, format!("{ADMIN}2"));

    let refused = |path: &str| {
        let more = [("MUSUBI_ADMIN_KEY", ""), ("MUSUBI_ADMIN_KEY_FILE", path)];
        problems(&more).join("|")
    };
    let empty = refused(&empty);
    assert_eq!(empty, "MUSUBI_ADMIN_KEY_FILE: the file it names is empty");
    let e = refused(absent);
    assert!(e.starts_with("MUSUBI_ADMIN_KEY_FILE: the file it names: "));
    assert!(!e.contains("absent"), "{e}");
    assert_eq!(
        problems(&[("MUSUBI_ADMIN_KEY_FILE", good.as_str())]),
        ["MUSUBI_ADMIN_KEY and MUSUBI_ADMIN_KEY_FILE are both set; keep one"]
    );
}

#[test]
fn an_unknown_setting_and_half_an_interval_are_refused() {
    assert_eq!(
        problems(&[
            ("MUSUBI_SYNC_ACTIVE_MIN", "15"),
            ("MUSUBI_SYNC_NORMAL_MIN", "60"),
            ("MUSUBI_SYNC_NORMAL_MAX", "15"),
            ("MUSUBI_ADMINKEY", "x"),
        ]),
        [
            "MUSUBI_SYNC_ACTIVE_MAX is not set, but MUSUBI_SYNC_ACTIVE_MIN is",
            "MUSUBI_SYNC_NORMAL_MIN is above MUSUBI_SYNC_NORMAL_MAX",
            "MUSUBI_ADMINKEY is not a setting of this node",
        ]
    );
}
