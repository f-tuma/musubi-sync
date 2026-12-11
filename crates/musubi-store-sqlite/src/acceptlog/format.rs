//! On-disk format of the accept log (docs/plan/phase3.md, chapter 3.1).
//!
//! All integers are little-endian.
//!
//! Segment header, [`HEADER_LEN`] bytes: magic, format version (u32), `log_id`
//! (u64), `seg_id` (u64), `first_pos` (u64), CRC-32 of the preceding 36 bytes.
//!
//! Record: payload length (u32), CRC (u32), type (u8: 1 data, 2 commit),
//! flags (u8: bit 0 `batch_end`, bit 1 `write_end`), `w` (u32, the write it
//! belongs to within the segment), payload. The CRC starts from the segment's
//! seed ([`Crc::seeded`], from `log_id` and `seg_id`) and covers length, type,
//! flags, `w` and payload, so a record of another log or segment never passes.
//!
//! Data payload: position (u64), first position of its batch (u64), tenant
//! (16 bytes), command kind (u8: 0 accept, 1 sent, 2 outcome), idempotency key
//! length (u16) and key, the 32-byte request hash (accept only), body (rest).
//!
//! Commit payload `C(N)`: first and last position of batch N (u64 each) and the
//! CRC (same seed) of every byte of batch N's records in the file.

use musubi_model::TenantId;
use musubi_model::store::{Cmd, CmdKind, MAX_CMD_BODY};

pub(super) const MAGIC: [u8; 8] = *b"MUSUBIAL";
pub(super) const VERSION: u32 = 1;
pub(super) const HEADER_LEN: usize = 40;

/// Record header: length, CRC, type, flags, `w`.
pub(super) const REC_HDR: usize = 14;
const COMMIT_PAYLOAD: usize = 20;
/// Length of a commit record.
pub(super) const C_LEN: usize = REC_HDR + COMMIT_PAYLOAD;
const MIN_DATA: usize = 8 + 8 + 16 + 1 + 2;

/// Most records in a batch (as the spike).
pub(super) const MAX_BATCH: usize = 256;
/// Most bytes of a batch's records. A record that would exceed it opens a new
/// batch; a single larger record is refused.
pub(super) const MAX_BATCH_BYTES: usize = 4 << 20;
// Every body up to `MAX_CMD_BODY` fits one record, whatever its kind and key.
const _: () =
    assert!(REC_HDR + MIN_DATA + 32 + u16::MAX as usize + MAX_CMD_BODY <= MAX_BATCH_BYTES);
/// Largest single write: a commit record and one full batch.
pub(super) const MAX_WRITE: usize = C_LEN + MAX_BATCH_BYTES;
/// Most bytes recovery accepts after the cut point (plan 3.2, step 4): one
/// unfinished write and at most one durable commit record before it.
pub(super) const TAIL_MAX: usize = MAX_WRITE + C_LEN;

const T_DATA: u8 = 1;
const T_COMMIT: u8 = 2;
pub(super) const F_BATCH_END: u8 = 1;
pub(super) const F_WRITE_END: u8 = 2;

const fn tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut s = 1;
        while s < 8 {
            t[s][i] = (t[s - 1][i] >> 8) ^ t[0][(t[s - 1][i] & 0xFF) as usize];
            s += 1;
        }
        i += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = tables();

/// The CRC-32 polynomial, reflected.
const POLY: u32 = 0xEDB8_8320;

