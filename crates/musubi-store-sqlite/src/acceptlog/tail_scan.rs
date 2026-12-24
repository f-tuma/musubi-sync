//! Z6 (docs/plan/phase3.md 12.2): the worst scan of a torn tail. Recovery
//! tries to decode a record at every byte of the tail (`later_write`), and
//! every offset whose header passes the type and length checks needs the
//! CRC over the claimed length. The garbage here makes every 4th offset such
//! a candidate with `len` bytes of payload. The test bounds the bytes fed
//! through a CRC (linear in the tail, not in tail × candidate length) and
//! prints the time (`cargo test -p musubi-store-sqlite --release --lib
//! tail_scan -- --nocapture`).

use std::io::Write;
use std::time::Instant;

use musubi_model::TenantId;

use super::format::{self, MAX_BATCH_BYTES, TAIL_MAX};
use super::*;

/// A tail of `bytes` bytes where every offset `≡ 0 (mod 4)` reads as a
/// data record header with payload length `len` and a wrong CRC, and every
/// other offset fails the length check at once (its length's high byte is
/// the type byte 1), unless the pattern repeats every 2 bytes.
fn garbage(bytes: usize, len: u32) -> Vec<u8> {
    let [a, b, c, d] = len.to_le_bytes();
    assert_eq!(
        (a, d),
        (1, 0),
        "byte 0 is the type of the record 8 bytes on"
    );
    assert!(b <= 3, "byte 1 is the flags of the record 8 bytes on");
    (0..bytes).map(|i| [a, b, c, d][i % 4]).collect()
}

/// Opens a log of 100 records followed by `tail`; returns the time and the
/// bytes fed through a CRC by the open.
fn scan_with(tail: &[u8]) -> (std::time::Duration, u64) {
    let d = tempfile::tempdir().unwrap();
    let (log, _) = AcceptLog::open(Options::new(d.path(), 0x5CA9)).unwrap();
    for i in 0..100u64 {
        let cmd = Cmd {
            tenant: TenantId::from_u128(1),
            kind: CmdKind::Accept {
                idem_key: format!("k{i}"),
                request_hash: [0; 32],
            },
            body: vec![b'x'; 64],
        };
        log.submit(cmd).unwrap().wait().unwrap();
    }
    log.close().unwrap();
    let path = segment_path(d.path(), 1);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    f.write_all(tail).unwrap();
    drop(f);
    let crc0 = format::CRC_BYTES.with(std::cell::Cell::get);
    let t0 = Instant::now();
    let (log, recs) = AcceptLog::open(Options::new(d.path(), 0x5CA9)).unwrap();
    let took = t0.elapsed();
    let crc = format::CRC_BYTES.with(std::cell::Cell::get) - crc0;
    assert_eq!(recs.len(), 100, "the garbage is cut, every record kept");
    log.close().unwrap();
    (took, crc)
}

#[test]
fn z6_worst_tail_scan() {
    // Up to the longest tail recovery accepts, less the last commit record.
    let max = TAIL_MAX - 64;
    assert!(MAX_BATCH_BYTES <= max);
    // A CRC per candidate would cost (bytes - len) / 4 * len: 64 GiB for the
    // first two, 1 TiB for the worst (`len` half of the longest tail).
    for (bytes, len) in [
        (max, 0x0001_0001),
        (1 << 20, 0x0008_0001),
        (max, 0x0020_0001),
    ] {
        let (took, crc) = scan_with(&garbage(bytes, len));
        println!(
            "Z6 torn tail of {} KiB, {} KiB candidates: open in {:.3} s, {} KiB of CRC",
            bytes >> 10,
            len >> 10,
            took.as_secs_f64(),
            crc >> 10
        );
        // The tail's prefix CRCs, at most 4 header bytes per offset, the
        // first failing record and the 100 records before it.
        let bound = 5 * bytes as u64 + u64::from(len) + (64 << 10);
        assert!(crc <= bound, "{crc} bytes of CRC, at most {bound}");
    }
}
