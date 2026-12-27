// The accept log the write cases run on, and what they read back. Used by the
// property test of `musubi-syncd` too, as the engine may not see a codec.

use musubi_engine::{EngineError, Proposal, RecordLog, Submitted};
use musubi_model::MutationError;
use musubi_model::placement::Delivery;
use musubi_model::store::{
    AcceptBody, Cmd, CmdKind, DeliveryState, EntityView, Include, MutationOp, OutcomeBody, Pos, SentBody,
};

/// The accept log of one tenant: records in position order.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<(Pos, Cmd)>>>);

impl Log {
    /// A submit function for [`Engine::accept`]: takes the body and appends.
    fn submit(
        &self,
    ) -> impl FnOnce(musubi_engine::Body<'_>) -> Result<Submitted<EngineError>, EngineError>
    + Send
    + 'static {
        let log = self.0.clone();
        move |body| {
            let body = body()?;
            let mut l = log.lock().unwrap();
            let pos = Pos(l.len() as u64 + 1);
            l.push((
                pos,
                Cmd {
                    tenant: TENANT,
                    kind: CmdKind::Accept {
                        idem_key: format!("k{}", pos.0),
                        request_hash: [0; 32],
                    },
                    body,
                },
            ));
            Ok(Submitted::New {
                pos,
                wait: Box::new(|| Ok(())),
            })
        }
    }

    /// Appends a `Sent` for every due delivery of `h`.
    fn sent(&self, h: &H) {
        let mut l = self.0.lock().unwrap();
        for d in h.store().due_deliveries(100).unwrap() {
            let pos = Pos(l.len() as u64 + 1);
            let body = SentBody {
                mutation: d.mutation,
                placement: d.placement,
                at: h.clock_now(),
                write: None,
            };
            l.push((
                pos,
                Cmd {
                    tenant: TENANT,
                    kind: CmdKind::Sent,
                    body: body.encode().unwrap(),
                },
            ));
        }
    }

    /// Appends an outcome `state` for every due delivery of `h`, after a
    /// `Sent` for a pending one (only a failure may skip it).
    fn outcome(&self, h: &H, state: DeliveryState) {
        if state != DeliveryState::Failed
            && h.store().due_deliveries(100).unwrap().iter().any(|d| d.state == DeliveryState::Pending)
        {
            self.sent(h);
        }
        let mut l = self.0.lock().unwrap();
        for d in h.store().due_deliveries(100).unwrap() {
            let pos = Pos(l.len() as u64 + 1);
            let body = OutcomeBody {
                mutation: d.mutation,
                placement: d.placement,
                state,
                outcome: None,
            };
            l.push((
                pos,
                Cmd {
                    tenant: TENANT,
                    kind: CmdKind::Outcome,
                    body: body.encode().unwrap(),
                },
            ));
        }
    }

    /// Applies every record to the tenant's outbox, as the applier does.
    fn apply(&self, h: &H) {
        let l = self.0.lock().unwrap();
        let recs: Vec<(Pos, &Cmd)> = l.iter().map(|(p, c)| (*p, c)).collect();
        h.outbox.lock().unwrap().apply(TENANT, &recs).unwrap();
    }
}

/// The entity as `main.db` has it, placements included.
fn stored(h: &H, e: EntityId) -> EntityView {
    h.store()
        .entity(
            e,
            Include {
                placements: true,
                raw: false,
            },
        )
        .unwrap()
        .unwrap()
}

/// A record log appending to `log` and applying each record at once.
fn records(log: &Log, h: &H) -> RecordLog {
    let (log, outbox) = (log.0.clone(), h.outbox.clone());
    Arc::new(move |cmd: Cmd, _| {
        let mut l = log.lock().unwrap();
        let pos = Pos(l.len() as u64 + 1);
        outbox
            .lock()
            .unwrap()
            .apply(TENANT, &[(pos, &cmd)])
            .map_err(EngineError::Store)?;
        l.push((pos, cmd));
        Ok(pos)
    })
}

fn states(h: &H, m: Pos) -> Vec<DeliveryState> {
    h.store().deliveries_of(m).unwrap().into_iter().map(|d| d.state).collect()
}

fn delivery(h: &H, e: EntityId) -> Delivery {
    stored(h, e).placements[0].delivery
}

/// The `reason` of the last outcome recorded for `m`.
fn reason(log: &Log, m: Pos) -> Option<String> {
    let l = log.0.lock().unwrap();
    let o = l
        .iter()
        .rev()
        .filter(|(_, c)| c.kind == CmdKind::Outcome)
        .map(|(_, c)| OutcomeBody::decode(&c.body).unwrap())
        .find(|o| o.mutation == m)?;
    let v: serde_json::Value = serde_json::from_str(o.outcome?.get()).unwrap();
    v["reason"].as_str().map(str::to_owned)
}
