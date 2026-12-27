//! Behaviour across two providers: the whole binary with a Google account
//! (the fake Google server) and a CalDAV/CardDAV account (the fake DAV
//! server) in one tenant. The same event or contact is at both, as one
//! entity per provider ("twins", with the same UID): the engine keeps one
//! placement per entity and never joins two by UID, so whatever happens to
//! one twin must leave the other provider alone.
//!
//! # Writing a scenario
//!
//! 1. `Writes::start(&[])` is the world: `ws.w` the node and the fake Google
//!    server, `ws.dav` the fake DAV server. Write the scenario once and run
//!    it for each of `Target::BOTH`; `t.other()` is the other provider.
//! 2. Make objects with `ws.twins(name)`, or with a request
//!    (`ws.create`, `update`, `delete`, `create_contact`) given to
//!    `ws.settle`, which returns when its delivery ended. `ws.edit_remote`
//!    and `ws.delete_remote` are another client's changes at a provider.
//! 3. Take `ws.side(t.other())` before the action and compare it after: it
//!    has every object with its validator and every write the provider got.
//! 4. Never sleep. To act while a write is on its way: `ws.hold(t)`, send it,
//!    `ws.held(t).await`, act, `ws.release(t)`; to act once the provider did
//!    the write but the node has no answer: `hold_answers` and
//!    `answering(n).await` of the fake. To wait for what must come:
//!    `ws.settle`, or `Sse::until` on a stream opened before the action.
//!    Before asserting that something did *not* happen: `ws.fence(&targets)`,
//!    after which the node has taken in all earlier changes at these
//!    providers, echoes of its own writes included.
//! 5. Faults: `ws.down(t)` and `ws.up(t)` for a whole provider, `fail` of the
//!    fakes for one kind of request. A failed write goes out again with the
//!    first request of the account that works; a failed read is repeated
//!    after 10 s, or when a push or `POST /v1/interest` asks for it
//!    (`outage`). A crash is `ws.w.kill()` (SIGKILL), the restart
//!    `ws.w.serve(&[])`; take the moment of the kill from a held write, not
//!    from time.
//! 6. End with `ws.accepted()`: the exact mutations of the scenario, so that
//!    a write nobody asked for fails it.

mod common;

use std::collections::BTreeMap;

use common::whole::check_store;
use common::within;
use common::writes::{Made, Request, Side, Target, WAIT, Writes};
use musubi_model::EntityId;
use musubi_testkit::harness::Sse;
use serde_json::{Value, json};

/// The twin of `twins` at `t`.
fn at(twins: &[Made; 2], t: Target) -> &Made {
    twins.iter().find(|m| m.target == t).expect("twin")
}

/// Exactly `want` was accepted, and each has one delivery, in this state.
fn assert_accepted(ws: &Writes, want: &[(&str, &str)]) {
    let want: BTreeMap<String, Vec<String>> = want
        .iter()
        .map(|(k, s)| ((*k).to_owned(), vec![(*s).to_owned()]))
        .collect();
    assert_eq!(ws.accepted(), want);
}

/// The writes `after` has beyond `before`.
fn new_writes<'a>(before: &Side, after: &'a Side) -> &'a [String] {
    after
        .writes
        .strip_prefix(before.writes.as_slice())
        .expect("the log only grows")
}

