# Performance baseline, December 2026

Where the node spends CPU, memory, disk and network, per account and per operation, and what to do first so that it fits a small server.
Measured on 2026-12-22 at `de07b3d` plus the bench code of this change; no production code changed.
Each claim is **measured**, **inferred** (from code or from the numbers next to it) or a **guess**.

## 1. Summary

- **An idle node costs about 1 % of a core whatever it holds** (measured: 9.3 ms CPU/s with no account, 13.0 ms/s with 256; Pilot A: 1.43 %). Nearly all of it is a scheduler that opens a write transaction 40 times a second to find nothing due. An idle account by itself costs next to nothing.
- **Memory follows open tenants, not data**: about 1.3 MiB of RSS each up to the cap of 64 open ones. Past the cap RSS keeps growing (217 MiB at 256) although only 59 MB is live; the rest is freed memory the allocator keeps.
- **A poll that finds nothing writes 60 KiB and syncs the disk about 6 times**; against a server without sync-token and ctag it writes 563 KiB. The request itself is small: 0.4 KiB down.
- **Bulk work is cheap**: 0.04 to 0.07 ms CPU per event for imports and DAV bursts. SQLite is the largest stage, parsing the second.
- **Google notifications are not**: each one is a synced commit, so a burst of Google changes costs 16 to 26 times the CPU of the same burst over DAV, and 56 times the syncs (creates).
- **The disk is the limit on a small server, not the CPU** (inferred from the sync counts above and in chapter 4).
- None of the ten proposals touches the frozen contract v0.1. The 11 frozen modules (`contract_freeze.rs`) do not include `control.rs` and `store.rs`, the two traits some proposals extend.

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

- **CPU** is `utime + stime` of the node, **written** is `wchar` (what the node hands to `write`), **to disk** is `write_bytes` (what the kernel sends to the device), both from `/proc/<pid>/io`.
- **Stages** come from `perf record` (user space, 999 Hz, frame pointers) on a release build with symbols, cut by the phase times `bench` prints. **Syncs** are `fsync` and `fdatasync` calls counted by `strace`. **Heap** is `heaptrack`. These ran separately; their timings are not used.

