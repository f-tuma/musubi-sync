//! Recovery on open (docs/plan/phase3.md, chapter 3.2) and segment creation.
//!
//! The writer sends write `w+1` only after the `fdatasync` of write `w`
//! returned Ok, so a valid record of a later write proves every earlier write
//! durable and its batch acknowledged. Recovery cuts only what the crash model
//! explains (one unfinished last write) and stops on everything else.
//!
//! Recovery runs in two steps: [`read`] decides everything and writes nothing,
//! [`Found::finish`] then cuts, seals and starts the new segment, so a caller
//! can check the result before the log is touched.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

use musubi_model::store::{Cmd, Pos};

#[cfg(feature = "crash-points")]
use super::TailState;
use super::format::{
    self, Body, Crc, CrcIndex, F_WRITE_END, HEADER_LEN, Header, HeaderRead, MAX_BATCH, TAIL_MAX,
};
use super::{
    AcceptLogError, Event, Probe, SyncKind, random_id, segment_path, sync, sync_dir, write_once,
};

/// A data record of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Its position.
    pub pos: Pos,
    /// The command.
    pub cmd: Cmd,
}

/// The segment the writer appends to.
pub(super) struct Segment {
    pub file: File,
    pub seed: Crc,
    /// The next write's `w`.
    pub w: u32,
    pub len: u64,
    pub created: Instant,
}

/// What [`read`] found.
pub(super) struct Found {
    /// Last position in the log (`first_pos - 1` of an empty log).
    pub head: u64,
    /// First position and path of every kept segment, oldest first; the new
    /// segment of [`Found::finish`] is not in it.
    pub segments: Vec<(u64, PathBuf)>,
    tail: Tail,
    #[cfg(feature = "crash-points")]
    state: TailState,
}

/// What [`Found::finish`] does to the last segment.
enum Tail {
    /// Nothing: no segment, or the last one is sealed already.
    Keep,
    /// It holds no complete batch (or a torn header): the new segment takes
    /// its name and replaces it atomically.
    Replace,
    /// Cut it to `k` bytes (from `len`) and append the sealing `commit`.
    Seal {
        path: PathBuf,
        k: u64,
        len: u64,
        commit: Vec<u8>,
    },
}

pub(super) struct Recovered {
    /// Last position in the log (`first_pos - 1` of an empty log).
    pub head: u64,
    pub segments: Vec<(u64, PathBuf)>,
    /// The new segment, durable, empty.
    pub active: Segment,
}

/// Creates segment `seg-<first_pos>` with a new `seg_id`: header, `fdatasync`,
/// `fsync` of the directory, before any record goes in. With `replace` an
/// existing segment of that name is replaced: the header goes to
/// `<name>.tmp` first and is renamed over it once durable, so a crash leaves
/// either segment and never none (plan 3.3: the newest segment is never
/// deleted).
pub(super) fn create_segment(
    dir: &Path,
    log_id: u64,
    first_pos: u64,
    replace: bool,
    probe: &Probe,
) -> Result<Segment, AcceptLogError> {
    let h = Header {
        log_id,
        seg_id: random_id()?,
        first_pos,
    };
    let path = segment_path(dir, first_pos);
    let tmp = path.with_extension("log.tmp");
    let mut file = if replace {
        // A `.tmp` left by a crash here is overwritten.
        File::options()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)?
    } else {
        File::options().create_new(true).append(true).open(&path)?
    };
    write_once(&mut file, &format::encode_header(h), probe)?;
    sync(&file, SyncKind::Header, probe)?;
    if replace {
        probe.point("acceptlog-segment-replace");
        std::fs::rename(&tmp, &path)?;
    }
    probe.point("acceptlog-segment-created");
    sync_dir(dir, probe)?;
    Ok(Segment {
        file,
        seed: Crc::seeded(h.log_id, h.seg_id),
        w: 0,
        len: HEADER_LEN as u64,
        created: Instant::now(),
    })
}

/// The `log_id` in the header of the oldest segment of `dir`; `None` without
/// segments. A bad header is an error (restore reads it, plan 3.5), except a
/// torn header with nothing behind it on the only segment: recovery replaces
/// that segment and checks no id there (see [`read`]), so a new id is
/// returned for it.
pub(super) fn log_id_of(dir: &Path) -> Result<Option<u64>, AcceptLogError> {
    let segs = list_segments(dir)?;
    let Some((_, path)) = segs.first().cloned() else {
        return Ok(None);
    };
    let b = std::fs::read(&path)?;
    match format::decode_header(&b) {
        HeaderRead::Valid(h) => Ok(Some(h.log_id)),
        HeaderRead::Torn if segs.len() == 1 && b.len() <= HEADER_LEN => Ok(Some(random_id()?)),
        HeaderRead::Version(version) => Err(AcceptLogError::Version {
            segment: path,
            version,
        }),
        HeaderRead::Torn => Err(AcceptLogError::DamagedSegment {
            segment: path,
            offset: 0,
            what: "bad segment header".into(),
        }),
    }
}

