//! A LazyFS mount for power-loss tests (docs/plan/phase3.md chapter 9):
//! `<work>/root` mounted at `<work>/mnt` through LazyFS, driven through its
//! fault fifos. `lazyfs::clear-cache` drops every byte not synced, as a power
//! loss does. Build LazyFS with `scripts/powerloss/build-lazyfs.sh`.
//!
//! Every method panics when the mount cannot be driven: a test that cannot
//! cut the power proves nothing and must fail.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc;
use std::time::Duration;

/// A LazyFS mount of `<work>/root` at `<work>/mnt`, driven through its fifos.
pub struct Lazy {
    bin: PathBuf,
    work: PathBuf,
    faults: File,
    done: mpsc::Receiver<String>,
    proc: Option<Child>,
}

impl Lazy {
    /// Creates `root`, `mnt` and the fault fifos in the empty directory
    /// `work`, for the LazyFS binary `bin`. Mounts nothing yet.
    pub fn new(bin: PathBuf, work: PathBuf) -> Lazy {
        for d in ["root", "mnt"] {
            std::fs::create_dir(work.join(d)).expect("create root and mnt");
        }
        for f in ["faults", "done"] {
            let st = Command::new("mkfifo")
                .arg(work.join(f))
                .status()
                .expect("mkfifo");
            assert!(st.success(), "mkfifo");
        }
        // Read-write, so neither side blocks in open and no reader sees EOF.
        let rw = |f: &str| {
            File::options()
                .read(true)
                .write(true)
                .open(work.join(f))
                .expect("open fifo")
        };
        let (faults, done_f) = (rw("faults"), rw("done"));
        let (tx, done) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(done_f).lines() {
                let l = l.expect("read the done fifo");
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        Lazy {
            bin,
            work,
            faults,
            done,
            proc: None,
        }
    }

    /// The backing directory: writes here are durable before any fault.
    pub fn root(&self) -> PathBuf {
        self.work.join("root")
    }

    /// The mount point.
    pub fn mnt(&self) -> PathBuf {
        self.work.join("mnt")
    }

    /// Mounts, with an optional `[[injection]]` table; returns once the fault
    /// worker answered (it starts in the FUSE `init`: the mount is up).
    pub fn mount(&mut self, injection: &str) {
        let w = &self.work;
        let cfg = format!(
            "[faults]\nfifo_path=\"{}\"\nfifo_path_completed=\"{}\"\n\
             [cache]\napply_eviction=false\n[cache.simple]\ncustom_size=\"128mb\"\nblocks_per_page=1\n\
             [filesystem]\nlog_all_operations=false\nlogfile=\"{}\"\n{injection}",
            w.join("faults").display(),
            w.join("done").display(),
            w.join("lazyfs.log").display()
        );
        std::fs::write(w.join("lazyfs.toml"), cfg).expect("write lazyfs.toml");
        let out = File::options()
            .create(true)
            .append(true)
            .open(w.join("lazyfs.out"))
            .expect("open lazyfs.out");
        let p = Command::new(&self.bin)
            .arg(self.mnt())
            .arg("--config-path")
            .arg(w.join("lazyfs.toml"))
            .args(["-o", "modules=subdir", "-o"])
            .arg(format!("subdir={}", self.root().display()))
            .arg("-f")
            .stdout(out.try_clone().expect("lazyfs.out"))
            .stderr(out)
            .spawn()
            .expect("spawn lazyfs");
        self.proc = Some(p);
        self.clear_cache();
    }

    /// `lazyfs::clear-cache`: everything not synced is gone once it returns.
    pub fn clear_cache(&mut self) {
        self.faults
            .write_all(b"lazyfs::clear-cache\n")
            .expect("write the fault fifo");
        loop {
            // The timeout only notices a LazyFS that died instead of answering.
            match self.done.recv_timeout(Duration::from_millis(200)) {
                Ok(l) => {
                    assert_eq!(l, "finished::clear-cache");
                    return;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let p = self.proc.as_mut().expect("mounted");
                    if let Some(st) = p.try_wait().expect("lazyfs status") {
                        panic!("lazyfs exited ({st}), see {}", self.work.display());
                    }
                }
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// Unmounts (`lazy`: `fusermount3 -uz`, for a mount whose LazyFS died)
    /// and reaps LazyFS.
    pub fn unmount(&mut self, lazy: bool) {
        let st = Command::new("fusermount3")
            .arg(if lazy { "-uz" } else { "-u" })
            .arg(self.mnt())
            .status()
            .expect("fusermount3");
        assert!(st.success(), "fusermount3");
        self.proc
            .take()
            .expect("mounted")
            .wait()
            .expect("reap lazyfs");
    }

    /// Whether LazyFS stopped answering: listing the mount does not return
    /// within 10 s. A process that stalls on its own leaves the mount working.
    // shortcut: a timeout detects LazyFS hanging (seen once in 600 rounds, every thread in futex_wait during a burst of sparse writes); a fixed LazyFS replaces it.
    pub fn hung(&self) -> bool {
        let (tx, rx) = mpsc::channel();
        let p = self.mnt();
        std::thread::spawn(move || {
            // `OPENDIR` always reaches LazyFS; an answer or an error both mean it runs.
            let _ = std::fs::read_dir(p).map(|mut d| d.next());
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(10)).is_err()
    }

    /// Kills a hung LazyFS: its cache is gone, as in a power loss.
    pub fn kill(&mut self) {
        let mut p = self.proc.take().expect("mounted");
        p.kill().expect("kill lazyfs");
        p.wait().expect("reap lazyfs");
        let st = Command::new("fusermount3")
            .arg("-uz")
            .arg(self.mnt())
            .status()
            .expect("fusermount3");
        assert!(st.success(), "fusermount3");
    }

    /// LazyFS died (a `torn-op` fault fired): the mount answers ENOTCONN.
    pub fn crashed(&self) -> bool {
        matches!(
            std::fs::metadata(self.mnt()),
            Err(e) if matches!(e.kind(), ErrorKind::NotConnected | ErrorKind::ConnectionAborted)
        )
    }
}

impl Drop for Lazy {
    fn drop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            // Best effort while unwinding: the mount may already be gone.
            let _ = Command::new("fusermount3")
                .arg("-uz")
                .arg(self.mnt())
                .status();
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}
