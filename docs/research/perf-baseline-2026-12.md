# Performance baseline, December 2026

Where the node spends CPU, memory, disk and network, per account and per operation, and what to do first so that it fits a small server.
Measured on 2026-12-22 at `de07b3d` plus the bench code of this change; no production code changed. Corrected on 2026-12-23 after review: the reading of "written", where a poll's syncs go, and proposals 1, 3, 4, 8 and 10. Chapters 1 to 4 describe `de07b3d`; chapter 7 has the numbers after #138, #139 and #140.
Each claim is **measured**, **inferred** (from code or from the numbers next to it) or a **guess**.

## 1. Summary

- **An idle node costs about 1 % of a core whatever it holds** (measured: 9.3 ms CPU/s with no account, 13.0 ms/s with 256; Pilot A: 1.43 %). Nearly all of it is a scheduler that opens a write transaction 40 times a second to find nothing due. An idle account by itself costs next to nothing. **With #138, #139 and #140 this is gone**: at most 0.33 ms/s with 0 to 256 accounts (chapter 7).
- **Memory follows open tenants, not data**: about 1.3 MiB of RSS each up to the cap of 64 open ones. Past the cap RSS keeps growing (217 MiB at 256) although only 59 MB is live; the rest is freed memory the allocator keeps.
- **A poll that finds nothing writes 60 KiB and syncs the disk about 6 times**, four of them only to record that nothing changed; against a server without sync-token and ctag it writes 563 KiB. The request itself is small: 0.4 KiB down.
- **Bulk work is cheap**: 0.04 to 0.07 ms CPU per event for imports and DAV bursts. SQLite is the largest stage, parsing the second.
- **Google notifications are not**: each one is a synced commit, so a burst of Google changes costs 15 to 26 times the CPU of the same burst over DAV, and 56 times the syncs (creates).
- **The disk is the limit on a small server, not the CPU** (inferred from the sync counts above and in chapter 4).
- None of the proposals touches the frozen contract v0.1. The 11 frozen modules (`contract_freeze.rs`) do not include `control.rs` and `store.rs`, the two traits some proposals extend.

## 2. Method

The workload is `bench` with five new groups (`crates/musubi-testkit/src/bin/bench/cost.rs`). It starts the real release `musubi-syncd` against the fake Google, the fake DAV server or a real Radicale. `wire.rs`, a counting proxy between the two, counts requests and bytes per kind. No real account is involved.

| Group | Workload |
| --- | --- |
| C1 | 0, 1, 16, 64, 256 idle Google accounts of 50 events with push channels, 30 s each; then 5 × SIGKILL and restart |
| C2 | 8 DAV accounts of 500 unchanged events polled every second, for each of the four ways a server can report changes; the idle cost is subtracted |
| C3 | 8 accounts × 4 collections × 500 events: import, bursts of 3,200 creates, updates and deletes, 200 single updates, 200 creates through the API; DAV, then Google |
| C4 | 20 updates a second for 5 minutes over 50 events (journal and memory growth) |
| C5 | C3 at 2 × 2 × 200 over Radicale |

```
cargo build --release --locked -p musubi-syncd -p musubi-testkit --bins
TMPDIR=<dir on a disk, not tmpfs> target/release/bench --only C1,C2,C3,C4   # about 12 min; --smoke for a small run
MUSUBI_RADICALE=<venv> TMPDIR=... target/release/bench --only C5
```

The groups run only when named, so the existing smoke and nightly runs take as long as before.

- **CPU** is `utime + stime` of the node, in ticks of 10 ms: over 30 s that resolves 0.33 ms/s.
- **Written** is `wchar`: every `write`, `writev` and `pwrite`, to files and to anything else. It includes the 8-byte wake-ups between threads and vectored writes to sockets; only `send` and `sendmsg` are left out. **To disk** is `write_bytes` (what the kernel sends to the device), both from `/proc/<pid>/io`.
- **File writes against "written"** (measured, `strace` of C2 and C3): files are 95 to 100 % of it in every row but two. In the single updates they are 43 % (DAV, about 394 KiB per update) and 22 % (Google, about 166 KiB); the rest are answers on sockets (measured later, chapter 7).
- **Stages** come from `perf record` (user space, 999 Hz, frame pointers) on a release build with symbols, cut by the phase times `bench` prints. **Syncs** are `fsync` and `fdatasync` calls counted by `strace`. **Heap** is `heaptrack`. Each ran separately. The tables take time, CPU, bytes and requests from the plain runs, the Syncs column and every sync count from the `strace` run, the stages from the `perf` run.
- **Sync counts depend on timing**, because the accept log groups commits and pushes are coalesced for 150 ms. Under `strace` the Google burst of creates took 8.66 s instead of 8.60 s, but the API creates took 23 % longer over DAV and 12 % less through Google. Read the burst counts as good and the API counts as approximate.
- **When the `strace` runs were made:** on 22 December, C2 between about 20 and 22 h and C1 and C3 at about 22:10, all with the bench code on `de07b3d`. This covers the sync breakdown of C2, the file writes against "written" and the two idle seconds of C1. Their load was not recorded, so take counts and bytes from them, not times.
- **Down KiB** counts provider answers, not the notifications Google sends to the node.