/// Segments of `dir` by first position; a missing directory has none.
pub(crate) fn list_segments(dir: &Path) -> Result<Vec<(u64, PathBuf)>, AcceptLogError> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e.into()),
    };
    let mut segs = vec![];
    for e in rd {
        let e = e?;
        let name = e.file_name();
        let Some(mid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("seg-"))
            .and_then(|n| n.strip_suffix(".log"))
        else {
            continue;
        };
        let pos = mid.parse().map_err(|_| AcceptLogError::DamagedSegment {
            segment: e.path(),
            offset: 0,
            what: "segment name without a position".into(),
        })?;
        segs.push((pos, e.path()));
    }
    segs.sort();
    Ok(segs)
}

/// The last complete batch found by [`scan`].
#[derive(Debug, Clone, Copy)]
struct ScanBatch {
    first: u64,
    last: u64,
    /// Byte range of its records.
    start: usize,
    end: usize,
    /// The write it is in.
    w: u32,
    /// A valid `C` of it follows.
    committed: bool,
    /// That `C` ends its write: an idle flush or a seal.
    #[cfg(feature = "crash-points")]
    commit_alone: bool,
}

/// A segment read from its header up to the first place `o` where a record
/// does not decode or does not continue the ones before it.
#[derive(Debug)]
struct Scan {
    records: Vec<Record>,
    /// Records up to the last `batch_end`.
    kept: usize,
    /// Offset right after the last `batch_end` record (the header end if none).
    k: usize,
    o: usize,
    batch: Option<ScanBatch>,
    /// `w` and `write_end` of the last valid record before `o`.
    last: Option<(u32, bool)>,
    /// Position of the last valid data record before `o`.
    last_pos: u64,
    /// The last valid record is a standalone `C` of the last batch.
    sealed: bool,
}

/// Reads the records of segment `b`. `Err((offset, what))` is a `C` whose
/// batch does not match: `C(N)` is written only after the `fdatasync` of
/// batch N, so the batch was acknowledged and is damaged.
fn scan(b: &[u8], seed: Crc, first_pos: u64) -> Result<Scan, (usize, String)> {
    let mut s = Scan {
        records: vec![],
        kept: 0,
        k: HEADER_LEN,
        o: HEADER_LEN,
        batch: None,
        last: None,
        last_pos: first_pos - 1,
        sealed: false,
    };
    // First position, start offset and record count of the open batch.
    let mut open: Option<(u64, usize, usize)> = None;
    let mut at = HEADER_LEN;
    while let Some(r) = format::decode(b, at, seed) {
        let want_w = match s.last {
            None => Some(0),
            Some((w, true)) => w.checked_add(1),
            Some((w, false)) => Some(w),
        };
        if want_w != Some(r.w) {
            break;
        }
        match r.body {
            Body::Data { pos, first, cmd } => {
                let (bfirst, start, count) = open.unwrap_or((pos, at, 0));
                // Only a batch's last record ends a write, and it always does.
                if pos != s.last_pos + 1
                    || first != bfirst
                    || count + 1 > MAX_BATCH
                    || r.batch_end != r.write_end
                {
                    break;
                }
                s.records.push(Record { pos: Pos(pos), cmd });
                s.last_pos = pos;
                if r.batch_end {
                    s.batch = Some(ScanBatch {
                        first,
                        last: pos,
                        start,
                        end: at + r.len,
                        w: r.w,
                        committed: false,
                        #[cfg(feature = "crash-points")]
                        commit_alone: false,
                    });
                    (s.kept, s.k, open) = (s.records.len(), at + r.len, None);
                } else {
                    open = Some((bfirst, start, count + 1));
                }
                s.sealed = false;
            }
            Body::Commit { first, last, crc } => {
                let Some(bt) = s
                    .batch
                    .as_mut()
                    .filter(|bt| open.is_none() && !bt.committed)
                else {
                    break;
                };
                if (bt.first, bt.last) != (first, last)
                    || seed.update(&b[bt.start..bt.end]).finish() != crc
                {
                    return Err((
                        at,
                        format!(
                            "commit record of positions {first}..={last} does not match batch {}..={}",
                            bt.first, bt.last
                        ),
                    ));
                }
                bt.committed = true;
                #[cfg(feature = "crash-points")]
                {
                    bt.commit_alone = r.write_end;
                }
                s.sealed = r.write_end;
            }
        }
        s.last = Some((r.w, r.write_end));
        at += r.len;
    }
    s.o = at;
    Ok(s)
}