fn title(ws: &Writes, m: &Made) -> String {
    ws.objects()[&(m.target, m.key.clone())].title.clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_on_one_side_never_reaches_the_other() {
    let mut ws = Writes::start(&[]).await;
    let twins = ws.twins("twin").await;
    for t in Target::BOTH {
        let (m, other) = (at(&twins, t), at(&twins, t.other()));
        ws.fence(&Target::BOTH).await;
        let (side, seen) = (ws.side(t.other()), ws.entity(other.id).await);

        let u = ws.retitle(m, &format!("ours-{t:?}"), "ours").await;
        assert_eq!(ws.settle(&u).await["state"], "synced");
        ws.edit_remote(t, &m.key, false, "Room 1");
        ws.fence(&Target::BOTH).await;

        let e = ws.entity(m.id).await;
        assert_eq!(e["canonical"]["title"], "ours", "{e}");
        assert!(e.to_string().contains("Room 1"), "{e}");
        assert_eq!(ws.side(t.other()), side, "{t:?} changed");
        assert_eq!(ws.entity(other.id).await, seen, "{t:?} changed");
    }
    assert_accepted(
        &ws,
        &[
            ("twin-Google", "synced"),
            ("twin-Dav", "synced"),
            ("ours-Google", "synced"),
            ("ours-Dav", "synced"),
        ],
    );
    let all: Vec<_> = (twins.iter())
        .map(|m| (m.id, m.target, Some(m.uid.clone())))
        .collect();
    ws.check(&all);
    check_store(&ws.w);
}

/// The entity's document without `updated`, the provider's stamp.
async fn content(ws: &Writes, m: &Made) -> Value {
    let mut doc = ws.entity(m.id).await["canonical"].take();
    doc.as_object_mut().expect("document").remove("updated");
    doc
}

/// Our writes come back in the next read of each provider and are no change
/// at all. An object written again there with the same content has a new
/// validator: its content stays, and nothing is written anywhere.
#[tokio::test(flavor = "multi_thread")]
async fn echoes_and_new_validators_change_nothing() {
    let mut ws = Writes::start(&[]).await;
    let twins = ws.twins("echo").await;
    for m in &twins {
        let u = ws
            .retitle(m, &format!("edit-{:?}", m.target), "edited")
            .await;
        assert_eq!(ws.settle(&u).await["state"], "synced");
    }
    let head = ws.head();
    let sides = Target::BOTH.map(|t| ws.side(t));
    ws.fence(&Target::BOTH).await;
    assert_eq!(ws.changes_since(head), [], "an echo of our writes");
    assert_eq!(Target::BOTH.map(|t| ws.side(t)), sides);

    // Written again at each provider with the same content. The first time
    // brings in what the provider itself added to our create (Google's
    // organizer); the second brings only a new validator.
    let mut seen = Vec::new();
    let mut touched = sides;
    for _ in 0..2 {
        let before = touched;
        for m in &twins {
            ws.edit_remote(m.target, &m.key, true, "edited");
        }
        touched = Target::BOTH.map(|t| ws.side(t));
        for (now, before) in touched.iter().zip(&before) {
            assert_ne!(now.objects, before.objects, "the validator is new");
        }
        ws.fence(&Target::BOTH).await;
        assert_eq!(Target::BOTH.map(|t| ws.side(t)), touched);
        seen.push([content(&ws, &twins[0]).await, content(&ws, &twins[1]).await]);
    }
    assert_eq!(seen[0], seen[1], "only the validators changed");

    // The new validators were taken in: the next edits go out at once.
    for (m, before) in twins.iter().zip(&touched) {
        let u = ws.retitle(m, &format!("last-{:?}", m.target), "last").await;
        assert_eq!(ws.settle(&u).await["state"], "synced");
        let after = ws.side(m.target);
        assert_eq!(new_writes(before, &after).len(), 1, "{:?}", m.target);
    }
}

/// Both twins are edited by us and by someone else at once: other fields
/// merge on each side, with that side's values only.
#[tokio::test(flavor = "multi_thread")]
async fn both_sides_changing_at_once_merge_each_on_its_own() {
    let mut ws = Writes::start(&[]).await;
    let twins = ws.twins("busy").await;
    let mut edits = Vec::new();
    for m in &twins {
        let t = m.target;
        ws.hold(t);
        edits.push(
            ws.retitle(m, &format!("ours-{t:?}"), &format!("ours {t:?}"))
                .await,
        );
    }
    for m in &twins {
        ws.held(m.target).await;
        ws.edit_remote(m.target, &m.key, false, &format!("Room {:?}", m.target));
    }
    for t in Target::BOTH {
        ws.release(t);
    }
    for u in &edits {
        let v = ws.settle(u).await;
        assert_eq!(v["state"], "synced", "{v}");
    }
    ws.fence(&Target::BOTH).await;
    let objects = ws.objects();
    for m in &twins {
        let o = &objects[&(m.target, m.key.clone())];
        assert_eq!(o.title, format!("ours {:?}", m.target));
        assert_eq!(o.location, Some(format!("Room {:?}", m.target)));
        assert_eq!(ws.conflicts(m.id).await, Vec::<Value>::new());
    }
}

/// The same field changed by us and at one provider: that provider's value
/// stays, ours is kept in the entity's conflicts, and the twin, edited by us
/// at the same time, gets its edit.
#[tokio::test(flavor = "multi_thread")]
async fn a_conflict_stays_on_its_side() {
    let mut ws = Writes::start(&[]).await;
    for t in Target::BOTH {
        let twins = ws.twins(&format!("clash{t:?}")).await;
        let (m, other) = (at(&twins, t), at(&twins, t.other()));
        ws.hold(t);
        let lost = ws.retitle(m, &format!("lost-{t:?}"), "ours").await;
        ws.held(t).await;
        ws.edit_remote(t, &m.key, true, "theirs");
        let kept = ws.retitle(other, &format!("kept-{t:?}"), "ours").await;
        assert_eq!(ws.settle(&kept).await["state"], "synced");
        let side = ws.side(t.other());
        ws.release(t);
        let v = ws.settle(&lost).await;
        // Nothing of our edit reached the provider; the conflict row has it.
        assert_eq!(v["state"], "conflict", "{v}");
        ws.fence(&Target::BOTH).await;

        assert_eq!(title(&ws, m), "theirs");
        assert_eq!(title(&ws, other), "ours");
        assert_eq!(ws.side(t.other()), side, "{t:?} conflicted");
        let c = ws.conflicts(m.id).await;
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(
            (&c[0]["field"], &c[0]["ours"], &c[0]["theirs"]),
            (&json!("title"), &json!("ours"), &json!("theirs"))
        );
        assert_eq!(ws.conflicts(other.id).await, Vec::<Value>::new());
    }
}

/// A delete, ours or someone else's, takes the one entity; the twin with the
/// same UID stays at its provider and in the store.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_on_one_side_leaves_the_twin() {
    let mut ws = Writes::start(&[]).await;
    for t in Target::BOTH {
        for ours in [true, false] {
            let twins = ws.twins(&format!("gone{t:?}{ours}")).await;
            let (m, other) = (at(&twins, t), at(&twins, t.other()));
            ws.fence(&Target::BOTH).await;
            let (side, seen) = (ws.side(t.other()), ws.entity(other.id).await);
            if ours {
                let rev = ws.rev(&m.id.to_string()).await.expect("rev").expect("rev");
                let d = ws.delete(t, "event", &format!("del-{t:?}"), &m.id.to_string(), rev);
                assert_eq!(ws.settle(&d).await["state"], "synced");
            } else {
                ws.delete_remote(t, &m.key);
            }
            ws.fence(&Target::BOTH).await;

            let placed = ws.placements();
            assert!(!ws.objects().contains_key(&(t, m.key.clone())));
            assert!(!placed.contains_key(&(t, m.key.clone())), "{t:?} {ours}");
            assert_eq!(placed[&(t.other(), other.key.clone())].entity, other.id);
            assert_eq!(ws.side(t.other()), side, "{t:?} {ours}");
            assert_eq!(ws.entity(other.id).await, seen, "{t:?} {ours}");
        }
    }
    check_store(&ws.w);
}

