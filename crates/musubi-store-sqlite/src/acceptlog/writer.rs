//! The writer thread of the accept log: group commit, held commands, idle
//! flush and rotation (docs/plan/phase3.md 3.1).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

use super::format::{self, F_BATCH_END, F_WRITE_END, MAX_BATCH, MAX_BATCH_BYTES};
use super::recover::{self, Segment};
use musubi_model::store::Pos;

use super::{AcceptLogError, Event, Fed, Options, Record, Req, Shared, SyncKind, sync, write_once};

/// The last complete batch of the active segment.
#[derive(Debug, Clone, Copy)]
struct Batch {
    first: u64,
    last: u64,
    crc: u32,
}

/// Why [`Writer::wait`] returned.
enum Wake {
    Command(Req),
    /// `commit_idle` passed after a batch.
    Idle,
    /// A held command must be written now.
    Due,
    /// The log is closed and the queue empty.
    Closed,
}

pub(super) struct Writer {
    shared: Arc<Shared>,
    seg: Segment,
    /// Position the next request must carry.
    next: u64,
    feed: Option<Sender<Fed>>,
    last_batch: Option<Batch>,
    /// `C(last_batch)` is not in the file yet.
    pending_c: bool,
    dir: PathBuf,
    log_id: u64,
    segment_bytes: u64,
    segment_age: Duration,
    commit_idle: Duration,
}

impl Writer {
    pub(super) fn new(
        shared: Arc<Shared>,
        seg: Segment,
        next: u64,
        feed: Option<Sender<Fed>>,
        o: &Options,
    ) -> Self {
        Writer {
            shared,
            seg,
            next,
            feed,
            last_batch: None,
            pending_c: false,
            dir: o.dir.clone(),
            log_id: o.log_id,
            segment_bytes: o.segment_bytes,
            segment_age: o.segment_age,
            commit_idle: o.commit_idle,
        }
    }

