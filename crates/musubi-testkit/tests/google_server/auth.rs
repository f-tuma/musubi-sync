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
             &code_challenge={challenge}&code_challenge_method=S256&scope=x",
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
