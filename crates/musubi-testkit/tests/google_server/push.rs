//! Watches, channels and webhooks.

use std::time::{Duration, Instant};

use axum::http::HeaderValue;
use jiff::Timestamp;
use musubi_testkit::google::{Config, FakeGoogle, Seed, Step};
use serde_json::json;

use super::common::{keys, post_json, receiver, set};
use super::{ids, read_all, start, timed};

/// Waits until the fake has attempted `n` webhook deliveries.
async fn deliveries(g: &FakeGoogle, n: usize) -> Vec<musubi_testkit::google::Delivery> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let d = g.deliveries();
            if d.len() >= n {
                return d;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("deliveries in time")
}

#[tokio::test]
async fn webhooks_are_delivered_only_to_loopback() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let watch = format!("{}/calendars/primary/events/watch", g.calendar_api());
    for (id, address) in [
        ("dns", "http://example.com/hook"),
        ("ip", "http://192.0.2.1/hook"),
    ] {
        let r = post_json(
            &watch,
            &t,
            &json!({ "id": id, "type": "web_hook", "address": address }),
        )
        .await;
        assert_eq!(r.status, 200);
    }
    for d in deliveries(&g, 2).await {
        let err = d
            .result
            .expect_err("non-loopback callback must not be reached");
        assert!(err.contains("loopback"), "{err}");
    }
}

#[tokio::test]
async fn expired_channels_are_forgotten() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let watch = format!("{}/calendars/primary/events/watch", g.calendar_api());
    let soon = (Timestamp::now().as_millisecond() + 200).to_string();
    let body = json!({ "id": "short", "type": "web_hook", "address": "http://127.0.0.1:1/", "expiration": soon });
    assert_eq!(post_json(&watch, &t, &body).await.status, 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(g.channels().is_empty());
    let again = json!({ "id": "short", "type": "web_hook", "address": "http://127.0.0.1:1/" });
    assert_eq!(
        post_json(&watch, &t, &again).await.status,
        200,
        "an expired id is free again"
    );
}

async fn next_hook(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<axum::http::HeaderMap>,
) -> axum::http::HeaderMap {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("notification in time")
        .expect("open")
}

#[tokio::test]
async fn watch_delivers_sync_then_change_notifications_until_stopped() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let (hook, mut rx) = receiver().await;
    let watch = format!("{}/calendars/primary/events/watch", g.calendar_api());
    let r = post_json(&watch, &t, &json!({ "id": "ch-1", "type": "web_hook", "address": hook, "token": "secret", "params": { "ttl": "3600" } })).await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(
        keys(&r.json),
        set(&[
            "kind",
            "id",
            "resourceId",
            "resourceUri",
            "token",
            "expiration"
        ])
    );
    assert_eq!(r.json["kind"], "api#channel");
    let expiration: i64 = r.json["expiration"]
        .as_str()
        .expect("ms as string")
        .parse()
        .expect("ms");
    let ttl = expiration - Timestamp::now().as_millisecond();
    assert!(
        (3_590_000..=3_600_000).contains(&ttl),
        "params.ttl honoured: {ttl}"
    );
    let resource = r.json["resourceId"].as_str().expect("id").to_owned();

    let h = next_hook(&mut rx).await;
    assert_eq!(h["x-goog-resource-state"], "sync");
    assert_eq!(h["x-goog-message-number"], "1");
    assert_eq!(h["x-goog-channel-id"], "ch-1");
    assert_eq!(h["x-goog-channel-token"], "secret");
    assert_eq!(h["x-goog-resource-id"], resource.as_str());
    assert!(
        h["x-goog-resource-uri"]
            .to_str()
            .expect("ascii")
            .contains("/calendars/")
    );
    assert!(
        h["x-goog-channel-expiration"]
            .to_str()
            .expect("ascii")
            .ends_with(" GMT")
    );

    g.put_event(
        "primary",
        timed("x", "2026-11-12T10:00:00Z", "2026-11-12T11:00:00Z"),
    );
    let h = next_hook(&mut rx).await;
    assert_eq!(h["x-goog-resource-state"], "exists");
    assert_eq!(h["x-goog-message-number"], "2");

    let dup = post_json(
        &watch,
        &t,
        &json!({ "id": "ch-1", "type": "web_hook", "address": "http://127.0.0.1:1/" }),
    )
    .await;
    assert_eq!(dup.status, 400, "channel ids are unique");

    let stop = format!("{}/channels/stop", g.calendar_api());
    let r = post_json(&stop, &t, &json!({ "id": "ch-1", "resourceId": "wrong" })).await;
    assert_eq!(r.status, 404);
    let r = post_json(&stop, &t, &json!({ "id": "ch-1", "resourceId": resource })).await;
    assert_eq!(r.status, 204);
    assert!(g.channels().is_empty());
    g.put_event(
        "primary",
        timed("y", "2026-11-12T10:00:00Z", "2026-11-12T11:00:00Z"),
    );
    // Notifications go out one at a time in the order of what caused them, so
    // one about "y" would come before the first of a channel opened after it.
    let body = json!({ "id": "ch-2", "type": "web_hook", "address": hook });
    assert_eq!(post_json(&watch, &t, &body).await.status, 200);
    let h = next_hook(&mut rx).await;
    assert_eq!(
        (&h["x-goog-channel-id"], &h["x-goog-resource-state"]),
        (
            &HeaderValue::from_static("ch-2"),
            &HeaderValue::from_static("sync")
        ),
        "a stopped channel stays quiet"
    );
    let sent = g.deliveries();
    let first: Vec<_> = sent.iter().filter(|d| d.channel == "ch-1").collect();
    assert_eq!(first.len(), 2);
    assert!(first.iter().all(|d| d.result == Ok(200)));
}

