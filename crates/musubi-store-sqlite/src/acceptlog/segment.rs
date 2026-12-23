//! The segment the writer appends to: its creation and the room behind its
//! records (docs/plan/phase3.md 3.1).

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::Instant;

use rustix::fs::{FsWord, statfs};

use super::format::{self, Crc, HEADER_LEN, Header, TAIL_MAX};
use super::{AcceptLogError, Probe, SyncKind, random_id, segment_path, sync, sync_dir, write_once};

/// Zeros the active segment gets behind its last record on ext4 and XFS: a
/// write that overwrites them waits for one flush of the disk, one that makes
/// the file longer for two.
pub const ROOM: u64 = 1 << 20;
// Zeros alone are never more than recovery accepts after the cut point.
const _: () = assert!(ROOM + format::C_LEN as u64 <= TAIL_MAX as u64);

/// The room of a segment in `dir` unless [`super::Options::room`] sets it. Only
/// file systems measured to overwrite in place get any: btrfs writes to a new
/// place and flushes twice either way.
pub(super) fn room_on(dir: &Path) -> io::Result<u64> {
    const EXT4: FsWord = 0xEF53;
    const XFS: FsWord = 0x5846_5342;
    Ok(match statfs(dir)?.f_type {
        EXT4 | XFS => ROOM,
        _ => 0,
    })
}

pub(super) struct Segment {
    pub file: File,
    pub seed: Crc,
    /// The next write's `w`.
    pub w: u32,
    /// Where its records end and the next write goes.
    pub len: u64,
    /// The file's length: zeros from `len` on.
    size: u64,
    /// Zeros to keep behind the records; 0 for none.
    room: u64,
    pub created: Instant,
}

impl Segment {
    /// Appends one write, not yet synced.
    pub(super) fn append(&mut self, buf: &[u8], probe: &Probe) -> io::Result<()> {
        write_once(&self.file, buf, self.len, probe)?;
        self.w += 1;
        self.len += buf.len() as u64;
        self.size = self.size.max(self.len);
        Ok(())
    }

    /// Less than half of the room is left.
    pub(super) fn room_short(&self) -> bool {
        self.size - self.len < self.room / 2
    }

    /// Fills the room up with zeros, not yet synced; false if the file is as it
    /// was. The zeros are written, not only reserved: the first write to a
    /// reserved block changes the file's metadata, which costs the flush they
    /// save. A full disk is no error, as every record so far is durable: the
    /// segment goes on without room, and gives back what it got of it.
    pub(super) fn add_room(&mut self, probe: &Probe) -> io::Result<bool> {
        let to = self.len + self.room;
        if to <= self.size {
            return Ok(false);
        }
        let zeros = vec![0; usize::try_from(to - self.size).map_err(io::Error::other)?];
        let r = match probe.disk_full() {
            None => self.file.write_all_at(&zeros, self.size),
            Some(n) => (self.file.write_all_at(&zeros[..n], self.size))
                .and(Err(io::ErrorKind::StorageFull.into())),
        };
        match r {
            Ok(()) => {
                self.size = to;
                Ok(true)
            }
            Err(e) if disk_full(&e) => {
                tracing::warn!("accept log: no room added, writes are slower: {e}");
                self.file.set_len(self.size)?;
                self.room = 0;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Cuts the room off; false if there was none.
    pub(super) fn cut_room(&mut self) -> io::Result<bool> {
        let cut = self.len < self.size;
        if cut {
            self.file.set_len(self.len)?;
            self.size = self.len;
        }
        Ok(cut)
    }
}

fn disk_full(e: &io::Error) -> bool {
    use io::ErrorKind::{QuotaExceeded, StorageFull};
    matches!(e.kind(), StorageFull | QuotaExceeded)
}

/// Creates segment `seg-<first_pos>` with a new `seg_id`: header and `room`,
/// `fdatasync`, `fsync` of the directory, before any record goes in. It is
/// written as `<name>.tmp` and renamed once durable, so a segment has its whole
/// header whatever a power loss leaves of the zeros. With `replace` an existing
/// segment of that name is replaced: a crash leaves either segment and never
/// none (plan 3.3: the newest segment is never deleted).
pub(super) fn create_segment(
    dir: &Path,
    log_id: u64,
    first_pos: u64,
    replace: bool,
    room: u64,
    probe: &Probe,
) -> Result<Segment, AcceptLogError> {
    let h = Header {
        log_id,
        seg_id: random_id()?,
        first_pos,
    };
    let path = segment_path(dir, first_pos);
    if !replace && path.try_exists()? {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
    }
    let tmp = path.with_extension("log.tmp");
    // A `.tmp` left by a crash here is overwritten, or removed by the next recovery.
    let file = File::options()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)?;
    write_once(&file, &format::encode_header(h), 0, probe)?;
    let mut seg = Segment {
        file,
        seed: Crc::seeded(h.log_id, h.seg_id),
        w: 0,
        len: HEADER_LEN as u64,
        size: HEADER_LEN as u64,
        room,
        created: Instant::now(),
    };
    seg.add_room(probe)?;
    sync(&seg.file, SyncKind::Header, probe)?;
    probe.point("acceptlog-segment-replace");
    std::fs::rename(&tmp, &path)?;
    probe.point("acceptlog-segment-created");
    sync_dir(dir, probe)?;
    Ok(seg)
}

/// Removes every `seg-<position>.log.tmp` of `dir`: a crash in [`create_segment`]
/// left it, and after a restore no segment of that position may come again.
/// Not synced: one that comes back in a power loss is removed the next time.
pub(super) fn remove_unfinished(dir: &Path) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        let pos = (name.to_str())
            .and_then(|n| n.strip_prefix("seg-"))
            .and_then(|n| n.strip_suffix(".log.tmp"));
        if pos.is_some_and(|p| p.parse::<u64>().is_ok()) {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}
