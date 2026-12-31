//! OAuth, scripted faults and unknown routes.

use std::time::{Duration, Instant};

use musubi_testkit::google::{Config, Endpoint, FakeGoogle, Fault, Seed};
use serde_json::{Value, json};

use super::common::{get, get_anon, keys, post_form, post_json, set};
use super::{events_url, start};

#[tokio::test]
async fn token_endpoint_refreshes_and_reports_invalid_grant() {
    let g = start(Seed::default()).await;
    let refresh = g.refresh_token();
    let r = post_form(
        &g.token_url(),
        &format!("grant_type=refresh_token&refresh_token={refresh}&client_id=c&client_secret=s"),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        keys(&r.json),
        set(&["access_token", "expires_in", "scope", "token_type"])
    );
    assert_eq!(r.json["token_type"], "Bearer");
    let access = r.json["access_token"].as_str().expect("token").to_owned();
    assert_eq!(
        get(&events_url(&g, "primary", ""), &access).await.status,
        200
    );

    let r = post_form(&g.token_url(), "grant_type=password&username=x").await;
    assert_eq!(r.json["error"], "unsupported_grant_type");

    g.revoke_refresh_token(&refresh);
    let r = post_form(
        &g.token_url(),
        &format!("grant_type=refresh_token&refresh_token={refresh}"),
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(
        r.json,
        json!({ "error": "invalid_grant", "error_description": "Token has been expired or revoked." })
    );
}

#[tokio::test]
async fn rotating_refresh_tokens_revoke_the_previous_one() {
    let g = FakeGoogle::start(Config {
        rotate_refresh_tokens: true,
        ..Config::default()
    })
    .await
    .expect("start");
    let old = g.refresh_token();
    let r = post_form(
        &g.token_url(),
        &format!("grant_type=refresh_token&refresh_token={old}"),
    )
    .await;
    let new = r.json["refresh_token"]
        .as_str()
        .expect("rotated")
        .to_owned();
    assert_eq!(new, g.refresh_token());
    let r = post_form(
        &g.token_url(),
        &format!("grant_type=refresh_token&refresh_token={old}"),
    )
    .await;
    assert_eq!(r.json["error"], "invalid_grant");
}

#[tokio::test]
async fn api_requires_a_valid_bearer_token() {
    let g = start(Seed::default()).await;
    let r = get_anon(&events_url(&g, "primary", "")).await;
    assert_eq!(r.status, 401);
    assert_eq!(r.json["error"]["errors"][0]["reason"], "authError");
    let t = g.access_token();
    assert_eq!(get(&events_url(&g, "primary", ""), &t).await.status, 200);
    g.expire_access_tokens();
    assert_eq!(get(&events_url(&g, "primary", ""), &t).await.status, 401);
}

#[tokio::test]
async fn scripted_faults_return_google_errors_with_retry_after() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    g.fail(Endpoint::EventsList, Fault::rate_limited(Some(7)), 2);
    g.fail(Endpoint::Any, Fault::forbidden_rate_limited(None), 1);
    for _ in 0..2 {
        let r = get(&events_url(&g, "primary", ""), &t).await;
        assert_eq!(r.status, 429);
        assert_eq!(r.headers["retry-after"], "7");
        assert_eq!(r.json["error"]["errors"][0]["reason"], "rateLimitExceeded");
    }
    let r = get(&format!("{}/users/me/calendarList", g.calendar_api()), &t).await;
    assert_eq!(r.status, 403);
    assert_eq!(r.json["error"]["errors"][0]["reason"], "rateLimitExceeded");
    assert_eq!(
        get(&events_url(&g, "primary", ""), &t).await.status,
        200,
        "faults are used up"
    );
    // The token endpoint answers faults in the OAuth error shape, not Calendar's.
    g.fail(Endpoint::Token, Fault::backend_error(), 1);
    g.fail(Endpoint::Token, Fault::rate_limited(Some(3)), 1);
    let r = post_form(&g.token_url(), "grant_type=refresh_token").await;
    assert_eq!(r.status, 503);
    assert_eq!(keys(&r.json), set(&["error", "error_description"]));
    let r = post_form(&g.token_url(), "grant_type=refresh_token").await;
    assert_eq!(r.status, 429);
    assert_eq!(r.headers["retry-after"], "3");
    assert_eq!(r.json["error"], "rateLimitExceeded");
}