/// Offset of a valid record of a write later than `w_d` at or after `from`,
/// with a position above `last_pos`. Tries every byte offset; [`CrcIndex`]
/// keeps each try O(1) in the claimed record length.
fn later_write(b: &[u8], from: usize, seed: Crc, w_d: u32, last_pos: u64) -> Option<usize> {
    let tail = CrcIndex::new(&b[from..], seed);
    (0..b.len() - from).find_map(|at| {
        tail.decode(at).filter(|r| {
            r.w > w_d
                && match r.body {
                    Body::Data { pos, .. } => pos > last_pos,
                    Body::Commit { last, .. } => last > last_pos,
                }
        })?;
        Some(from + at)
    })
}

/// Checks the header of the segment at `path`, named after `name_pos`.
fn check_header(path: &Path, name_pos: u64, h: Header, log_id: u64) -> Result<(), AcceptLogError> {
    if h.log_id != log_id {
        return Err(AcceptLogError::ForeignLog {
            segment: path.to_owned(),
            found: h.log_id,
            expected: log_id,
        });
    }
    if h.first_pos != name_pos || h.first_pos == 0 {
        return Err(AcceptLogError::DamagedSegment {
            segment: path.to_owned(),
            offset: 0,
            what: "header position differs from the segment name".into(),
        });
    }
    Ok(())
}

/// Scans a segment that must be whole and sealed: any but the last one.
fn scan_sealed(path: &Path, b: &[u8], h: Header) -> Result<Scan, AcceptLogError> {
    let damaged = |offset: usize, what: String| AcceptLogError::DamagedSegment {
        segment: path.to_owned(),
        offset: offset as u64,
        what,
    };
    let s = scan(b, Crc::seeded(h.log_id, h.seg_id), h.first_pos)
        .map_err(|(o, what)| damaged(o, what))?;
    if s.o != b.len() || !s.sealed || s.kept != s.records.len() {
        return Err(damaged(
            s.o,
            "segment is not sealed by a commit record".into(),
        ));
    }
    Ok(s)
}

/// The records of a segment [`Found::finish`] left behind, all sealed: the
/// replay reads them again, one segment at a time, with every check.
pub(super) fn read_sealed(
    path: &Path,
    log_id: u64,
    first_pos: u64,
) -> Result<Vec<Record>, AcceptLogError> {
    let b = std::fs::read(path)?;
    let HeaderRead::Valid(h) = format::decode_header(&b) else {
        return Err(AcceptLogError::DamagedSegment {
            segment: path.to_owned(),
            offset: 0,
            what: "bad segment header".into(),
        });
    };
    check_header(path, first_pos, h, log_id)?;
    Ok(scan_sealed(path, &b, h)?.records)
}

