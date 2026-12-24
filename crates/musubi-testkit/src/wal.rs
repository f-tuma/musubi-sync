//! How much of a `main.db-wal` the node wrote ahead as zeros, told from the
//! file (<https://sqlite.org/fileformat2.html#the_write_ahead_log>).

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// The rule of `write_ahead` in `musubi-store-sqlite`: after a commit that
/// leaves less than `ROOM` behind its frames, zeros up to the next power of
/// two, and none past `KEPT`. `tests/checkpoint.rs` there holds it to this.
const ROOM: u64 = 128 << 10;
const KEPT: u64 = 4 << 20;

const HEADER: usize = 32;
const FRAME_HEADER: usize = 24;
/// The page size of SQLite, which the store leaves as it is.
const PAGE: u64 = 4096;

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("four bytes"))
}

/// Where each commit of the WAL `b` ends, up to its first frame of an earlier
/// round (other salts) or the zeros.
fn commits(b: &[u8]) -> Vec<u64> {
    let mut ends = Vec::new();
    if b.len() < HEADER {
        return ends;
    }
    let (page, salts) = (be32(b, 8) as usize, &b[16..24]);
    let mut at = HEADER;
    while let Some(f) = b.get(at..at + FRAME_HEADER)
        && &f[8..16] == salts
    {
        at += FRAME_HEADER + page;
        // The size of the database after a commit, 0 in its other frames.
        if be32(f, 4) != 0 {
            ends.push(at as u64);
        }
    }
    ends
}

/// Whether a WAL of `len` bytes can be between two writes: it is empty, or it
/// ends with a frame or with a step of the rule. Zeros on their way end with a
/// page of the file, which is neither, but for a page that ends at both.
pub fn between_writes(len: u64) -> bool {
    let frame = FRAME_HEADER as u64 + PAGE;
    let steps = 2 * ROOM..=KEPT;
    len == 0
        || len
            .checked_sub(HEADER as u64)
            .is_some_and(|frames| frames % frame == 0)
        || len.is_power_of_two() && steps.contains(&len)
}

/// The zeros written ahead while the WAL at `path` grew from `was` to `len`
/// bytes: the rest of the growth is frames. `None` if the commits in the file
/// and the rule do not lead to `len`, so the two cannot be told apart.
pub fn zeros_ahead(path: &Path, was: u64, len: u64) -> io::Result<Option<u64>> {
    if len <= was {
        return Ok(Some(0));
    }
    let mut b = Vec::new();
    File::open(path)?.take(len).read_to_end(&mut b)?;
    let (mut at, mut zeros) = (was, 0);
    for end in commits(&b).into_iter().filter(|end| *end <= len) {
        at = at.max(end);
        let to = (end + ROOM).next_power_of_two();
        // Past `len`: a commit since, whose zeros are not in the growth.
        if end + ROOM > at && end + ROOM <= KEPT && to <= len {
            zeros += to - at;
            at = to;
        }
    }
    Ok((at == len).then_some(zeros))
}

#[cfg(test)]
mod tests {
    use super::between_writes;

    #[test]
    fn zeros_on_their_way_are_not_between_writes() {
        const KIB: u64 = 1 << 10;
        let frames = 32 + 60 * (24 + 4096);
        for len in [0, 32, frames, 256 * KIB, 512 * KIB, 4096 * KIB] {
            assert!(between_writes(len), "{len}");
        }
        // Pages of a step from 1 to 2 MiB, half a frame, and past the last step.
        for len in [1028 * KIB, 1792 * KIB, 2044 * KIB, frames + 24, 8192 * KIB] {
            assert!(!between_writes(len), "{len}");
        }
    }
}
