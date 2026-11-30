// What the API reads of a mutation and how the application resolves an
// `uncertain` delivery (docs/plan/phase3.md K9). Uses the accept log of
// `k3.rs` and the delivering engine of `k7.rs`.

use musubi_engine::{Resolve, Resolved};
use musubi_model::remote::RemoteRef;
use musubi_model::write::Located;

/// An update of `a` whose reply is lost and whose `locate` finds `a` and `b`:
/// the delivery is `uncertain` with both as candidates.
async fn ambiguous() -> (H, Log, Pos) {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    h.fake.lose_apply_reply();
    let at = |k: &str| RemoteRef {
        collection: cal("cal1"),
        key: RemoteKey(k.into()),
    };
    h.fake.script_locate(Located::ambiguous(vec![at("a"), at("b")]));
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain]);
    (h, log, m)
}

#[tokio::test]
async fn a_mutation_shows_its_deliveries_until_they_end() {
    let (h, e, rev, log) = delivering().await;
    let m = projected(&h, &log, retitle(e, rev, "renamed")).await;
    let s = h.engine.mutation(TENANT, m).await.unwrap().expect("known");
    assert_eq!((s.entity, s.applied), (e, true));
    assert_eq!(s.deliveries[0].state, DeliveryState::Pending);
    assert!(!s.delivered(&[]));
    h.engine.deliver(TENANT).await.unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    let s = h.engine.wait_delivered(TENANT, m, &[], until).await.unwrap();
    let s = s.expect("known");
    assert_eq!(s.deliveries[0].state, DeliveryState::Synced);
    assert!(s.delivered(&[]));
    assert!(h.engine.mutation(TENANT, Pos(m.0 + 1000)).await.unwrap().is_none());
}

#[tokio::test]
async fn an_uncertain_delivery_adopts_a_candidate() {
    let (h, _log, m) = ambiguous().await;
    let s = h.engine.mutation(TENANT, m).await.unwrap().expect("known");
    let outcome = s.deliveries[0].outcome.as_deref();
    assert_eq!(musubi_engine::candidates(outcome), ["a", "b"]);
    let adopt = |k: &str| Resolve::Adopt(RemoteKey(k.into()));
    let r = h.engine.resolve(TENANT, m, adopt("c")).await.unwrap();
    assert_eq!(r, Resolved::NoSuchCandidate, "not a candidate");
    let r = h.engine.resolve(TENANT, m, adopt("a")).await.unwrap();
    assert_eq!(r, Resolved::Done);
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(h.fake.calls().apply, 1, "adopted, not sent again");
    let r = h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap();
    assert_eq!(r, Resolved::NotUncertain);
}

#[tokio::test]
async fn an_uncertain_delivery_is_sent_again_on_request() {
    let (h, _log, m) = ambiguous().await;
    let r = h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap();
    assert_eq!(r, Resolved::Done);
    h.engine.deliver(TENANT).await.unwrap();
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    let calls = h.fake.calls();
    assert_eq!((calls.apply, calls.locate), (2, 1), "sent again without asking");
    assert_eq!(remote(&h, "a")["title"], "renamed");
}

/// The applier lags behind a `Resend`: the outbox still shows the delivery
/// `uncertain`, and the worker sends it again at once, not at the recovery pass.
#[tokio::test(start_paused = true)]
async fn a_resend_is_sent_before_the_applier_applies_it() {
    let (h, log, m) = ambiguous().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let held = log.clone();
    h.engine.record_log(Arc::new(move |cmd: Cmd| {
        let outcome = matches!(cmd.kind, CmdKind::Outcome);
        let mut l = held.0.lock().unwrap();
        let pos = Pos(l.len() as u64 + 1);
        l.push((pos, cmd));
        if outcome {
            let _ = tx.send(tokio::time::Instant::now());
        }
        Ok(pos)
    }));
    let _worker = h.engine.start_delivery();
    let start = tokio::time::Instant::now();
    let r = h.engine.resolve(TENANT, m, Resolve::Resend).await.unwrap();
    assert_eq!(r, Resolved::Done);
    let done = rx.recv().await.unwrap();
    // Paused time moves only to a due timer: the recovery pass (15 s) did not run.
    assert!(done - start < Duration::from_secs(15), "{:?}", done - start);
    assert_eq!(states(&h, m), vec![DeliveryState::Uncertain], "nothing applied yet");
    log.apply(&h);
    assert_eq!(states(&h, m), vec![DeliveryState::Synced]);
    assert_eq!(h.fake.calls().apply, 2);
    assert_eq!(remote(&h, "a")["title"], "renamed");
}