/// One provider answers nothing but `503`. The other one's writes and
/// changes go on; what waits for the failing one is delivered once it is
/// back, and changes made there meanwhile come in.
///
/// The waiting edit fails with every edit of the other side, so its own next
/// attempt is 30 s or more away: the first read that works must send it.
async fn outage(t: Target) {
    let mut ws = Writes::start(&[]).await;
    let twins = ws.twins("outage").await;
    let (m, other) = (at(&twins, t), at(&twins, t.other()));
    ws.fence(&Target::BOTH).await;
    ws.down(t);
    let waits = ws.retitle(m, "waits", "ours").await;
    for title in ["first", "second"] {
        let u = ws.retitle(other, title, title).await;
        assert_eq!(ws.settle(&u).await["state"], "synced");
    }
    ws.edit_remote(t.other(), &other.key, false, "Room 1");
    ws.fence(&[t.other()]).await;
    let e = ws.entity(other.id).await;
    assert_eq!(e["canonical"]["title"], "second", "{e}");
    assert!(e.to_string().contains("Room 1"), "{e}");
    assert_eq!(title(&ws, m), "outage", "nothing reached {t:?}");
    let state = &ws.accepted()["waits"][0];
    assert!(state != "synced" && state != "failed", "waits: {state}");

    ws.edit_remote(t, &m.key, false, "Room 2");
    let side = ws.side(t.other());
    ws.up(t);
    // A failed poll is repeated after 10 s; the user looking reads DAV now, as
    // the fence's push does Google.
    let (s, v) = (ws.w.api)
        .call("POST", "/v1/interest", Some(&ws.w.read), None)
        .await
        .expect("interest");
    assert!(s == 200 || s == 204, "{s} {v}");
    ws.fence(&[t]).await;
    let v = ws.settle(&waits).await;
    assert_eq!(v["state"], "synced", "{v}");
    ws.fence(&Target::BOTH).await;
    let o = &ws.objects()[&(t, m.key.clone())];
    assert_eq!(
        (o.title.as_str(), o.location.as_deref()),
        ("ours", Some("Room 2"))
    );
    let e = ws.entity(m.id).await;
    assert_eq!(e["canonical"]["title"], "ours", "{e}");
    assert!(e.to_string().contains("Room 2"), "{e}");
    assert_eq!(ws.side(t.other()), side, "the recovery of {t:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dav_works_through_a_google_outage() {
    outage(Target::Google).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn google_works_through_a_dav_outage() {
    outage(Target::Dav).await;
}

/// One account loses its sign-in: its edit fails with that reason, only it
/// asks for a new sign-in, and the other account goes on. The new sign-in
/// delivers the edit.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_sign_in_stops_one_account_only() {
    let mut ws = Writes::start(&[]).await;
    let twins = ws.twins("auth").await;
    let (m, other) = (at(&twins, Target::Dav), at(&twins, Target::Google));
    ws.dav.set_password("changed");
    // An account state is not journalled: the node's log is the signal, and
    // it comes after the state is stored.
    let line = "account requires sign-in";
    let seen = tokio::task::block_in_place(|| ws.w.node().wait_line(line, WAIT));
    assert!(seen.is_some(), "no {line}:\n{}", ws.w.node().tail(40));
    let v = ws.get("/v1/collections").await;
    let cols = v["collections"].as_array().expect("collections").clone();
    let account = async |t: Target| {
        let c = cols.iter().find(|c| c["id"] == ws.collection(t));
        let id = c.expect("collection")["account"].as_str().expect("id");
        ws.get(&format!("/v1/accounts/{id}")).await
    };
    let lost = account(Target::Dav).await;
    assert_eq!(lost["state"], "reauth_required", "{lost}");
    assert_eq!(account(Target::Google).await["state"], "active");
    let refused = ws.retitle(m, "refused", "ours").await;
    let v = ws.settle(&refused).await;
    assert_eq!(v["state"], "failed", "{v}");
    assert_eq!(v["deliveries"][0]["reason"], "reauth_required", "{v}");

    let u = ws.retitle(other, "goes-on", "still works").await;
    assert_eq!(ws.settle(&u).await["state"], "synced");
    ws.edit_remote(Target::Google, &other.key, false, "Room 1");
    ws.fence(&[Target::Google]).await;
    let e = ws.entity(other.id).await;
    assert!(e.to_string().contains("Room 1"), "{e}");
    assert_eq!(title(&ws, m), "auth", "the refused edit");

    let (side, before) = (ws.side(Target::Google), ws.side(Target::Dav));
    let mut sse = Sse::open(&ws.w.api, &ws.w.read).await;
    let again = json!({
        "profile": "generic", "server_url": ws.dav.server_url(),
        "username": "alice", "password": "changed", "account": lost["id"],
    });
    let (s, v) = (ws.w.api)
        .call("POST", "/v1/accounts/dav", Some(&ws.w.admin), Some(again))
        .await
        .expect("sign in again");
    assert_eq!(s, 200, "{v}");
    sse.until("the refused edit delivered", WAIT, async || {
        (ws.entity(m.id).await["delivery"] == "synced").then_some(())
    })
    .await;
    assert_eq!(ws.settle(&refused).await["state"], "synced");
    assert_eq!(title(&ws, m), "ours");
    ws.fence(&Target::BOTH).await;
    assert_eq!(
        new_writes(&before, &ws.side(Target::Dav)).len(),
        1,
        "the sign-in sends the edit once"
    );
    assert_eq!(ws.side(Target::Google), side, "the sign-in at DAV");
}

/// Killed with a create on its way to both providers, before they did it:
/// after the restart each is there once.
#[tokio::test(flavor = "multi_thread")]
async fn creates_lost_on_the_way_at_a_kill_are_made_once() {
    let mut ws = Writes::start(&[]).await;
    let creates = Target::BOTH.map(|t| ws.create(t, &format!("lost-{t:?}"), "lost"));
    for (t, c) in Target::BOTH.into_iter().zip(&creates) {
        ws.hold(t);
        let (s, v) = ws.post(c, "").await.expect("post");
        assert_eq!(s, 202, "{v}");
        ws.held(t).await;
    }
    ws.w.kill();
    ws.w.fake.drop_held().await;
    ws.dav.drop_held().await;
    for t in Target::BOTH {
        assert_eq!(ws.side(t).objects, BTreeMap::new(), "{t:?} did nothing");
    }
    settle_after_restart(ws, &creates, 2).await;
}

/// Killed after both providers did the create and before the node heard
/// back: the restarted node finds both and makes no second object, and no
/// second entity when the reads bring them in first.
#[tokio::test(flavor = "multi_thread")]
async fn creates_done_before_a_kill_are_found_not_repeated() {
    let mut ws = Writes::start(&[]).await;
    let creates = Target::BOTH.map(|t| ws.create(t, &format!("done-{t:?}"), "done"));
    ws.w.fake.hold_answers();
    ws.dav.hold_answers();
    for c in &creates {
        let (s, v) = ws.post(c, "").await.expect("post");
        assert_eq!(s, 202, "{v}");
    }
    within(WAIT, "both held answers", async {
        ws.w.fake.answering(1).await;
        ws.dav.answering(1).await;
    })
    .await;
    ws.w.kill();
    ws.w.fake.release_answers();
    ws.dav.release_answers();
    for t in Target::BOTH {
        assert_eq!(ws.side(t).objects.len(), 1, "{t:?} did it");
        assert_eq!(ws.side(t).writes.len(), 1, "{t:?} was asked once");
    }
    settle_after_restart(ws, &creates, 1).await;
}

/// Restarts the killed node; each create, sent again under its key, ends
/// `synced` on exactly one object with one entity, after `sent` writes to each
/// provider, those before the kill included.
async fn settle_after_restart(mut ws: Writes, creates: &[Request; 2], sent: usize) {
    ws.w.serve(&[]);
    let mut made = Vec::new();
    let (g, d) = tokio::join!(ws.settle(&creates[0]), ws.settle(&creates[1]));
    for (c, v) in creates.iter().zip([g, d]) {
        assert_eq!(v["state"], "synced", "{v}");
        made.push(ws.made(c.target, &v, c.uid.clone().expect("uid")));
    }
    ws.fence(&Target::BOTH).await;
    let all: Vec<_> = (made.iter())
        .map(|m| (m.id, m.target, Some(m.uid.clone())))
        .collect();
    ws.check(&all);
    check_store(&ws.w);
    for t in Target::BOTH {
        let writes = ws.side(t).writes;
        assert_eq!(writes.len(), sent, "{t:?}: {writes:?}");
    }
    let live: i64 = (ws.w.main_db())
        .query_row(
            "SELECT count(*) FROM items
             WHERE tombstone = 0 AND json_extract(observed, '$.uid') = ?1",
            [&made[0].uid],
            |r| r.get(0),
        )
        .expect("items");
    assert_eq!(live, 2, "an entity was made twice");
}

/// The node dies with an accepted edit for each provider, and both events
/// are edited there while it is down: the restart merges and delivers each
/// at its own provider.
#[tokio::test(flavor = "multi_thread")]
async fn changes_on_both_sides_of_a_crash_meet_after_the_restart() {
    let mut ws = Writes::start(&[]).await;
    let twins = ws.twins("crash").await;
    let mut edits = Vec::new();
    for m in &twins {
        ws.hold(m.target);
        edits.push(ws.retitle(m, &format!("ours-{:?}", m.target), "ours").await);
        ws.held(m.target).await;
    }
    ws.w.kill();
    ws.w.fake.drop_held().await;
    ws.dav.drop_held().await;
    for m in &twins {
        ws.edit_remote(m.target, &m.key, false, &format!("Room {:?}", m.target));
    }
    ws.w.serve(&[]);
    let (g, d) = tokio::join!(ws.settle(&edits[0]), ws.settle(&edits[1]));
    assert_eq!(
        (&g["state"], &d["state"]),
        (&json!("synced"), &json!("synced"))
    );
    ws.fence(&Target::BOTH).await;
    let objects = ws.objects();
    for m in &twins {
        let o = &objects[&(m.target, m.key.clone())];
        assert_eq!(o.title, "ours");
        assert_eq!(o.location, Some(format!("Room {:?}", m.target)));
        let e = ws.entity(m.id).await;
        assert_eq!(e["canonical"]["title"], "ours", "{e}");
        assert!(
            e.to_string().contains(&format!("Room {:?}", m.target)),
            "{e}"
        );
    }
    check_store(&ws.w);
}

/// The same contact in Google People and in CardDAV: a delete of one leaves
/// the other card, its validator and its entity.
#[tokio::test(flavor = "multi_thread")]
async fn contacts_on_both_sides_stay_apart() {
    let ws = Writes::start(&[]).await;
    let mut ids: Vec<EntityId> = Vec::new();
    for t in Target::BOTH {
        let c = ws.create_contact(t, &format!("card-{t:?}"), "Ada Lovelace");
        let v = ws.settle(&c).await;
        assert_eq!(v["state"], "synced", "{v}");
        ids.push(v["entity"].as_str().expect("entity").parse().expect("id"));
    }
    assert_ne!(ids[0], ids[1], "one entity per provider");
    for t in Target::BOTH {
        assert_eq!(ws.side(t).objects.len(), 1, "{t:?}");
    }
    let (dav, seen) = (ws.side(Target::Dav), ws.entity(ids[1]).await);
    let id = ids[0].to_string();
    let rev = ws.rev(&id).await.expect("rev").expect("rev");
    let d = ws.delete(Target::Google, "contact", "del", &id, rev);
    assert_eq!(ws.settle(&d).await["state"], "synced");
    assert_eq!(ws.side(Target::Google).objects.len(), 0);
    assert_eq!(ws.side(Target::Dav), dav);
    assert_eq!(ws.entity(ids[1]).await, seen);
    assert_accepted(
        &ws,
        &[
            ("card-Google", "synced"),
            ("card-Dav", "synced"),
            ("del", "synced"),
        ],
    );
}