**Limits.** The machine is a Core Ultra 7 265K with NVMe and btrfs, shared with other work. C2, C4 and C5 ran at a load average of 1 to 5, C1 at 11 to 17. C3 ran alone in the measurement queue, but other processes kept the load at 41 falling to 21, so its times and CPU are upper values: an earlier run at a load of 2 to 4 gave 0.050 ms for the DAV import and 0.064 ms for the Google import, with the same counts. CPU numbers of a small server will be higher (the pilot's idle CPU is 1.1 to 1.5 times ours). btrfs copies on write, so "to disk" is above what ext4 would show; use "written" to compare. The fakes speak plain HTTP/1.1 without TLS or gzip, so TLS cost is missing.

## 3. Idle node (C1, measured)

| Accounts | CPU ms/s | CPU s/hour | RSS MiB | Anonymous MiB |
| --- | --- | --- | --- | --- |
| 0 | 9.33 | 33.6 | 15.1 | 2.0 |
| 1 | 9.00 | 32.4 | 18.8 | 3.1 |
| 16 | 10.00 | 36.0 | 39.3 | 18.5 |
| 64 | 13.00 | 46.8 | 98.9 | 62.9 |
| 256 | 13.00 | 46.8 | 216.6 | 179.8 |

- **CPU per idle account: about 0.2 s an hour** up to 64 accounts and nothing beyond (inferred from the table). The base is 33 s an hour.
- **Where it goes** (perf): with no account `lease_due` takes 69 %, the scheduler loop 13 %, tokio 14 %. 68 % of the `lease_due` samples are SQLite parsing SQL. With 64 open tenants the WAL checkpointer adds 24 %.
- **Disk:** 0.3 KiB/s written, nothing reaches the device.
- **Heap with 256 accounts:** 59.0 MB live at the end, of which SQLite's page cache is 32.5 MB; peak 172.5 MB, 163 MB of it SQLite. `MALLOC_ARENA_MAX=2` with a trim threshold changed nothing (216.9 MiB).
- **Start:** SIGKILL to listening with 256 tenants took 1,304 ms (worst of 5), about 5 ms per tenant, one after another. Each tenant costs one synced commit in `control.db` (its queued catch-up) and three syncs of its outbox (counted by `strace` with two tenants).

### Against Pilot A

Read-only: `docker stats`, `/proc` of the process and `monitor/*.jsonl`. One tenant, two accounts (Google and iCloud), 4 cores.

| | Bench, 1 account | Pilot A |
| --- | --- | --- |
| CPU | 0.90 % of a core, 32 s/hour | 1.43 % over 5 min, 51 s/hour; 1.33 % since its start; `docker stats` 1.02 and 1.54 % |
| RSS | 18.8 MiB | 28.6 to 29.2 MiB (`docker stats` 34 to 36 MiB, page cache included) |
| Written | 0.3 KiB/s | about 19 KB/s over 5 min |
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

CPU and written bytes come from the profiled run. About 51 KiB and two of the syncs of every poll are `control.db`; the others are `main.db`. The poll records `synced_at` in `main.db`, queues the next poll and completes this one, each in its own synced transaction (`jobs.rs`, `synced`). With ETags only, every listed row is rewritten to mark it seen (`tenant.rs`, `UPDATE items SET seen`).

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

- "Single updates" and "API creates" include what the node does in the meantime. In the single updates that is a poll of all 32 collections every second, so their DAV cost is mostly polling.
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

## 5. Top 10

Ranked by gain against effort and risk. S is up to a day, M up to three. **None touches the frozen contract v0.1.**

**Not in the list because its fix is in review:** pruning the journal (#131). C4 and the pilot's `main.db` both show the growth it stops; rerun C4 with a short retention after it merges. #126 bounds open outboxes and changes the start, so measure proposals 5 and 8 on top of it.

| # | Proposal | Measured now | Expected | Effort | Risk |
| --- | --- | --- | --- | --- | --- |
| 1 | Wake the scheduler by the next due job | 9.3 ms/s idle, 69 % `lease_due` + 13 % loop | under 2 ms/s (inferred) | M | medium: a missed wake-up delays a sync |
| 2 | A repeated notification does not commit | 1.5 syncs per change in a Google burst, 0.03 over DAV | about 0.4 syncs per change (inferred) | S | low |
| 3 | Finish a quiet poll in fewer commits | 60 KiB, 5.9 syncs per poll | about half (inferred) | M | medium: crash between the steps |
| 4 | An unchanged listing writes no rows | 563 KiB per poll of 500 | about 60 KiB, like ctag (inferred) | M | medium: decides what is deleted |
| 5 | Close idle tenants, lighter connections | 1.3 MiB per open tenant | about half (guess) | M | low: reopening costs time |
| 6 | gzip, and `fields` for Google | 0.7 to 1.0 KiB per imported event | 3 to 10 times less (guess; 15.5 times on repetitive test bodies) | S | low: CPU to unpack |
| 7 | Return freed memory | 217 MiB RSS for 59 MB live | near 100 MiB (guess) | S | low, needs an A/B run |
| 8 | Listen before all tenants are caught up | 1,304 ms with 256 tenants | under 200 ms (guess) | M | medium: start order |
| 9 | Checkpoint only a WAL that has something new | 20 to 24 % of idle CPU with 64 open tenants | near 0 (inferred) | S | medium: WAL must stay bounded |
| 10 | Fewer syncs per API write | 10.3 syncs per create over DAV, 5.5 of them the log | about a third fewer (guess) | M | high: durability of accepted writes |

### Spec seeds

**1. Scheduler by next due job**
- Goal: an idle node sleeps until a job is due instead of asking 20 times a second per lane.
- Change: `ControlStore::next_due(lane)`; a lane sleeps until then or until `enqueue`, `reschedule` or an expiring lease wakes it. `lease_due` reads first and opens a write transaction only when something is due.
- Done means: no `lease_due` call in 10 idle seconds; C1 with 0 accounts under 2 ms CPU/s; benchmark B5 (push to sync) not worse.
- Must not break: jobs due while all slots are busy, leases that expire, a clock that jumps, jobs queued by another handle.
- Test: engine tests with the manual clock for each wake source; no fallback tick that would hide a missed one.

**2. Repeated notification without a commit**
- Goal: a notification for a collection whose sync is already queued costs a read.
- Change: `enqueue` looks for an unleased job with the same `dedup` key due no later than the new one and returns its id without writing.
- Done means: 100 notifications for one queued collection cause one synced commit.
- Must not break: a notification that arrives while the sync runs still queues another one.
- Test: control store cases for queued earlier, queued later, leased and expired; a count of `control.db` commits.

**3. Quiet poll in fewer commits**
- Goal: a poll that found nothing costs one synced commit in `control.db` and none in `main.db`.
- Change: `ControlStore::complete_and_enqueue(job, next)` in one transaction; `synced_at` of an unchanged collection is committed without its own sync, as `lease_due` already does.
- Done means: C2 with sync-token at most 3 syncs and 30 KiB per poll.
- Must not break: after a crash the poll is either still queued or its successor is; `synced_at` may be older after a power loss, never newer than the sync.
- Test: a kill point between the two old steps; a LazyFS case for `synced_at`.

**4. Listing without row writes**
- Goal: an ETag listing that found no change writes nothing per item.
- Change: keep the keys seen by a full read outside `items`, in a table of the running read that holds only keys and is emptied at its end; the final step deletes the live rows missing from it.
- Done means: C2 with ETags only under 100 KiB written per poll of 500.
- Must not break: a read interrupted by a crash resumes or starts again and never deletes an item it did not check; the mass-deletion guard.
- Test: the existing full-read and guard cases, plus a crash between pages.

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

**8. Listening before every tenant is caught up**
- Goal: start time does not grow with the number of tenants.
- Change: queue the catch-up of all push channels in one transaction instead of one synced commit each; start the log's replay per tenant on first use and in the background.
- Done means: C1 restart with 256 tenants under 200 ms.
- Must not break: a request for a tenant that is still replaying keeps getting `503 replaying`; no accepted write is lost or applied twice.
- Test: the existing crash and replay tests, and a start with many tenants that counts commits.

**9. Checkpointer**
- Goal: a tenant without new WAL frames costs nothing.
- Change: skip the checkpoint when the WAL has not changed since one that moved every frame; let commits wake the thread instead of a 50 ms sweep.
- Done means: no checkpoint calls in 10 idle seconds with 64 open tenants.
- Must not break: the 64 MB hard limit and the pilot's WAL threshold.
- Test: the existing WAL limit tests, and a count of checkpoints on an idle store.

**10. Syncs per API write**
- Goal: fewer syncs between accepting a write and settling it.
- Change: first trace one write to name each sync. Then let the idle commit record, which no acknowledgement waits for, go out with the next batch, and record the outcome together with what follows it.
- Done means: C3 API creates need a third fewer `fdatasync` calls on the log, p50 not worse.
- Must not break: `202` only after a sync; `Sent` durable before the request leaves; recovery's tail scan stays bounded.
- Test: the LazyFS power-loss suite and `crash_links`-style kill points.

**Left out:** a build with LTO (never measured here), requesting the next page while storing the last one (imports are already 6,000 events a second against a local fake), and one request for all collections of a DAV account. The last would cut requests by the number of collections but needs a new `Provider` method, which **is** in the frozen contract.

## 6. Regression gate

Times are noisy on a shared machine; counts are not. The gate should judge counts and only report times.

Five smoke runs in a row on the loaded machine (measured; the runs shared it with other builds):

| Value | Range over five runs | Proposed limit |
| --- | --- | --- |
| C2 written per poll, sync-token and ctag | 58.4 to 59.0 KiB | 70 KiB |
| C2 written per poll, ETags only and nothing | 85.0 to 90.4 KiB | 110 KiB |
| C2 requests per poll | 1, 1, 1 and 2, always | exactly these |
| C3 written per imported event, DAV and Google | 32.1 to 34.2 and 38.1 to 39.1 KiB | 42 and 48 KiB |
| C3 requests per imported event, DAV and Google | 0.50 to 0.54 and 0.21 to 0.23 | 0.65 and 0.30 |
| C3 written per create through the API, DAV | 193 to 232 KiB | 300 KiB |
| C4 written per update | 52.0 to 52.6 KiB | 65 KiB |
| C1 RSS with 2 accounts | 21.0 to 22.0 MiB | 30 MiB |
| C1 CPU with 0 accounts | 5 to 10 ms/s (10 ms clock ticks over 2 s) | 25 ms/s |
| Bursts, single updates, every time in ms | up to 2.3 times apart | report only |

- **Where:** a step in `scripts/ci/steps.toml` once #132 is merged, in the `bench` group next to `bench-smoke`: `target/release/bench --smoke --only C1,C2,C3,C4`. C1 to C4 at smoke size take about 60 s, nearly all of it waiting; the build is shared with `bench-smoke`.
- **How:** give the `Row`s of these groups budgets like the other benchmarks have; a value over its budget fails `bench` already. No retries, no comparison with an earlier run.
- **Thresholds** are ceilings to lower with each proposal: when one lands, set its limit to about 1.3 times the new value in the same change.
- **Syncs** cannot be counted without `strace`. Written bytes per operation stand in for them: every extra commit adds at least one 4 KiB page.
- **Release only:** the full C1 to C5, under `heavy --measure`, compared by eye with this report.

## 7. Open points

- Nothing here was measured on a small server. Repeat C1 to C3 on one before promising a number of accounts.
- TLS cost and real compression ratios are unknown.
- The remaining memory above the live heap is put down to the allocator by exclusion, not by a heap dump of glibc's free lists.
