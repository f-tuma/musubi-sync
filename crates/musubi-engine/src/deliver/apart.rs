//! The changed occurrences of a series the provider keeps as objects of their
//! own ([`crate::exceptions`]), as the delivery of the series meets them.

use musubi_model::store::{DeliveryState, ExceptionState, ItemState};
use musubi_model::write::WriteRequest;
use musubi_model::{RemoteKey, RemoteObject, Storage, SyncError, TenantStore};

use super::{Cx, LAGS, Ready, Step, page};
use crate::asof::{self, AsOf};
use crate::{Engine, EngineError, blocking, exceptions, ingest, project};

impl<S: Storage + 'static> Engine<S> {
    /// The exceptions `objects`, read for the stored items `known`, come in
    /// and leave their series; `false` while an edit of the series is not
    /// projected.
    pub(super) async fn take_over(
        &self,
        r: &Ready<'_>,
        cx: &Cx,
        objects: Vec<RemoteObject>,
        known: Vec<ItemState>,
    ) -> Result<bool, EngineError> {
        if objects.is_empty() {
            return Ok(true);
        }
        let asof = AsOf::known(&known);
        let (codecs, index) = (cx.codecs, self.index());
        let (upserts, unchanged) =
            blocking(move || Ok(ingest::prepare(objects, known, &codecs, index))).await?;
        let w = page(r.col.id, upserts, unchanged, Vec::new());
        let done = self.try_commit_page(r.tenant, cx, r.col, w, asof).await?;
        Ok(done.is_some())
    }

    /// Before `next` goes out (`None`: nothing to write): the occurrences an
    /// earlier write of the series made exceptions at the provider, without
    /// its answer reaching us, and `next` has not or otherwise, leave the
    /// series first. Else `next` would meet our own write as an edit of
    /// someone else, or leave it there unseen. `None` without such a one;
    /// else the step the rows take, known not to be sent.
    pub(super) async fn earlier(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        next: Option<&WriteRequest>,
    ) -> Result<Option<Step>, EngineError> {
        let Some(ex) = r.codecs.exceptions.filter(|_| !r.t.entity.tombstone) else {
            return Ok(None);
        };
        let next = next.map(ex.of).unwrap_or_default();
        let (p, col, codecs) = (r.p, r.col.id, r.codecs);
        let (rows, known) = self
            .read(r.tenant, move |s| {
                let mut rows = exceptions::rows(s, col, &codecs)?;
                rows.retain(|x| x.placement == p && exceptions::open(x, &next));
                let keys: Vec<RemoteKey> = rows.iter().map(|x| x.key.clone()).collect();
                Ok((rows, s.items_by_remote(col, &keys)?))
            })
            .await?;
        if rows.is_empty() {
            return Ok(None);
        }
        let refs = asof::refs(r.col, rows.iter().map(|x| x.key.clone()));
        let mut objects = match self.read_applied(r, cx, refs).await {
            Ok(v) => v,
            Err(e) => {
                let step = self.provider_error(r.tenant, r.p, r.t, &r.rec, r.rev, e, true);
                return step.await.map(Some);
            }
        };
        objects.retain(|o| {
            let mut of = rows.iter().filter(|x| x.key == o.key);
            of.any(|x| x.state == ExceptionState::Written || (ex.holds)(&o.raw, &x.wanted))
        });
        if objects.is_empty() {
            return Ok(None);
        }
        let keys = objects.iter().map(|o| o.key.clone()).collect();
        if !self.take_over(r, cx, objects, known).await? {
            return Ok(Some(Step::Wait));
        }
        self.taken(r, keys).await.map(Some)
    }

    /// The step after the exceptions `keys` came in: the entity is diffed
    /// anew without their occurrences; one still in the series was read from
    /// before a state we have, and a round now would only repeat it.
    pub(super) async fn taken(
        &self,
        r: &Ready<'_>,
        keys: Vec<RemoteKey>,
    ) -> Result<Step, EngineError> {
        let (p, col, codecs) = (r.p, r.col.id, r.codecs);
        let open = self
            .read(r.tenant, move |s| {
                let rows = exceptions::rows(s, col, &codecs)?;
                let mut rows = rows.iter().filter(|x| x.placement == p);
                Ok(rows.any(|x| keys.contains(&x.key) && exceptions::open(x, &[])))
            })
            .await?;
        if !open {
            return Ok(Step::Done);
        }
        if self.failures(r.tenant, r.p) >= LAGS {
            return self.merge_rounds(r.tenant, r.p, r.t).await;
        }
        let e = "an exception of the series was read in an older state".into();
        Ok(Step::Down(SyncError::Transient(e).into()))
    }

    /// The provider refused the write, perhaps one of several occurrences
    /// after it took others: those are handed over first ([`Engine::earlier`])
    /// and the mutations it holds in full are delivered, the others refused.
    pub(super) async fn on_rejected(
        &self,
        r: &Ready<'_>,
        cx: &mut Cx,
        reason: &str,
        msg: Option<String>,
    ) -> Result<Step, EngineError> {
        let (tenant, p, t) = (r.tenant, r.p, r.t);
        let step = self.earlier(r, cx, None).await?;
        if let Some(step) = step {
            self.forget(tenant, p, &t.rows);
            return Ok(step);
        }
        let held = match r.codecs.exceptions {
            Some(_) => {
                let (e, item, codecs) = (t.entity.id, r.item.clone(), r.codecs);
                let index = self.index();
                self.read(tenant, move |s| {
                    project::delivered(s, e, &item, &codecs, index)
                })
                .await?
            }
            None => Vec::new(),
        };
        let rows = t.rows.iter().cloned();
        let (held, rest): (Vec<_>, Vec<_>) = rows.partition(|x| held.contains(&x.mutation));
        self.settle(tenant, p, &held, DeliveryState::Synced, None)
            .await?;
        if rest.is_empty() {
            return Ok(Step::Done);
        }
        self.reject(tenant, p, &t.with(rest), reason, msg).await
    }
}