/// Live-verified 12. 11. 2026 (FIDELITY.md, watch): one resource id per
/// calendar, any of them stops a channel of it, and a stopped or never
/// created channel id is 404.
#[tokio::test]
async fn any_watch_of_a_calendar_stops_another_and_a_stopped_one_is_404() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let (hook, _rx) = receiver().await;
    let watch = format!("{}/calendars/primary/events/watch", g.calendar_api());
    let open = async |id: &str| {
        let r = post_json(
            &watch,
            &t,
            &json!({ "id": id, "type": "web_hook", "address": hook }),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.json);
        r.json["resourceId"].as_str().expect("id").to_owned()
    };
    let (a, b) = (open("ch-a").await, open("ch-b").await);
    assert_eq!(a, b, "one resource id per calendar");

    let stop = format!("{}/channels/stop", g.calendar_api());
    let r = post_json(&stop, &t, &json!({ "id": "ch-a", "resourceId": b })).await;
    assert_eq!(r.status, 204, "B's resource id stops A");
    assert_eq!(g.channels(), ["ch-b"]);
    for id in ["ch-a", "never-created"] {
        let r = post_json(&stop, &t, &json!({ "id": id, "resourceId": b })).await;
        assert_eq!(r.status, 404, "{id}");
        assert_eq!(r.json["error"]["errors"][0]["reason"], "notFound");
    }
}

#[tokio::test]
async fn watch_expiration_is_capped_by_the_configured_maximum() {
    let g = FakeGoogle::start(Config {
        max_watch_ttl: Duration::from_secs(60),
        ..Config::default()
    })
    .await
    .expect("start");
    let t = g.access_token();
    let watch = format!("{}/calendars/primary/events/watch", g.calendar_api());
    let far = (Timestamp::now().as_millisecond() + 86_400_000).to_string();
    let r = post_json(&watch, &t, &json!({ "id": "a", "type": "web_hook", "address": "http://127.0.0.1:1/", "expiration": far })).await;
    let exp: i64 = r.json["expiration"]
        .as_str()
        .expect("ms")
        .parse()
        .expect("ms");
    assert!(exp - Timestamp::now().as_millisecond() <= 60_000);
}

#[tokio::test]
async fn scripted_change_from_json_lands_and_notifies() {
    let g = start(Seed::default()).await;
    let t = g.access_token();
    let (_, sync) = read_all(&g, &t, "primary", "").await;
    let (hook, mut rx) = receiver().await;
    let watch = format!("{}/calendars/primary/events/watch", g.calendar_api());
    post_json(
        &watch,
        &t,
        &json!({ "id": "ch", "type": "web_hook", "address": hook }),
    )
    .await;
    assert_eq!(next_hook(&mut rx).await["x-goog-resource-state"], "sync");

    // Scenario-neutral script (plan 6.2): in 300 ms, change event X and notify.
    let steps: Vec<Step> = serde_json::from_value(json!([
        { "at_ms": 300, "op": "put", "calendar": "primary", "event": { "id": "x", "summary": "scripted", "start": { "date": "2026-11-12" }, "end": { "date": "2026-11-13" } } }
    ]))
    .expect("script JSON");
    let at = Instant::now();
    let done = g.run_script(steps);
    let h = next_hook(&mut rx).await;
    assert!(at.elapsed() >= Duration::from_millis(300));
    assert_eq!(h["x-goog-resource-state"], "exists");
    done.await.expect("script ran");
    let (delta, _) = read_all(&g, &t, "primary", &format!("syncToken={sync}")).await;
    assert_eq!(ids(&delta), ["x"]);
    assert_eq!(delta[0]["summary"], "scripted");
}