#[cfg(test)]
thread_local! {
    /// Bytes this thread fed through a CRC, for tests that bound recovery's work.
    pub(super) static CRC_BYTES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_crc_bytes(n: usize) {
    CRC_BYTES.with(|c| c.set(c.get() + n as u64));
}

/// CRC-32 (IEEE, the spike's polynomial), slice-by-8.
#[derive(Clone, Copy, Debug)]
pub(super) struct Crc(u32);

impl Crc {
    pub(super) fn new() -> Self {
        Crc(!0)
    }

    /// The starting state of every record CRC in segment `seg_id` of log `log_id`.
    pub(super) fn seeded(log_id: u64, seg_id: u64) -> Self {
        Crc::new()
            .update(&log_id.to_le_bytes())
            .update(&seg_id.to_le_bytes())
    }

    pub(super) fn update(self, b: &[u8]) -> Self {
        #[cfg(test)]
        count_crc_bytes(b.len());
        let t = &TABLES;
        let mut c = self.0;
        let (chunks, rest) = b.as_chunks::<8>();
        for ch in chunks {
            let lo = c ^ u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
            let hi = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
            c = t[7][(lo & 0xFF) as usize]
                ^ t[6][((lo >> 8) & 0xFF) as usize]
                ^ t[5][((lo >> 16) & 0xFF) as usize]
                ^ t[4][(lo >> 24) as usize]
                ^ t[3][(hi & 0xFF) as usize]
                ^ t[2][((hi >> 8) & 0xFF) as usize]
                ^ t[1][((hi >> 16) & 0xFF) as usize]
                ^ t[0][(hi >> 24) as usize];
        }
        for &x in rest {
            c = (c >> 8) ^ t[0][((c ^ u32::from(x)) & 0xFF) as usize];
        }
        Crc(c)
    }

    pub(super) fn finish(self) -> u32 {
        !self.0
    }
}

/// `a·b` modulo [`POLY`], both reflected (x^0 is bit 31).
fn mul_mod(a: u32, mut b: u32) -> u32 {
    let mut p = 0;
    for k in (0..32).rev() {
        p ^= b & (a >> k & 1).wrapping_neg();
        b = (b >> 1) ^ (POLY & (b & 1).wrapping_neg());
    }
    p
}

/// CRC states of every prefix of `b`, so the record CRC at any offset costs
/// two products instead of a pass over the record (plan 3.2, step 3).
///
/// The CRC register is linear: feeding `d` to state `c` gives `c·x^(8|d|) ⊕ f(0, d)`,
/// and `f(0, b[i..j])` is `prefix[j] ⊕ prefix[i]·x^(8(j-i))`.
pub(super) struct CrcIndex<'a> {
    b: &'a [u8],
    seed: Crc,
    /// `prefix[k]`: the register after feeding `b[..k]` to state 0.
    prefix: Vec<u32>,
    /// `shift[n]`: x^(8n) modulo [`POLY`].
    shift: Vec<u32>,
}

impl<'a> CrcIndex<'a> {
    pub(super) fn new(b: &'a [u8], seed: Crc) -> Self {
        #[cfg(test)]
        count_crc_bytes(b.len());
        let step = |c: u32, x: u8| (c >> 8) ^ TABLES[0][((c ^ u32::from(x)) & 0xFF) as usize];
        // Exact capacity: `collect` from these adapters would double up to 2x.
        let mut prefix = Vec::with_capacity(b.len() + 1);
        prefix.extend(std::iter::once(0).chain(b.iter().scan(0, |c, &x| {
            *c = step(*c, x);
            Some(*c)
        })));
        let mut shift = Vec::with_capacity(b.len() + 1);
        shift.extend(std::iter::successors(Some(1 << 31), |&c| Some(step(c, 0))).take(b.len() + 1));
        CrcIndex {
            b,
            seed,
            prefix,
            shift,
        }
    }

    /// [`decode`] of the record at `at` in `b`.
    pub(super) fn decode(&self, at: usize) -> Option<Rec> {
        decode_with(self.b, at, |len| {
            let (i, j) = (at + 8, at + REC_HDR + len);
            let head = self.seed.update(&self.b[at..at + 4]).0;
            let rest = self.prefix[j] ^ mul_mod(self.shift[j - i], self.prefix[i]);
            !(mul_mod(self.shift[j - i], head) ^ rest)
        })
    }
}

/// A segment header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Header {
    pub log_id: u64,
    pub seg_id: u64,
    pub first_pos: u64,
}