#[tokio::test]
async fn unknown_routes_answer_json_404_and_are_logged() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let r = get(&format!("{}/calendars/primary/acl", g.calendar_api()), &t).await;
    assert_eq!(r.status, 404);
    assert_eq!(r.json["error"]["errors"][0]["reason"], "notFound");
    // `events.insert` is routed; a POST on one event (no such method) is not.
    let one = format!("{}/calendars/primary/events/e1", g.calendar_api());
    let r = post_json(&one, &t, &json!({})).await;
    assert_eq!(
        r.json["error"]["errors"][0]["reason"], "notFound",
        "wrong method"
    );
    assert!(
        g.requests()
            .contains(&"GET /calendar/v3/calendars/primary/acl".to_owned())
    );
}

#[tokio::test]
async fn latency_delays_every_response() {
    let g = FakeGoogle::start(Config {
        latency: Duration::from_millis(150),
        ..Config::default()
    })
    .await
    .expect("start");
    let t = g.access_token();
    let at = Instant::now();
    get(&events_url(&g, "primary", ""), &t).await;
    assert!(at.elapsed() >= Duration::from_millis(150));
    g.set_latency(Duration::ZERO);
    let at = Instant::now();
    get(&events_url(&g, "primary", ""), &t).await;
    assert!(at.elapsed() < Duration::from_millis(150));

    // An endpoint's own latency; the log holds the time each request spent.
    g.set_endpoint_latency(
        Endpoint::EventsList,
        Duration::from_millis(80),
        Duration::ZERO,
    );
    get(&events_url(&g, "primary", ""), &t).await;
    let list = format!("{}/users/me/calendarList", g.calendar_api());
    get(&list, &t).await;
    let served = g.served().await;
    let [.., events, calendars] = served.as_slice() else {
        panic!("{served:?}")
    };
    assert_eq!(
        (events.method.as_str(), events.path.as_str()),
        ("GET", "/calendar/v3/calendars/primary/events"),
        "{events:?}"
    );
    assert!(events.took >= Duration::from_millis(80), "{events:?}");
    assert!(
        calendars.path.ends_with("/users/me/calendarList"),
        "{calendars:?}"
    );
    assert!(calendars.took < Duration::from_millis(80), "{calendars:?}");
    assert!(calendars.start >= events.end(), "in order");
    assert!(g.served().await.is_empty(), "taken");
}

#[tokio::test]
async fn authorization_code_grant_checks_pkce_and_is_single_use() {
    use base64::Engine as _;
    use sha2::Digest as _;
    let g = start(Seed::default()).await;
    let verifier = "a-verifier-of-at-least-forty-three-characters-xyz";
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    let cb = "http://127.0.0.1:1/cb";
    let authorize = async || {
        let r = get_anon(&format!(
            "{}?response_type=code&client_id=c&redirect_uri={cb}&state=s%201\
             &code_challenge={challenge}&code_challenge_method=S256\
             &scope=https://www.googleapis.com/auth/calendar.events",
            g.auth_url()
        ))
        .await;
        assert_eq!(r.status, 302);
        let to = r.headers["location"].to_str().expect("ascii").to_owned();
        let (base, query) = to.split_once('?').expect("query");
        assert_eq!(base, cb);
        assert!(query.ends_with("&state=s%201"), "{query}");
        query["code=".len()..query.find('&').expect("&")].to_owned()
    };
    let redeem = async |code: &str, verifier: &str| {
        post_form(
            &g.token_url(),
            &format!(
                "grant_type=authorization_code&code={code}&client_id=c&client_secret=s\
                 &redirect_uri={cb}&code_verifier={verifier}"
            ),
        )
        .await
    };

    let code = authorize().await;
    let r = redeem(&code, "wrong-verifier").await;
    assert_eq!(r.json["error"], "invalid_grant");
    let r = redeem(&code, verifier).await;
    assert_eq!(
        r.json["error"], "invalid_grant",
        "a failed redemption spends the code"
    );

    let code = authorize().await;
    let r = redeem(&code, verifier).await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["refresh_token"], g.refresh_token());
    let claims = r.json["id_token"]
        .as_str()
        .expect("id_token")
        .split('.')
        .nth(1)
        .expect("payload");
    let claims: Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims)
            .expect("b64"),
    )
    .expect("json");
    assert_eq!(claims["sub"], Config::default().subject);
    assert_eq!(claims["aud"], "c");
    let access = r.json["access_token"].as_str().expect("token");
    assert_eq!(
        get(&events_url(&g, "primary", ""), access).await.status,
        200
    );
    assert_eq!(
        redeem(&code, verifier).await.json["error"],
        "invalid_grant",
        "single use"
    );
}

