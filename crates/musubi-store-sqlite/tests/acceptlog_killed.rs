//! `kill -9` of a node accepting and applying (docs/plan/phase3.md K0),
//! by re-running this binary as the child. A binary of its own: a child
//! forked here holds a copy of the parent's accept-log lock until it execs,
//! which would refuse a parallel test that reopens its log in that moment.

#![allow(dead_code, reason = "the binary uses a subset of the shared node")]

include!("acceptlog/node.rs");

/// `kill -9` of a node accepting for two tenants, parked at the applier's
/// crash points (outbox commit, segment deletion) or after a number of
/// acknowledgements. The test binary re-runs itself as the child
/// (`acceptor_crash_child`, a no-op unless `MUSUBI_AC_DIR` is set). After
/// every kill a copy of the node starts, and every mutation acknowledged so
/// far is in its tenant's outbox at its position, once, and a repeat gets
/// that position.
mod killed {
    use std::collections::{HashMap, HashSet};
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    use musubi_model::store::{DeliveryWrite, ProjectionWrite};
    use musubi_model::{Storage, TenantStore};
    use musubi_store_sqlite::{SqliteStorage, SqliteTenant};

    use super::*;

    /// Accepts per child thread; a child that gets this far was not killed.
    const PER_THREAD: u64 = 2000;

    #[test]
    fn acceptor_crash_child() {
        let Ok(dir) = std::env::var("MUSUBI_AC_DIR") else {
            return;
        };
        let round = std::env::var("MUSUBI_AC_ROUND").unwrap();
        let n = Node::new(Path::new(&dir), &[]);
        let a = n.open().unwrap();
        std::thread::scope(|s| {
            for t in [A, B] {
                let (a, round) = (&a, &round);
                s.spawn(move || {
                    for seq in 0..PER_THREAD {
                        let key = format!("{round}-{seq}");
                        let (pos, new) = put(a, t, &key, 1).unwrap();
                        assert!(new);
                        println!("acked {t} {key} {}", pos.0);
                    }
                });
            }
        });
        a.close().unwrap();
    }

    /// Every acknowledged mutation, in the outboxes of a started copy.
    fn check(dir: &Path, round: u64, acked: &[(TenantId, String, u64)]) {
        let scratch = TempDir::new().unwrap();
        copy_dir(dir, scratch.path());
        let n = Node::new(scratch.path(), &[]);
        let a = n
            .open()
            .unwrap_or_else(|e| panic!("round {round}: start: {e}"));
        for (t, key, pos) in acked {
            assert_eq!(
                put(&a, *t, key, 1).unwrap(),
                (Pos(*pos), false),
                "round {round}: {t} {key}"
            );
        }
        a.close().unwrap();
        let mut seen = HashSet::new();
        for t in [A, B] {
            let c = rusqlite::Connection::open(n.outbox(t)).unwrap();
            let mut st = c.prepare("SELECT idem_key, pos FROM mutations").unwrap();
            let rows: Vec<(String, i64)> = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let keys: HashSet<&str> = rows.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(keys.len(), rows.len(), "round {round}: {t}: a key twice");
            for (_, pos) in rows {
                assert!(seen.insert(pos), "round {round}: position {pos} twice");
            }
        }
        for (t, key, pos) in acked {
            let c = rusqlite::Connection::open(n.outbox(*t)).unwrap();
            let n: i64 = c
                .query_row(
                    "SELECT count(*) FROM mutations WHERE idem_key = ?1 AND pos = ?2",
                    rusqlite::params![key, *pos as i64],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "round {round}: {t} {key} at {pos}");
        }
    }