/// Reads the log in `dir` (plan 3.2) and decides what recovery cuts and
/// seals. Writes nothing. `visit` gets the records recovery keeps, in order,
/// with the first position of their segment, once that segment is checked; a
/// later segment may still fail. One segment is in memory at a time.
pub(super) fn read(
    dir: &Path,
    log_id: u64,
    first_pos: u64,
    visit: &mut dyn FnMut(u64, Record),
) -> Result<Found, AcceptLogError> {
    assert!(first_pos >= 1, "positions start at 1");
    let segs = list_segments(dir)?;
    let mut head = first_pos - 1;
    let mut expect: Option<u64> = None;
    let mut tail = Tail::Keep;
    #[cfg(feature = "crash-points")]
    let mut state = TailState::Sealed;
    let mut kept = vec![];
    for (i, (name_pos, path)) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        let damaged = |offset: usize, what: &str| AcceptLogError::DamagedSegment {
            segment: path.clone(),
            offset: offset as u64,
            what: what.into(),
        };
        let b = std::fs::read(path)?;
        let h = match format::decode_header(&b) {
            HeaderRead::Valid(h) => h,
            HeaderRead::Version(version) => {
                return Err(AcceptLogError::Version {
                    segment: path.clone(),
                    version,
                });
            }
            // The header is synced before the first record: a torn last header
            // has nothing behind it, and its name still gives its position.
            HeaderRead::Torn if last && b.len() <= HEADER_LEN && *name_pos > 0 => {
                if let Some(e) = expect.filter(|e| e != name_pos) {
                    return Err(AcceptLogError::Gap {
                        segment: path.clone(),
                        found: *name_pos,
                        expected: e,
                    });
                }
                head = name_pos - 1;
                tail = Tail::Replace;
                #[cfg(feature = "crash-points")]
                {
                    state = TailState::TornHeader;
                }
                break;
            }
            HeaderRead::Torn => return Err(damaged(0, "bad segment header")),
        };
        check_header(path, *name_pos, h, log_id)?;
        match expect {
            Some(e) if h.first_pos != e => {
                return Err(AcceptLogError::Gap {
                    segment: path.clone(),
                    found: h.first_pos,
                    expected: e,
                });
            }
            Some(_) => {}
            None => head = h.first_pos - 1,
        }
        if !last {
            let s = scan_sealed(path, &b, h)?;
            head = s.last_pos;
            s.records.into_iter().for_each(|r| visit(h.first_pos, r));
            expect = Some(head + 1);
            kept.push((h.first_pos, path.clone()));
            continue;
        }
        let seed = Crc::seeded(h.log_id, h.seg_id);
        let acked = |offset: usize, what: String| AcceptLogError::DamagedAckedBatch {
            segment: path.clone(),
            offset: offset as u64,
            what,
        };
        let s = scan(&b, seed, h.first_pos).map_err(|(o, what)| acked(o, what))?;
        let torn = b.len() - s.k;
        if torn > TAIL_MAX {
            return Err(AcceptLogError::TailTooLong {
                segment: path.clone(),
                bytes: torn as u64,
            });
        }
        if s.o < b.len() {
            let w_d = match s.last {
                None => 0,
                Some((w, end)) => w.saturating_add(u32::from(end)),
            };
            if let Some(at) = later_write(&b, s.o, seed, w_d, s.last_pos) {
                return Err(acked(
                    s.o,
                    format!("bad record before a valid record of a later write at offset {at}"),
                ));
            }
        }
        let Some(batch) = s.batch else {
            // No complete batch: nothing in it was ever acknowledged.
            tail = Tail::Replace;
            #[cfg(feature = "crash-points")]
            {
                state = TailState::NoBatch;
            }
            break;
        };
        #[cfg(feature = "crash-points")]
        let clean = s.o == b.len() && s.kept == s.records.len();
        #[cfg(feature = "crash-points")]
        {
            state = match (batch.committed, batch.commit_alone) {
                (false, _) if s.k == b.len() => TailState::NoCommit,
                (false, _) => TailState::TornAfterBatch,
                (true, true) if clean => TailState::Sealed,
                (true, true) => TailState::CommitThenTornWrite,
                (true, false) => TailState::CommitThenPartialBatch,
            };
        }
        let kept_records = s.records.into_iter().take(s.kept);
        kept_records.for_each(|r| visit(h.first_pos, r));
        head = batch.last;
        let mut commit = Vec::with_capacity(format::C_LEN);
        let crc = seed.update(&b[batch.start..batch.end]).finish();
        format::encode_commit(
            &mut commit,
            seed,
            batch.w + 1,
            F_WRITE_END,
            batch.first,
            batch.last,
            crc,
        );
        tail = Tail::Seal {
            path: path.clone(),
            k: s.k as u64,
            len: b.len() as u64,
            commit,
        };
        kept.push((h.first_pos, path.clone()));
    }
    Ok(Found {
        head,
        segments: kept,
        tail,
        #[cfg(feature = "crash-points")]
        state,
    })
}

impl Found {
    /// Cuts and seals the last segment as [`read`] decided and starts the new
    /// segment at `head + 1`, all durable.
    pub(super) fn finish(
        self,
        dir: &Path,
        log_id: u64,
        probe: &Probe,
    ) -> Result<Recovered, AcceptLogError> {
        #[cfg(feature = "crash-points")]
        probe.event(Event::Tail(self.state));
        if let Tail::Seal {
            path,
            k,
            len,
            commit,
        } = &self.tail
        {
            let mut f = File::options().append(true).open(path)?;
            if k < len {
                f.set_len(*k)?;
                probe.event(Event::Truncate);
            }
            probe.point("acceptlog-recover-cut");
            // Seal: the kept tail, possibly only in the page cache after `kill -9`, becomes durable here.
            write_once(&mut f, commit, probe)?;
            sync(&f, SyncKind::Seal, probe)?;
        }
        let replace = matches!(self.tail, Tail::Replace);
        let active = create_segment(dir, log_id, self.head + 1, replace, probe)?;
        let mut segments = self.segments;
        segments.push((self.head + 1, segment_path(dir, self.head + 1)));
        Ok(Recovered {
            head: self.head,
            segments,
            active,
        })
    }
}