    pub(super) fn run(mut self, rx: Receiver<Req>) -> Result<(), AcceptLogError> {
        let mut carry: Option<Req> = None;
        // Holds the commands submitted for later until something else, or
        // their time, writes them.
        let mut batch: Vec<Req> = Vec::new();
        loop {
            let mut now = false;
            let mut closed = false;
            match carry.take() {
                Some(r) => batch.push(r),
                None => match self.wait(&rx, batch.first()) {
                    Wake::Command(r) => batch.push(r),
                    Wake::Idle => {
                        self.shared.probe.point("acceptlog-idle-flush");
                        if let Err(e) = self.write_commit(SyncKind::Idle) {
                            return Err(self.fail(e, &mut batch));
                        }
                        continue;
                    }
                    Wake::Due => now = true,
                    Wake::Closed => closed = true,
                },
            }
            let mut bytes: usize = batch.iter().map(|r| r.size).sum();
            while batch.len() < MAX_BATCH {
                match rx.try_recv() {
                    Ok(r) if bytes + r.size <= MAX_BATCH_BYTES => {
                        bytes += r.size;
                        batch.push(r);
                    }
                    Ok(r) => {
                        carry = Some(r);
                        break;
                    }
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }
            let full = carry.is_some() || batch.len() == MAX_BATCH;
            if now || closed || full || batch.iter().any(|r| r.write_by.is_none()) {
                self.commit(std::mem::take(&mut batch))?;
            }
            if closed {
                break;
            }
        }
        if self.pending_c
            && let Err(e) = self.write_commit(SyncKind::Seal)
        {
            return Err(self.fail(e, &mut []));
        }
        Ok(())
    }

    /// Waits for the next thing to do while `held`, the oldest command
    /// submitted for later, is not in the file.
    fn wait(&self, rx: &Receiver<Req>, held: Option<&Req>) -> Wake {
        let idle = self.pending_c.then_some(self.commit_idle);
        let due = held
            .and_then(|r| r.write_by)
            .map(|t| t.saturating_duration_since(Instant::now()));
        if due.is_some_and(|d| d.is_zero()) {
            return Wake::Due;
        }
        let r = match idle.into_iter().chain(due).min() {
            Some(t) => rx.recv_timeout(t),
            None => rx.recv().map_err(RecvTimeoutError::from),
        };
        match r {
            Ok(r) => Wake::Command(r),
            Err(RecvTimeoutError::Disconnected) => Wake::Closed,
            Err(RecvTimeoutError::Timeout) if idle.is_some_and(|i| due.is_none_or(|d| i <= d)) => {
                Wake::Idle
            }
            Err(RecvTimeoutError::Timeout) => Wake::Due,
        }
    }

    /// Makes `batch` durable, feeds it to the applier and answers its callers.
    fn commit(&mut self, mut batch: Vec<Req>) -> Result<(), AcceptLogError> {
        if batch.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.write_batch(&batch) {
            return Err(self.fail(e, &mut batch));
        }
        let n = batch.len();
        let mut replies = Vec::with_capacity(n);
        let mut records = Vec::with_capacity(n);
        for r in batch {
            replies.push(r.reply);
            records.push(Record {
                pos: Pos(r.pos),
                cmd: r.cmd,
            });
        }
        if let Err(e) = self.feed(Fed::Batch(records)) {
            for r in &replies {
                // As below: the caller may have dropped its ticket.
                let _ = r.send(Err(e.to_string()));
            }
            return Err(self.fail(e, &mut []));
        }
        {
            let mut f = self.shared.front();
            f.acked = self.next - 1;
            self.shared.acked_cv.notify_all();
        }
        self.shared.probe.event(Event::Acked(n));
        for r in replies {
            // A dropped ticket is a caller that stopped waiting, not an error of the log.
            let _ = r.send(Ok(()));
        }
        Ok(())
    }

    /// Hands `f` to the applier; an applier that stopped stops the log too.
    fn feed(&self, f: Fed) -> Result<(), AcceptLogError> {
        match &self.feed {
            Some(tx) => tx.send(f).map_err(|_| self.shared.applier_stopped()),
            None => Ok(()),
        }
    }

    /// Stops the log on a fatal error: no more submits, the batch in hand and
    /// (by dropping the queue) every queued command get the error.
    fn fail(&self, e: AcceptLogError, batch: &mut [Req]) -> AcceptLogError {
        let msg = e.to_string();
        tracing::error!("accept log stopped: {msg}");
        {
            let mut f = self.shared.front();
            f.failed = Some(msg.clone());
            f.tx = None;
            self.shared.acked_cv.notify_all();
        }
        for r in batch {
            // As above: the caller may have dropped its ticket.
            let _ = r.reply.send(Err(msg.clone()));
        }
        e
    }

    /// The next write's `w`. A segment holds fewer than 2^21 writes (plan 3.1),
    /// so `w` never wraps; this guards it.
    fn next_w(&self) -> u32 {
        assert!(
            self.seg.w < u32::MAX,
            "write counter of a segment overflows"
        );
        self.seg.w
    }

    fn write_batch(&mut self, batch: &[Req]) -> Result<(), AcceptLogError> {
        if self.last_batch.is_some()
            && (self.seg.len >= self.segment_bytes
                || self.seg.created.elapsed() >= self.segment_age)
        {
            self.rotate()?;
        }
        let w = self.next_w();
        let seed = self.seg.seed;
        let mut buf = Vec::with_capacity(batch.iter().map(|r| r.size).sum::<usize>() + 64);
        if self.pending_c {
            let b = self.last_batch.expect("pending commit has a batch");
            format::encode_commit(&mut buf, seed, w, 0, b.first, b.last, b.crc);
        }
        let start = buf.len();
        let first = batch[0].pos;
        for (i, r) in batch.iter().enumerate() {
            assert_eq!(r.pos, self.next, "accept log positions out of order");
            self.next += 1;
            let flags = if i + 1 == batch.len() {
                F_BATCH_END | F_WRITE_END
            } else {
                0
            };
            format::encode_data(&mut buf, seed, w, flags, r.pos, first, &r.cmd);
        }
        let crc = seed.update(&buf[start..]).finish();
        let probe = &self.shared.probe;
        probe.point("acceptlog-before-write");
        write_once(&mut self.seg.file, &buf, probe)?;
        self.seg.w += 1;
        self.seg.len += buf.len() as u64;
        probe.point("acceptlog-after-write");
        sync(&self.seg.file, SyncKind::Batch, probe)?;
        probe.point("acceptlog-after-sync");
        self.last_batch = Some(Batch {
            first,
            last: self.next - 1,
            crc,
        });
        self.pending_c = true;
        Ok(())
    }

    /// Writes `C(last_batch)` on its own and syncs it.
    fn write_commit(&mut self, kind: SyncKind) -> Result<(), AcceptLogError> {
        let b = self.last_batch.expect("commit of a batch");
        let mut buf = Vec::with_capacity(format::C_LEN);
        format::encode_commit(
            &mut buf,
            self.seg.seed,
            self.next_w(),
            F_WRITE_END,
            b.first,
            b.last,
            b.crc,
        );
        let probe = &self.shared.probe;
        write_once(&mut self.seg.file, &buf, probe)?;
        self.seg.w += 1;
        self.seg.len += buf.len() as u64;
        sync(&self.seg.file, kind, probe)?;
        self.pending_c = false;
        Ok(())
    }

    /// Seals the segment and starts the next one (plan 3.1).
    fn rotate(&mut self) -> Result<(), AcceptLogError> {
        if self.pending_c {
            self.write_commit(SyncKind::Seal)?;
        }
        self.shared.probe.point("acceptlog-rotate-sealed");
        self.seg =
            recover::create_segment(&self.dir, self.log_id, self.next, false, &self.shared.probe)?;
        self.last_batch = None;
        self.feed(Fed::Rotated(self.next))
    }
}