pub(super) fn encode_header(h: Header) -> [u8; HEADER_LEN] {
    let mut b = [0u8; HEADER_LEN];
    b[..8].copy_from_slice(&MAGIC);
    b[8..12].copy_from_slice(&VERSION.to_le_bytes());
    b[12..20].copy_from_slice(&h.log_id.to_le_bytes());
    b[20..28].copy_from_slice(&h.seg_id.to_le_bytes());
    b[28..36].copy_from_slice(&h.first_pos.to_le_bytes());
    let crc = Crc::new().update(&b[..36]).finish();
    b[36..].copy_from_slice(&crc.to_le_bytes());
    b
}

/// What the first [`HEADER_LEN`] bytes of a segment hold.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HeaderRead {
    Valid(Header),
    /// Short, zero or failing its CRC: a header whose write never became durable.
    Torn,
    /// A whole header of another format version.
    Version(u32),
}

pub(super) fn decode_header(b: &[u8]) -> HeaderRead {
    let Some(b) = b.get(..HEADER_LEN) else {
        return HeaderRead::Torn;
    };
    let crc = u32::from_le_bytes(b[36..].try_into().expect("4 bytes"));
    if b[..8] != MAGIC || Crc::new().update(&b[..36]).finish() != crc {
        return HeaderRead::Torn;
    }
    let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().expect("8 bytes"));
    let version = u32::from_le_bytes(b[8..12].try_into().expect("4 bytes"));
    if version != VERSION {
        return HeaderRead::Version(version);
    }
    HeaderRead::Valid(Header {
        log_id: u64_at(12),
        seg_id: u64_at(20),
        first_pos: u64_at(28),
    })
}

/// Bytes [`encode_data`] appends for `cmd`.
pub(super) fn data_len(cmd: &Cmd) -> usize {
    REC_HDR
        + MIN_DATA
        + match &cmd.kind {
            CmdKind::Accept { idem_key, .. } => idem_key.len() + 32,
            CmdKind::Sent | CmdKind::Outcome => 0,
        }
        + cmd.body.len()
}

fn push_record(buf: &mut Vec<u8>, seed: Crc, ty: u8, flags: u8, w: u32, payload: &[u8]) {
    let len = u32::try_from(payload.len()).expect("record payload fits u32");
    let crc = seed
        .update(&len.to_le_bytes())
        .update(&[ty, flags])
        .update(&w.to_le_bytes())
        .update(payload)
        .finish();
    buf.extend(len.to_le_bytes());
    buf.extend(crc.to_le_bytes());
    buf.extend([ty, flags]);
    buf.extend(w.to_le_bytes());
    buf.extend(payload);
}

/// Appends the data record of `cmd` at position `pos` in the batch starting at `first`.
/// The idempotency key must fit u16 (the writer refuses longer ones).
pub(super) fn encode_data(
    buf: &mut Vec<u8>,
    seed: Crc,
    w: u32,
    flags: u8,
    pos: u64,
    first: u64,
    cmd: &Cmd,
) {
    let mut p = Vec::with_capacity(data_len(cmd) - REC_HDR);
    p.extend(pos.to_le_bytes());
    p.extend(first.to_le_bytes());
    p.extend(cmd.tenant.to_bytes());
    match &cmd.kind {
        CmdKind::Accept {
            idem_key,
            request_hash,
        } => {
            p.push(0);
            let n = u16::try_from(idem_key.len()).expect("idempotency key fits u16");
            p.extend(n.to_le_bytes());
            p.extend(idem_key.as_bytes());
            p.extend(request_hash);
        }
        CmdKind::Sent => p.extend([1, 0, 0]),
        CmdKind::Outcome => p.extend([2, 0, 0]),
    }
    p.extend(&cmd.body);
    push_record(buf, seed, T_DATA, flags, w, &p);
}