/// A token covers only the calls its consent granted, as Google's API
/// discovery documents list them; the refusals have the recorded shapes.
#[tokio::test]
async fn a_token_covers_only_what_its_consent_granted() {
    use base64::Engine as _;
    use sha2::Digest as _;
    let g = start(Seed::default()).await;
    let list = g.put_task_list("Inbox");
    let verifier = "a-verifier-of-at-least-forty-three-characters-xyz";
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    let consent = async |scopes: &[&str], incremental: bool| {
        let scope: Vec<String> = scopes
            .iter()
            .map(|s| format!("https://www.googleapis.com/auth/{s}"))
            .collect();
        let r = get_anon(&format!(
            "{}?response_type=code&client_id=c&redirect_uri=http://127.0.0.1:1/cb\
             &code_challenge={challenge}&code_challenge_method=S256&scope={}\
             &include_granted_scopes={incremental}",
            g.auth_url(),
            scope.join("%20"),
        ))
        .await;
        assert_eq!(r.status, 302);
        let to = r.headers["location"].to_str().expect("ascii").to_owned();
        let code = to.split_once("code=").expect("code").1;
        let r = post_form(
            &g.token_url(),
            &format!(
                "grant_type=authorization_code&code={code}&client_id=c&client_secret=s\
                 &redirect_uri=http://127.0.0.1:1/cb&code_verifier={verifier}"
            ),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.json);
        r.json["access_token"].as_str().expect("token").to_owned()
    };
    let calendars = format!("{}/users/me/calendarList", g.calendar_api());
    let events = events_url(&g, "primary", "");
    let tasks = format!("{}/lists/{list}/tasks", g.tasks_api());
    let people = format!(
        "{}/people/me/connections?personFields=names",
        g.people_api()
    );
    let reads = async |t: &str| {
        let mut out = Vec::new();
        for url in [&calendars, &events, &tasks, &people] {
            out.push(get(url, t).await.status.as_u16());
        }
        out
    };

    let read = consent(&["calendar.readonly", "tasks.readonly"], false).await;
    assert_eq!(reads(&read).await, [200, 200, 200, 403]);
    let insert = format!("{}/calendars/primary/events", g.calendar_api());
    let day = |d: &str| json!({ "date": d });
    let event = json!({ "start": day("2026-12-01"), "end": day("2026-12-02") });
    for (r, fixture) in [
        (
            post_json(&insert, &read, &event).await,
            "calendar.403.readonly_write",
        ),
        (
            post_json(&tasks, &read, &json!({ "title": "T" })).await,
            "tasks.403.readonly_write",
        ),
        (get(&people, &read).await, "people.403.readonly_write"),
    ] {
        let path = format!(
            "{}/../musubi-google/tests/fixtures/live/t13/{fixture}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let live = std::fs::read_to_string(&path).expect(&path);
        let live: Value = serde_json::from_str(&live).expect(&path);
        assert_eq!(r.status, 403, "{fixture}");
        for at in [
            "/error/status",
            "/error/errors/0/reason",
            "/error/details/0/reason",
        ] {
            let want = live["body"].pointer(at);
            assert_eq!(r.json.pointer(at), want, "{fixture} {at}");
        }
    }

    let write = consent(&["calendar.events", "contacts"], false).await;
    assert_eq!(reads(&write).await, [403, 200, 403, 200]);
    assert_eq!(post_json(&insert, &write, &event).await.status, 200);
    // A refresh keeps the permissions of the consent behind it.
    let refresh = g.refresh_token();
    let r = post_form(
        &g.token_url(),
        &format!("grant_type=refresh_token&refresh_token={refresh}"),
    )
    .await;
    let refreshed = r.json["access_token"].as_str().expect("token");
    assert_eq!(reads(refreshed).await, [403, 200, 403, 200]);
    // An incremental consent adds to them; a token issued before stays.
    let more = consent(&["tasks"], true).await;
    assert_eq!(reads(&more).await, [403, 200, 200, 200]);
    assert_eq!(reads(&write).await, [403, 200, 403, 200]);
}