**Limits.** The machine is a Core Ultra 7 265K with NVMe and btrfs, shared with other work. C2, C4 and C5 ran at a load average of 1 to 5, C1 at 11 to 17. C3 ran alone in the measurement queue, but other processes kept the load at 41 falling to 21, so its times and CPU are upper values: an earlier run at a load of 2 to 4 gave 0.050 ms for the DAV import and 0.064 ms for the Google import, with the same counts. CPU numbers of a small server will be higher (the pilot's idle CPU is 1.1 to 1.5 times ours). btrfs copies on write, so "to disk" is above what ext4 would show; use "written" to compare. The fakes speak plain HTTP/1.1 without TLS or gzip, so TLS cost is missing.

## 3. Idle node (C1, measured)

| Accounts | CPU ms/s | CPU s/hour | RSS MiB | Anonymous MiB |
| --- | --- | --- | --- | --- |
| 0 | 9.33 | 33.6 | 15.1 | 2.0 |
| 1 | 9.00 | 32.4 | 18.8 | 3.1 |
| 16 | 10.00 | 36.0 | 39.3 | 18.5 |
| 64 | 13.00 | 46.8 | 98.9 | 62.9 |
| 256 | 13.00 | 46.8 | 216.6 | 179.8 |

- **CPU per idle account: about 0.2 s an hour** up to 64 accounts and nothing beyond (inferred from the table). It rests on 11 clock ticks between 0 and 64 accounts, so take it as an order of magnitude. The base is 33 s an hour.
- **Where it goes** (perf): with no account `lease_due` takes 69 %, the scheduler loop 13 %, tokio 14 %. 68 % of the `lease_due` samples are SQLite parsing SQL. With 64 open tenants the WAL checkpointer adds 24 %.
- **Disk:** none. The 0.3 KiB/s of "written" is 40 wake-ups a second of 8 bytes each; a trace of two idle seconds at 0 and at 2 accounts shows no write to a file and no sync (measured).
- **Heap with 256 accounts:** 59.0 MB live at the end, of which SQLite's page cache is 32.5 MB; peak 172.5 MB, 163 MB of it SQLite. `MALLOC_ARENA_MAX=2` with a trim threshold changed nothing (216.9 MiB).
- **Start:** SIGKILL to listening with 256 tenants took 1,304 ms (worst of 5), about 5 ms per tenant, one after another. Each tenant costs one synced commit in `control.db` (its queued catch-up) and three syncs of its outbox (counted by `strace` with two tenants).

### Against Pilot A

Read-only: `docker stats`, `/proc` of the process and `monitor/*.jsonl`. One tenant, two accounts (Google and iCloud), 4 cores.

| | Bench, 1 account | Pilot A |
| --- | --- | --- |
| CPU | 0.90 % of a core, 32 s/hour | 1.43 % over 5 min, 51 s/hour; 1.33 % since its start; `docker stats` 1.02 and 1.54 % |
| RSS | 18.8 MiB | 28.6 to 29.2 MiB (`docker stats` 34 to 36 MiB, page cache included) |
| Written, sockets included | 0.3 KiB/s | about 19 KB/s over 5 min |
| `main.db` | flat | 962,560 to 5,328,896 bytes from 13 to 22 December with 237 to 242 entities |

- The pilot's threads agree with the profile: 59 % of its CPU is the blocking pool (about 53 wakeups a second, against 40 `lease_due` calls), 33 % the runtime, 7 % the checkpointer.
- The rest of the gap is a slower CPU and real polls (inferred). TLS is not separated.
- At 1.4 % the pilot uses about 0.34 CPU hours a day, nearly all of it on finding nothing.
- Its `main.db` grows with the change journal, not with data: the head moved from 486 to 11,565.

## 4. Cost per operation

### Polling an unchanged collection of 500 events (C2, measured)

| Server offers | CPU ms | Written KiB | Requests | Down KiB | Syncs |
| --- | --- | --- | --- | --- | --- |
| sync-token | 2.6 | 60.5 | 1 | 0.4 | 5.9 |
| ctag | 2.3 | 60.2 | 1 | 0.5 | 5.9 |
| ETags only | 6.6 | 563.1 | 1 | 110.3 | 8.0 |
| nothing | 12.1 | 671.3 | 11 | 415.9 | 8.0 |

The idle baseline is measured before the tenants open, so the checkpointer's work for eight open tenants is part of "per poll".

Where the 5.9 syncs of a sync-token poll go (measured, 1,385 syncs in 233 polls; ctag is the same):

| File | Syncs per poll | Written per poll | What it is |
| --- | --- | --- | --- |
| `control.db` WAL | 2.0 | 51 KiB | queue the next poll, complete this one: two commits |
| `main.db` WAL | 2.9 | 4 KiB | two commits (the page without changes, then `synced_at`) and one sync of the checkpointer (split inferred) |
| `main.db` | 1.0 | 4 KiB | the checkpointer copying those commits |

So 3.9 of the 5.9 syncs store nothing but the time of the poll. Committing them with `synchronous=NORMAL` would leave the checkpointer's two. With ETags only, every listed row is also rewritten to mark it seen (`tenant.rs`, `UPDATE items SET seen`).

In the profile, `lease_due` is the largest stage of the sync-token poll too (32 %, with the idle tick included), before `control.db` (14 %), `main.db` (12 %) and the request (7 %). With ETags only it is `main.db` (32 %) and parsing (13 %); without ETags parsing (26 %).

**Avoidable full fetches:** none with sync-token, ctag or Google's `syncToken`. With ETags only the list is fetched in full and no body; without ETags every body is fetched on every poll. RFC 4791 requires ETags, so the last case is a fallback for broken servers.

### Imports, bursts and writes (C3, C5, measured)

Per item:

| | Items | Seconds | CPU ms | Written KiB | To disk KiB | Requests | Down KiB |
| --- | --- | --- | --- | --- | --- | --- | --- |
| DAV, import | 16000 | 2.58 | 0.058 | 5.0 | 8.4 | 0.01 | 0.7 |
| DAV, burst of creates | 3200 | 0.85 | 0.059 | 9.3 | 12.1 | 0.03 | 0.6 |
| DAV, burst of updates | 3200 | 1.01 | 0.066 | 7.9 | 11.2 | 0.03 | 0.7 |
| DAV, burst of deletes | 3200 | 0.89 | 0.037 | 4.2 | 6.5 | 0.01 | 0.1 |
| DAV, single updates | 200 | 26.39 | 18.900 | 919.3 | 1697.2 | 4.74 | 2.9 |
| DAV, API creates (p50 13.3 ms) | 200 | 2.96 | 7.700 | 494.8 | 1155.6 | 2.78 | 5.6 |
| Google, import | 16000 | 2.83 | 0.071 | 9.5 | 14.0 | 0.01 | 0.9 |
| Google, burst of creates | 3200 | 8.60 | 1.072 | 40.2 | 153.5 | 0.13 | 0.8 |
| Google, burst of updates | 3200 | 7.70 | 1.025 | 30.3 | 142.6 | 0.12 | 0.7 |
| Google, burst of deletes | 3200 | 7.86 | 0.966 | 23.9 | 136.1 | 0.12 | 0.1 |
| Google, single updates | 200 | 8.39 | 11.600 | 768.7 | 527.6 | 1.00 | 1.1 |
| Google, API creates (p50 32.6 ms) | 200 | 15.65 | 26.300 | 1573.7 | 4210.7 | 6.03 | 9.1 |
| Radicale, import | 800 | 2.44 | 0.163 | 8.8 | 23.6 | 0.07 | 0.8 |
| Radicale, burst of creates | 200 | 4.82 | 0.250 | 11.3 | 24.5 | 0.06 | 0.5 |
| Radicale, burst of updates | 200 | 4.46 | 0.250 | 9.7 | 17.6 | 0.04 | 0.5 |
| Radicale, burst of deletes | 200 | 4.34 | 0.250 | 5.6 | 15.3 | 0.03 | 0.1 |
| Radicale, single updates | 20 | 46.99 | 27.500 | 482.3 | 1411.8 | 4.85 | 2.5 |
| Radicale, API creates (p50 20.5 ms) | 20 | 0.42 | 5.000 | 235.9 | 743.0 | 2.10 | 1.3 |

- "Single updates" and "API creates" include what the node does in the meantime. In the single updates that is a poll of all 32 collections every second, so their DAV cost is mostly polling. Their "written" is mostly not files (chapter 2).
- All accounts of a run share one remote user. Each create through the API therefore comes back to the seven other accounts too.
- Google notifies once per change and account. The fake sends the notices one at a time and the row includes all of them: 3,200 for each burst.

**Stages** (share of user CPU):

| | `main.db` | Parse | Fetch | `control.db` | `lease_due` | Outbox and accept log | Rest |
| --- | --- | --- | --- | --- | --- | --- | --- |
| DAV import | 37 % | 19 % | 8 % | 8 % | 4 % | 5 % | 19 % |
| DAV burst of creates | 40 % | 22 % | 10 % | 2 % | 4 % | 2 % | 20 % |
| DAV API creates | 25 % | 8 % | 13 % | 4 % | 1 % | 31 % | 18 % |
| Google import | 42 % | 13 % | 9 % | 9 % | 3 % | 4 % | 20 % |
| Google burst of creates | 8 % | 1 % | 17 % | 29 % | 13 % | 2 % | 30 % |
| Google API creates | 22 % | 3 % | 12 % | 19 % | 7 % | 14 % | 23 % |

"Rest" is tokio, the HTTP API, the engine and samples without a known caller. Comparing a page with the stored state ("diff") is 1 to 4 %. Delivering is spread over fetch (the request) and the outbox and accept log (its records).

**Syncs:** a burst of 3,200 creates needs 84 over DAV and 4,732 through Google. 4,066 of the latter are `control.db`, because each notification queues its sync in a synced commit of its own even when that sync is already queued. One create through the API needs 10.3 over DAV, 5.5 of them the accept log, and 34 through Google, where eight accounts are notified of each.

### Sustained updates (C4, measured)

20 updates a second for 303 s cost 1.55 ms CPU and 56 KiB written each. Bursts are read together: 0.25 requests per update. `main.db` grew by **0.75 KiB per update** while the number of events stayed the same, and RSS rose from 20.3 to 26.0 MiB. The heap grows with the page cache of the growing file (inferred). The stages are `control.db` 24 %, `lease_due` 18 %, fetch 15 %, `main.db` 11 %.

## 5. Proposals

In order of gain against effort and risk. The numbers are names and stay as first published; 11 was split off 1 after review. S is up to a day, M up to three. **None touches the frozen contract v0.1.**

**Not in the list because its fix is in review:** pruning the journal (#131). C4 and the pilot's `main.db` both show the growth it stops; rerun C4 with a short retention after it merges. #126 bounds open outboxes and changes the start, so measure proposals 5 and 8 on top of it.

| Order | # | Proposal | Measured now | Expected | Effort | Risk |
| --- | --- | --- | --- | --- | --- | --- |
| half done | 2 | A repeated notification does not commit, a new one does not sync (#138 has the first half) | 1.5 syncs per change in a Google burst, 0.03 over DAV | **first half in #138**: 0.16 syncs per change (measured); the second half is open | S | low |
| done | 1 | Wake the scheduler by the next due job (#139) | 9.67 ms/s idle | **#139**: 0.33 ms/s, with #138 (measured) | M | medium: a missed wake-up delays a sync |
| done | 9 | Checkpoint only a WAL that has something new (#140) | 3.67 and 4.00 ms/s with 64 and 256 accounts, after #139 | **#140**: 0.33 and 0 ms/s (measured) | S | medium: WAL must stay bounded |
| 1 | 3 | A quiet poll writes nothing to `main.db`; then one commit instead of two | 60 KiB, 5.9 syncs per poll | 2 syncs and about 51 KiB, then 1 sync and about 26 KiB (inferred) | S, then M | low, then medium: crash between the steps |
| 2 | 4 | An unchanged listing is recognised by its hash | 563 KiB, 8.0 syncs per poll of 500 | about 60 KiB, like ctag; less after 3 (inferred) | S | medium: a wrong skip hides a change |
| 3 | 5 | Close idle tenants, lighter connections | 1.3 MiB per open tenant | about half (guess) | M | low: reopening costs time |
| 4 | 6 | gzip, and `fields` for Google | 0.7 to 1.0 KiB per imported event | 3 to 10 times less (guess; 15.5 times on repetitive test bodies) | S | low: CPU to unpack |
| 5 | 7 | Return freed memory | 217 MiB RSS for 59 MB live | near 100 MiB (guess) | S | low, needs an A/B run |
| 6 | 8 | Queue the whole catch-up in one commit | 1,304 ms with 256 tenants | several times less (guess) | S | low |
| 7 | 11 | `lease_due` reads first, with cached statements | nothing left to gain on an idle node after 1 | less CPU on a busy node (not measured) | S | low |
| 8 | 10 | Fewer syncs per API write | about 10 syncs per create over DAV, 5.5 of them the log | unknown until `commit_idle` is measured | S to measure | high: durability of accepted writes; **owner's decision** |

### Spec seeds

**1. Scheduler by next due job**
- Goal: an idle node sleeps until a job is due instead of asking 20 times a second per lane.
- Change: `ControlStore::next_due(lane)`; a lane sleeps until then. `enqueue`, `reschedule`, an expiring lease **and a slot that gets free** wake it. Due times are wall clock and a sleep is monotonic, so the wait has to follow a clock that is set and a machine that was suspended.
- The sleep is **capped at 30 s**. The cap is part of the design, for clock steps nobody announces, and must not hide a missed wake: work found due only by the cap is counted as a late wake in the metrics.
- Done means: C1 with 0 accounts under 2 ms CPU/s; benchmark B5 (push to sync) not worse; no late wakes in either.
- Must not break: jobs due while all slots are busy, leases that expire, a clock that jumps, jobs queued by another handle.
- Test: a model test over random orders of these events, **with the cap switched off**, in which every due job starts within a bound.

**2. Notification without a sync**
- Goal: a notification for a collection whose sync is already queued costs a read, and a new one costs no sync of its own.
- Change, first half (#138): `enqueue` looks for an unleased job with the same `dedup` key due no later than the new one and returns its id without writing.
- Change, second half: the enqueue of a push commits with `synchronous=NORMAL`, as `lease_due` already does. After a power loss `catch_up` queues a delta for every open push channel at the start (`main.rs`, `serve`), so the lost job comes back. Polls and next jobs stay `FULL`: nothing queues them again.
- Done means: 100 notifications for one queued collection cause no commit; one for an idle collection causes a commit without a sync.
- Must not break: a notification that arrives while the sync runs still queues another one; the connection is back on `FULL` after every path.
- Test: control store cases for queued earlier, queued later, leased and expired; a power-loss case that drops the queued push and finds the delta after the start.

**3. Quiet poll in fewer commits**
- Goal: a poll that found nothing writes nothing to `main.db` and costs one synced commit in `control.db`.
- Status: the first step is done, and a delta that brings a change stores `synced_at` in the commit of its last page. Not measured again with C2.
- Change, first step: when a page brings no change and the same cursor, and no full read is active, skip its commit. Keep `synced_at` in `CollectionRt` and store it with the next real write. The API reads it from there, else it would show an old time.
- Change, second step: `ControlStore::complete_and_enqueue(job, next)` in one transaction.
- Done means: C2 with sync-token at 2 syncs per poll after the first step and 1 after the second.
- Must not break: a changed cursor, error or coverage is still stored at once; `synced_at` may be older after a restart, never newer than the sync; after a crash the poll is either still queued or its successor is.
- Test: a poll with a new cursor and no changes; a restart after quiet polls; for the second step a kill point between the two old steps.

**4. Unchanged listing by hash**
- Goal: an ETag listing that found no change writes nothing per item.
- Change: hash the sorted (href, ETag) pairs of the whole listing. If it equals the hash of the last **completed** full read, end without a read: no row is marked and no deletion step runs, so the rules for deleting stay as they are.
- Drop the hash whenever anything else changes the collection's items, above all a delivery. Without that, an ETag made from the content can come back after our own write was undone elsewhere, and the listing would look unchanged while the stored item differs.
- Done means: C2 with ETags only under 100 KiB written per poll of 500.
- Must not break: an incomplete listing never sets or matches the hash; a delivery that settles while the listing is read wins over it; the mass-deletion guard.
- Test: the existing full-read and guard cases; a write of ours undone at the server between two listings; a delivery during the listing; a listing cut short.
- The larger alternative, keeping the seen keys in a table outside `items`, is not proposed. It would also have to follow two paths that keep an item from being deleted: every page during read `r` marks its keys, delta pages after its last page included (`phase1.md`, invariants), and a delivery marks its item seen by the active read and may rename its `key` (`tenant.rs`, `seen = coalesce(…)`, `key = ?6`). Missing either would delete an acknowledged write.

**5. Idle tenants and connections**
- Goal: memory follows tenants in use, not the last 64 touched.
- Change: close a tenant nobody has used for a few minutes; open readers on demand; size `cache_size` for one tenant's file instead of 32 MiB per connection; do not preallocate the page cache of each connection.
- Done means: C1 with 64 sleeping accounts under 50 MiB RSS.
- Must not break: read latency benchmarks; a tenant with an open stream or a pending delivery stays open.
- Test: a store test that an idle tenant closes and its next read succeeds; the read benchmarks before and after.

**6. Compressed and smaller answers**
- Goal: fewer bytes per import and listing.
- Change: enable reqwest's `gzip`; for Google also put `gzip` in the `User-Agent`, which [its guide](https://developers.google.com/workspace/calendar/api/guides/performance) requires, and request only the fields that are used or stored raw.
- Done means: the fakes compress when asked, C3 import shows the smaller size, and a live read confirms it with Google and iCloud.
- Must not break: the size limit on answers must count unpacked bytes (decompression bombs); fields left out of the raw state would be lost on write-back, so `fields` needs its own check or stays out.
- Test: a conformance case with gzip on, and one oversized compressed answer that is refused.

**7. Return freed memory**
- Goal: RSS falls after a burst of open tenants.
- Change: compare glibc with `malloc_trim` after evicting tenants, mimalloc and jemalloc on C1; adopt the best only if it wins clearly. Do it after 5, which may make it unnecessary.
- Done means: C1 with 256 accounts under 1.5 times its live heap.
- Must not break: CPU per event in C3; the build for the container's target.
- Test: C1 and C3 before and after. A new allocator is a new dependency, so the owner decides.

**8. Catch-up in one commit**
- Goal: start time does not grow by a synced commit per push channel.
- Already the case: the replay of accepted writes runs in the background before the port opens (`main.rs`, `serve`). What the start waits for is `App::open` and `catch_up`, which queues one job per channel, each in a synced commit. How the 5 ms per tenant split between the two is not measured.
- Change: queue the catch-up of all push channels in one transaction.
- Done means: a start with 256 tenants makes one commit for the catch-up; C1 restart reported before and after.
- Must not break: every open channel gets its delta, since proposal 2 relies on it.
- Test: a start with many channels that counts commits and jobs.

**9. Checkpointer**
- Goal: a tenant without new WAL frames costs nothing.
- Change: skip the checkpoint when the WAL has not changed since one that moved every frame; let commits wake the thread instead of a 50 ms sweep.
- Done means: no checkpoint calls in 10 idle seconds with 64 open tenants.
- Must not break: the 64 MB hard limit and the pilot's WAL threshold.
- Test: the existing WAL limit tests, and a count of checkpoints on an idle store.

**10. Syncs per API write**
- Goal: fewer syncs between accepting a write and settling it.
- **The owner decides**, because this moves the window of risk R1 in the phase 3 plan. Until the commit record `C` of the last batch is on disk, recovery cannot tell damage in that acknowledged batch from a torn write, and cuts it off. Decision 8 accepts this because the idle flush keeps the window to `commit_idle` and one `fdatasync`.
- Not an option: letting `C` wait for the next batch. The window would then have no end on a quiet node, and a `202` could be lost to a damaged tail.
- Change: measure `commit_idle`, which is 1 ms and was never measured (`acceptlog/mod.rs`; the plan leaves it to Z4). A longer value may let `Sent` and `Outcome` share a write with the accept. The idle flush stays, and the window grows by exactly the chosen value.
- Done means: `fdatasync` calls per API create and p50 for a few values of `commit_idle`, for the owner to choose from.
- Must not break: `202` only after a sync; `Sent` durable before the request leaves; the idle flush; recovery's tail scan stays bounded.
- Test: the LazyFS power-loss suite and `crash_links`-style kill points, with the chosen value.
- Measured on 2026-12-23, update against an instant fake Google (Z7, 200 writes), one run each. Under load, 10 ms instead of 1 ms saved a tenth of the idle flushes (3.19 to 2.84 per write); the syncs of the batches stay. On the quiet machine 5 ms gave p50 11.7 ms instead of 12.2 ms. That is little for a window five times as long, so the recommendation is to keep 1 ms.

**11. `lease_due` reads first**
- Goal: asking for work costs a cached read when there is none.
- Change: run the `SELECT` of due jobs without a write transaction and stop when it is empty. Otherwise lease as today, asking again inside the transaction. Today each call parses two `PRAGMA synchronous`, `BEGIN IMMEDIATE` and `COMMIT` (`control.rs`).
- Done means: C1 with 0 accounts at about half its CPU, before proposal 1.
- Must not break: two callers never lease the same job.
- Test: the existing lease cases; an idle `lease_due` opens no write transaction.
- With proposal 1 in place an idle node hardly calls `lease_due`, so this then only helps a busy one.

**Left out:** a build with LTO (never measured here), requesting the next page while storing the last one (imports are already 6,000 events a second against a local fake), and one request for all collections of a DAV account. The last would cut requests by the number of collections but needs a new `Provider` method, which **is** in the frozen contract.

## 6. Regression gate

Times are noisy on a shared machine; counts are not. The gate should judge counts and only report times.

Five smoke runs in a row on the loaded machine (measured; the runs shared it with other builds):

| Value | Range (five runs; the values after #138 three) | Proposed limit |
| --- | --- | --- |
| C2 written per poll, sync-token and ctag | 58.4 to 59.0 KiB | 70 KiB |
| C2 written per poll, ETags only and nothing | 85.0 to 90.4 KiB | 110 KiB |
| C2 requests per poll, sync-token, ctag and ETags only | 1, always | exactly 1 |
| C2 requests per poll, nothing | 2.00, once 2.18 after #140 | 2.5 |
| C3 written per imported event, DAV and Google | 32.1 to 34.2 and 38.1 to 39.1 KiB | 42 and 48 KiB |
| C3 requests per imported event, DAV and Google | 0.50 to 0.54 and 0.21 to 0.23 | 0.65 and 0.30 |
| C3 written per create through the API, DAV | 193 to 232 KiB | 300 KiB |
| C4 written per update | 52.0 to 52.6 KiB | 65 KiB |
| C1 RSS with 2 accounts (their writers still open) | 21.0 to 22.0 MiB | 30 MiB |
| C1 CPU with 0 accounts | 5 to 10 ms/s (10 ms clock ticks over 2 s); 0 after #139 | 5 ms/s, one tick |
| C1 written with 0 accounts | 0.2 to 0.3 KiB/s; 0.0 after #139 | 0.1 KiB/s |
| C3 written per change in a Google burst: creates, updates, deletes | 15.5 to 21.7, 17.6 to 33.2, 16.0 to 22.8 KiB; after #138 8.9 to 9.3, 10.1 to 14.0, 4.8 to 5.3 KiB | 12, 18 and 7 KiB |
| Other bursts, single updates, every time in ms | up to 2.3 times apart | report only |

- **Where:** a step in `scripts/ci/steps.toml` once #132 is merged, in the `bench` group next to `bench-smoke`: `target/release/bench --smoke --only C1,C2,C3,C4`. C1 to C4 at smoke size take about 60 s, nearly all of it waiting; the build is shared with `bench-smoke`.
- **How:** give the `Row`s of these groups budgets like the other benchmarks have; a value over its budget fails `bench` already. No retries, no comparison with an earlier run.
- **Thresholds** are ceilings to lower with each proposal: when one lands, set its limit to about 1.3 times the new value in the same change. The limits for the idle node and the Google bursts are already those after #138 and #139.
- **Commits per operation** are counted exactly by `crates/musubi-engine/tests/cases/cost.rs` (a delivered edit, a notification, a sync), on every run of the engine tests and under any load. One commit more fails it.
- **Syncs are not covered by this gate**, and written bytes do not stand in for them: a commit writes the same page with `synchronous=NORMAL` and with `FULL`, so a sync more or less does not show. The commit counts above do not see a commit that changes from `NORMAL` to `FULL` either. Count the syncs in the release run, with `perf stat -e syscalls:sys_enter_fdatasync,syscalls:sys_enter_fsync` where root is available (this machine allows it only to root) or else with `strace` limited to those two calls.
- **Release only:** the full C1 to C5, under `heavy --measure`, compared by eye with this report.

## 7. After #138, #139 and #140

Measured on 2026-12-23. "Before" is `a92817e`, whose node is that of `28a9952`; "#138" is `6732dc5`, "#138 and #139" `d32b7e0`, "all three" and "after" `a65f432`. Bench and machine are the same.

**Idle node** (C1 at full size, 30 s each, load 1.5 to 6.6), CPU in ms/s:

| Accounts | Before | #138 and #139 | All three |
| --- | --- | --- | --- |
| 0 | 9.67 | 0.33 | 0 |
| 1 | 10.67 | 1.00 | 0 |
| 16 | 11.00 | 1.67 | 0 |
| 64 | 14.67 | 3.67 | 0.33 |
| 256 | 15.33 | 4.00 | 0 |

- One clock tick is 0.33 ms/s here, so 0 means less than that, not nothing.
- "Written" falls from 0.3 KiB/s to 0.0: the 40 wake-ups a second are gone.
- What #139 leaves at 16 accounts and more is the checkpointer; #140 removes it.

**Google bursts** of 3,200 changes (C3 at full size, two rounds of each state in turn, load 4 to 11), per change:

| | Seconds before | after | CPU ms before | after | Written KiB before | after |
| --- | --- | --- | --- | --- | --- | --- |
| Creates | 75.58, 6.75 | 3.16, 4.13 | 2.869, 0.900 | 0.412, 0.531 | 74.9, 38.8 | 21.7, 25.7 |
| Updates | 44.34, 5.85 | 3.73, 4.57 | 2.062, 0.700 | 0.419, 0.500 | 53.1, 28.9 | 18.9, 18.9 |
| Deletes | 59.32, 5.53 | 0.65, 4.19 | 2.478, 0.669 | 0.247, 0.516 | 50.8, 21.9 | 5.6, 11.6 |

- **Syncs** (`strace` of the sync calls only): the burst of creates needs 512 to 513, 0.16 per change, against 4,732 (1.5) at `de07b3d`; updates 266 to 293 and deletes 276 to 326, about 0.1 per change. The ranges come from the clocks of the trace and of the phases, which match only to about a second. Creates through the API are unchanged: about 9 syncs each over DAV (1,810 for 200), 35 through Google (7,054 for 200).
- **DAV import, 16,000 events:** two of the five runs with all three changes took almost twice as long, the two that alternated with runs of "before". They also sent more requests:

  | Run | Seconds | `sync-collection` REPORTs |
  | --- | --- | --- |
  | Before, two runs | 2.58, 2.51 | 80, 80 |
  | All three, alternating with those | 4.51, 4.80 | 102, 104 |
  | All three, full C1 to C5 | 2.50 | 79 |
  | All three, under `strace` | 2.59, 2.59 | 83, 84 |

  **Cause** (inferred from the code and these counts): the account has four calendars and runs two jobs at once. A job without a free slot went away for exactly one second, even if a slot came free at once, and then competed with the polls of the finished calendars. The extra REPORTs are those polls. The wait is older than the three changes; #161 removes it. Small imports (C3 at smoke size) then take 1.0 instead of 1.9 s, faster in 12 of 12 pairs. At full size on a machine at a load of 18 to 25 it showed no gain (7.6 against 7.2 s, medians of 8), so that it explains these two slow runs is not proven. The Google import moves as much without the changes (2.86 and 5.23 s before).
- The remaining rows of C3 show no clear change. Their times and p50s move between runs of the same binary: the API creates over DAV had a p50 of 75.9 and 12.7 ms before, 58.0 and 73.7 ms after.
- **The writes of the single updates are explained** by a second trace that is kept (956 KiB written per update over DAV, 774 through Google). More than half are answers on sockets: 504 to 524 KiB (DAV) and 578 to 596 KiB (Google). Files are 424 to 463 and 172 to 174 KiB. The ranges come from the second by which the clocks of the trace and of the phases may differ; the sums are within 4 % of what was counted.

**Push to event** (B5, 200 pushes, budget 20 ms for the p99), every full run:

| | p50 ms | p99 ms |
| --- | --- | --- |
| Before | 4.9, 5.2, 5.4, 4.8, 10.4 | 23.1, 37.2, 7.5, 39.2, 41.0 |
| #138 and #139 | 5.0, 4.1, 4.4 | 14.4, 13.6, 8.4 |
| All three | 8.4, 9.3, 9.2, 3.8, 4.2 | 20.5, 18.0, 18.2, 6.0, 20.9 |

- **In the full runs the p99 is not worse.** It misses its budget in four of five runs before and in two of five after.
- **One value is not explained:** a smoke run (worst of 5 pushes) with all three changes gave **2,154.2 ms** with a p50 of 28.8 ms, untraced, at a load of 17 to 21. Its raw result was not kept, so it can only be taken from the notes of that day.
- The worst of the smoke runs that were kept: 1,007.5 ms before (11 runs), 11.9 ms with #138 and #139 (11 runs), 132.4 ms with all three (11 runs).
- **The p50 follows the disk.** In a trace of both later states a push needs the same number of syncs (5.5 and 5.6), and a single sync takes 5 to 9 ms, changing within one run. That #140 adds nothing to the p50 is inferred from this; five runs are too few to measure it.

**Memory** (RSS in MiB, C1 at full size; left out are one run of each state that was swapped out and one of each that ended early, chapter 8):

| Accounts | `de07b3d` | Before | #138 and #139 | All three |
| --- | --- | --- | --- | --- |
| 16 | 39.3 | 39.1, 41.5 | 45.2 | 44.2, 43.5 |
| 64 | 98.9 | 104.4, 98.9 | 114.1 | 112.8, 112.9 |
| 256 | 216.6 | 139.9, 126.7 | 239.7 | 234.0, 153.1 |

- **An idle node holds more memory than before, from 16 accounts on and growing with their number:** 2 to 6 MiB with 16, 8 to 15 MiB with 64. It comes with #138 or #139, not with #140.
- **It is not live heap.** `heaptrack` with 64 accounts finds 63.9 MB in use before, 64.2 MB with #138 and 64.9 MB with all three, so at most 1 MB of the difference. The rest is freed memory that glibc keeps (by exclusion).
- **What holds the heap** (all three changes): 1.0 MB with 0 accounts, 65.0 MB with 64, 61.7 MB with 256. 97 % of it are the SQLite connections of the at most 64 open tenants, about 1 MB per tenant: page caches 35 MB, lookaside 12 MB, prepared statements 11 MB, schemas 4 MB. Threads (24 to 28) and buffers per account do not matter.
- With 256 accounts the same comparison gives 13 to 113 MiB more, but `de07b3d`, without the changes, also reached 217 MiB, so the size of the difference is open there.
- **Restart with 256 tenants** (worst of 5) says nothing about the changes: 1.9 and 19.1 s before, 7.7 s with #138 and #139, 1.7 and 8.3 s with all three.

## 8. Open points

- To run again on a quiet machine: C1 to C5 at full size on the current main. C4 was not repeated after #138 to #140.
- Creating a tenant answered 500 in one memory run before the changes and in one with all three, at the same time. The logs were not kept and six rounds of two nodes creating 256 tenants each did not repeat it, so the cause is not known. #162 logs the cause of such an answer and fixes a creation that answered 201 although its sync had failed.
- Whether proposal 11 still helps a busy node is not measured.
- Nothing here was measured on a small server. Repeat C1 to C3 on one before promising a number of accounts.
- TLS cost and real compression ratios are unknown.
- The remaining memory above the live heap is put down to the allocator by exclusion, not by a heap dump of glibc's free lists.