/// Appends the commit record `C` of the batch `first..=last` whose record bytes have CRC `crc`.
pub(super) fn encode_commit(
    buf: &mut Vec<u8>,
    seed: Crc,
    w: u32,
    flags: u8,
    first: u64,
    last: u64,
    crc: u32,
) {
    let mut p = [0u8; COMMIT_PAYLOAD];
    p[..8].copy_from_slice(&first.to_le_bytes());
    p[8..16].copy_from_slice(&last.to_le_bytes());
    p[16..].copy_from_slice(&crc.to_le_bytes());
    push_record(buf, seed, T_COMMIT, flags, w, &p);
}

/// A decoded record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rec {
    pub w: u32,
    pub batch_end: bool,
    pub write_end: bool,
    /// Bytes the record takes in the file.
    pub len: usize,
    pub body: Body,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Body {
    Data { pos: u64, first: u64, cmd: Cmd },
    Commit { first: u64, last: u64, crc: u32 },
}

/// The record at byte offset `at`, if a whole one with a valid CRC under
/// `seed`, a known type, known flags and a well-formed payload is there.
pub(super) fn decode(b: &[u8], at: usize, seed: Crc) -> Option<Rec> {
    decode_with(b, at, |len| {
        let h = &b[at..at + REC_HDR];
        seed.update(&h[..4])
            .update(&h[8..])
            .update(&b[at + REC_HDR..at + REC_HDR + len])
            .finish()
    })
}