    #[test]
    fn acceptor_crash() {
        let d = TempDir::new().unwrap();
        Node::new(d.path(), &[A, B]);
        let exe = std::env::current_exe().unwrap();
        let mut rng = Timestamp::now().as_nanosecond() as u64 | 1;
        println!("seed {rng}");
        let mut rand = |n: u64| {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (rng >> 33) % n
        };
        let mut acked: Vec<(TenantId, String, u64)> = vec![];
        let mut points: HashMap<&str, u64> = HashMap::new();
        for round in 0..40u64 {
            let at = match round % 5 {
                0 => Some(("acceptlog-apply-committed", 1 + rand(20))),
                1 => Some(("acceptlog-before-unlink", 1 + rand(6))),
                2 => Some(("acceptlog-after-unlink", 1 + rand(6))),
                3 => Some(("outbox-apply", 1 + rand(20))),
                _ => None,
            };
            let want = 1 + rand(40);
            let mut c = Command::new(&exe);
            c.args([
                "killed::acceptor_crash_child",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("MUSUBI_AC_DIR", d.path())
            .env("MUSUBI_AC_ROUND", round.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
            if let Some((name, k)) = at {
                c.env("MUSUBI_CRASH_AT", format!("{name}:{k}"));
            }
            let mut child = c.spawn().unwrap();
            let out = BufReader::new(child.stdout.take().unwrap());
            let (tx, rx) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                for l in out.lines() {
                    let l = l.unwrap();
                    if let Some(a) = l.strip_prefix("acked ") {
                        let v: Vec<&str> = a.split(' ').collect();
                        let m = (
                            v[0].parse().unwrap(),
                            v[1].to_owned(),
                            v[2].parse().unwrap(),
                        );
                        if tx.send(m).is_err() {
                            break;
                        }
                    }
                }
            });
            let mut got = vec![];
            match at {
                None => {
                    while (got.len() as u64) < want {
                        got.push(
                            rx.recv()
                                .unwrap_or_else(|_| panic!("round {round}: child exited")),
                        );
                    }
                }
                Some((name, _)) => {
                    let err = BufReader::new(child.stderr.take().unwrap());
                    let parked = err
                        .lines()
                        .map(Result::unwrap)
                        .any(|l| l == format!("musubi-crashpoint: {name}"));
                    assert!(parked, "round {round}: the child never reached {at:?}");
                    *points.entry(name).or_default() += 1;
                }
            }
            child.kill().unwrap(); // SIGKILL
            child.wait().unwrap();
            reader.join().unwrap();
            got.extend(rx.try_iter());
            acked.extend(got);
            check(d.path(), round, &acked);
        }
        println!("{} acknowledged, points {points:?}", acked.len());
    }

    /// Projects everything the outbox has above the watermark, as the tenant
    /// writer does: step 1 through the applier, then step 2.
    fn project_all(tn: &mut SqliteTenant) {
        let from = tn.projection().unwrap().projected;
        let ms = tn.unprojected(from, 1000).unwrap();
        let Some(last) = ms.last().map(|m| m.pos) else {
            return;
        };
        let pos: Vec<Pos> = ms.iter().map(|m| m.pos).collect();
        let d: Vec<DeliveryWrite> = pos
            .iter()
            .map(|&mutation| DeliveryWrite {
                mutation,
                placement: PlacementId::from_u128(1),
                remote_key: None,
            })
            .collect();
        tn.insert_deliveries(&pos, &d, &[]).unwrap();
        tn.project(&ProjectionWrite {
            through: Some(last),
            entities: Vec::new(),
            conflicts: Vec::new(),
            placements: Vec::new(),
        })
        .unwrap();
    }

    /// The node with the tenant store, step 1 through its applier.
    fn store(n: &Node, a: &Acceptor) -> (SqliteStorage, SqliteTenant) {
        let s = SqliteStorage::new(&n.dir, 1).unwrap();
        s.set_outbox_writer(a.outbox_writer());
        let tn = s.open(A).unwrap();
        (s, tn)
    }

    #[test]
    fn projection_crash_child() {
        let Ok(dir) = std::env::var("MUSUBI_PC_DIR") else {
            return;
        };
        let round = std::env::var("MUSUBI_PC_ROUND").unwrap();
        let n = Node::new(Path::new(&dir), &[]);
        let a = n.open().unwrap();
        let (_s, mut tn) = store(&n, &a);
        for seq in 0..PER_THREAD {
            put(&a, A, &format!("{round}-{seq}"), 1).unwrap();
            applied(&a);
            project_all(&mut tn);
        }
    }

    /// `kill -9` in projection step 1 (on the applier), in step 2 before and
    /// after its commit: a started copy replays to the applied position, with
    /// one delivery per mutation and every due one under the watermark.
    #[test]
    fn projection_crash() {
        let d = TempDir::new().unwrap();
        let n = Node::new(d.path(), &[]);
        SqliteStorage::new(d.path(), 1)
            .unwrap()
            .create_tenant(A)
            .unwrap();
        n.control.insert_tenant(A).unwrap();
        let exe = std::env::current_exe().unwrap();
        let points = ["insert-deliveries", "project", "project-committed"];
        for round in 0..9u64 {
            let name = points[round as usize % 3];
            let k = 1 + round / 3 * 3;
            let mut child = Command::new(&exe)
                .args([
                    "killed::projection_crash_child",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("MUSUBI_PC_DIR", d.path())
                .env("MUSUBI_PC_ROUND", round.to_string())
                .env("MUSUBI_CRASH_AT", format!("{name}:{k}"))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let parked = BufReader::new(child.stderr.take().unwrap())
                .lines()
                .map(Result::unwrap)
                .any(|l| l == format!("musubi-crashpoint: {name}"));
            assert!(parked, "round {round}: the child never reached {name}:{k}");
            child.kill().unwrap(); // SIGKILL
            child.wait().unwrap();

            let a = n.open().unwrap();
            let (_s, mut tn) = store(&n, &a);
            project_all(&mut tn);
            let st = tn.projection().unwrap();
            assert_eq!(st.projected, st.applied, "round {round}: {name}");
            let c = rusqlite::Connection::open(n.outbox(A)).unwrap();
            let unmatched: i64 = c
                .query_row(
                    "SELECT count(*) FROM mutations m WHERE (SELECT count(*) FROM deliveries d
                       WHERE d.mutation = m.pos) <> 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(unmatched, 0, "round {round}: {name}: one delivery each");
            assert!(
                tn.due_deliveries(10_000)
                    .unwrap()
                    .iter()
                    .all(|d| d.mutation <= st.projected)
            );
            a.close().unwrap();
        }
    }
}