/// [`decode`] with `crc_of(len)` the CRC of the record at `at` whose header
/// claims payload length `len` (called only once all of it is in `b`).
fn decode_with(b: &[u8], at: usize, crc_of: impl FnOnce(usize) -> u32) -> Option<Rec> {
    let h = b.get(at..at.checked_add(REC_HDR)?)?;
    let len = u32::from_le_bytes(h[..4].try_into().ok()?) as usize;
    let crc = u32::from_le_bytes(h[4..8].try_into().ok()?);
    let (ty, flags) = (h[8], h[9]);
    let ok_len = match ty {
        T_DATA => (MIN_DATA..=MAX_BATCH_BYTES - REC_HDR).contains(&len),
        T_COMMIT => len == COMMIT_PAYLOAD,
        _ => false,
    };
    if !ok_len || flags & !(F_BATCH_END | F_WRITE_END) != 0 {
        return None;
    }
    let p = b.get(at + REC_HDR..at + REC_HDR + len)?;
    if crc_of(len) != crc {
        return None;
    }
    let w = u32::from_le_bytes(h[10..14].try_into().ok()?);
    let u64_at = |o: usize| u64::from_le_bytes(p[o..o + 8].try_into().expect("8 bytes"));
    let body = if ty == T_COMMIT {
        if flags & F_BATCH_END != 0 {
            return None;
        }
        Body::Commit {
            first: u64_at(0),
            last: u64_at(8),
            crc: u32::from_le_bytes(p[16..20].try_into().ok()?),
        }
    } else {
        let tenant = TenantId::from_bytes(p[16..32].try_into().ok()?);
        let n = u16::from_le_bytes([p[33], p[34]]) as usize;
        let rest = &p[MIN_DATA..];
        let kind = match p[32] {
            0 => {
                let key = rest.get(..n)?;
                CmdKind::Accept {
                    idem_key: String::from_utf8(key.to_vec()).ok()?,
                    request_hash: rest.get(n..n + 32)?.try_into().ok()?,
                }
            }
            1 if n == 0 => CmdKind::Sent,
            2 if n == 0 => CmdKind::Outcome,
            _ => return None,
        };
        let skip = match kind {
            CmdKind::Accept { .. } => n + 32,
            _ => 0,
        };
        Body::Data {
            pos: u64_at(0),
            first: u64_at(8),
            cmd: Cmd {
                tenant,
                kind,
                body: rest[skip..].to_vec(),
            },
        }
    };
    Some(Rec {
        w,
        batch_end: flags & F_BATCH_END != 0,
        write_end: flags & F_WRITE_END != 0,
        len: REC_HDR + len,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitwise(b: &[u8]) -> u32 {
        let mut c = !0u32;
        for &x in b {
            c ^= u32::from(x);
            for _ in 0..8 {
                c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
            }
        }
        !c
    }

    #[test]
    fn crc_matches_the_bitwise_crc32() {
        assert_eq!(Crc::new().update(b"123456789").finish(), 0xCBF4_3926);
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + i / 3) as u8).collect();
        for n in [0, 1, 7, 8, 9, 63, 1000] {
            assert_eq!(Crc::new().update(&data[..n]).finish(), bitwise(&data[..n]));
        }
        // Updating in pieces equals one pass.
        let split = Crc::new().update(&data[..13]).update(&data[13..]).finish();
        assert_eq!(split, bitwise(&data));
    }

    #[test]
    fn records_round_trip_and_fail_under_another_seed() {
        let seed = Crc::seeded(1, 2);
        let cmds = [
            Cmd {
                tenant: TenantId::from_u128(9),
                kind: CmdKind::Accept {
                    idem_key: "key-ü".into(),
                    request_hash: [7; 32],
                },
                body: b"body".to_vec(),
            },
            Cmd {
                tenant: TenantId::from_u128(10),
                kind: CmdKind::Outcome,
                body: vec![],
            },
        ];
        let mut b = vec![];
        encode_data(&mut b, seed, 3, F_BATCH_END, 5, 4, &cmds[0]);
        assert_eq!(b.len(), data_len(&cmds[0]));
        encode_commit(&mut b, seed, 4, F_WRITE_END, 4, 5, 77);
        encode_data(&mut b, seed, 4, F_BATCH_END | F_WRITE_END, 6, 6, &cmds[1]);
        let r = decode(&b, 0, seed).unwrap();
        assert_eq!((r.w, r.batch_end, r.write_end), (3, true, false));
        assert_eq!(
            r.body,
            Body::Data {
                pos: 5,
                first: 4,
                cmd: cmds[0].clone()
            }
        );
        let c = decode(&b, r.len, seed).unwrap();
        assert_eq!(c.len, C_LEN);
        assert_eq!(
            c.body,
            Body::Commit {
                first: 4,
                last: 5,
                crc: 77
            }
        );
        let d = decode(&b, r.len + c.len, seed).unwrap();
        assert!(matches!(d.body, Body::Data { pos: 6, .. }));
        assert_eq!(decode(&b, 0, Crc::seeded(1, 3)), None);
        assert_eq!(decode(&b, 0, Crc::seeded(2, 2)), None);
        let h = Header {
            log_id: 1,
            seg_id: 2,
            first_pos: 3,
        };
        assert_eq!(decode_header(&encode_header(h)), HeaderRead::Valid(h));
        assert_eq!(decode_header(&[0; HEADER_LEN]), HeaderRead::Torn);
        assert_eq!(decode_header(&encode_header(h)[..39]), HeaderRead::Torn);
    }

    #[test]
    fn the_crc_index_decodes_as_decode_at_every_offset() {
        let seed = Crc::seeded(5, 6);
        let cmd = |n: usize| Cmd {
            tenant: TenantId::from_u128(1),
            kind: CmdKind::Outcome,
            body: vec![0xA5; n],
        };
        let mut b = vec![3, 1, 4];
        for (i, n) in [0, 1, 7, 300].into_iter().enumerate() {
            encode_data(&mut b, seed, i as u32, F_BATCH_END, 9, 9, &cmd(n));
            encode_commit(&mut b, seed, i as u32, 0, 9, 9, 1);
        }
        b.extend((0..200u32).map(|i| (i * 31) as u8));
        let idx = CrcIndex::new(&b, seed);
        let found = (0..b.len()).filter(|&at| idx.decode(at).is_some()).count();
        assert_eq!(found, 8);
        for at in 0..b.len() {
            assert_eq!(idx.decode(at), decode(&b, at, seed), "offset {at}");
        }
    }
}
