# Pilot A: report (A9), interim draft on day 9 of 14

Data up to 2026-12-22 17:14 UTC. Plan: `docs/plan/pilot-a.md`; log: `run-log.md`; entry gates:
`entry-gates.md`. Deployed commit `ca516fe`, unchanged since the entry gates. Day 1 is 2026-12-14,
day 14 is 2026-12-27.

**[D14]** marks a number that changes by day 14. Claims are *measured* (ledger, reports, monitor),
*reproduced* (a test) or *inferred*. Host paths are relative to `/var/lib/musubi-pilot`.

## 1. Summary

**Pilot A cannot pass by waiting until 2026-12-28, and it should not be closed as passed now.**

- What works: nine daily verifier runs without a finding, 3 611 of 3 614 canary writes `synced`
  **[D14]**, no write seen outside the pilot collections, and an out-of-memory incident on the
  host survived without loss.
- **F1, a syncd bug, breaks G2.** Three deletes ended as `conflict` with nobody else editing, and
  the events are still in the calendar. The same bug can drop a user's second edit and report it
  `synced`. Proposed category: P0, which restarts the 14 days after the fix.
- **F2 crosses a stop threshold.** The database passed twice its day 1 size on 2026-12-17 with
  almost no new items. `shortcuts.md` makes that a P1 that requires pruning.
- Three drills, the weekly RSVP check and the owner's conflicting edits have not been done, and
  there is no backup of the node.

**Recommendation:** stop counting this run. Fix F1 and F2, set up backups in the same deploy, then
start a new 14-day run and do the drills in its first days (section 7).

## 2. Gates

| Gate | State | Evidence | Does waiting help? |
| --- | --- | --- | --- |
| G1 inbound, no loss | **Holds so far, weakly tested** | `reports/verify-*.md` 12-14 to 12-22: all PASS, 0 findings, 12 collections **[D14]** | Little: no owner change in the real collections was seen (section 3) |
| G2 outbound, no loss or duplicate | **Not met** | Ledger: 3 614 terminal, 3 611 `synced`, 3 `conflict` **[D14]**; those 3 events remain after their delete (F1) | No, needs a fix |
| G3 no writes outside pilot collections | **Holds so far** | Verifier: the only change outside the pilot calendars is one iCloud contact, which matches a canary leftover (F4, inferred) | Only repeats it |
| G4 nothing uncertain over 1 h | **Holds so far** | `reports/canary-*.md`: 0 open, 0 uncertain over 1 h | Only repeats it |
| G5 no unexplained errors or restarts | **Holds so far, with an explained exception** | Rustrak: 2 groups, both resolved and explained; no panic; the unplanned restarts on 12-21 came from the host (`run-log.md`) | Only repeats it |
| G6 drills | **Not met** | No record of the day 3 restart or the day 7 `kill -9`; the day 10 restore needs a backup | No, someone must run them |
| G7 push and polling alive | **Holds, one wording question** | Both accounts `active` in every capture. Google refuses push for one non-pilot calendar (F6) | No, needs a decision |
| G8 resource bounds | **Not met** | `monitor/*.jsonl`: WAL at most 1.3 MB, `reset_failures` 0, but the database grows without new items (F2) | No, needs a fix |
| G9 latency (reported, not gated) | **Partly reported** | Section 4; inbound change to SSE time was never measured (F7) | No, needs a measurement |

Entry gates E1, E2 and E5 to E9 passed before day 1. E3 and E4 (backups) were deferred by the
owner and are still open (section 6).

Tasks: A1, A2, A4 to A7 are done. A3 is open (E3, E4). A8 is open again because of F2. A9 is this
draft.

## 3. What the remaining days would add

| Needs calendar time | Seen in 9 days | What days 10 to 14 add |
| --- | --- | --- |
| Access token refresh, push channel renewal | Many times | Repeats |
| A weekend | 12-19 and 12-20 | A second one |
| Google contacts sync token expiry (7 days) | Once, 12-21 10:07: full read, next verifier PASS | Nothing: the next is due 12-28 10:07, after day 14 |
| 14 consecutive days | 9 | The count itself, which F1 restarts if it is P0 |

Not seen yet, and none of it comes from waiting alone:

- an owner change in a real collection, or a real conflict with a second writer;
- the Google RSVP check;
- a planned restart, a `kill -9` during writes, a restore;
- a provider outage or rate limit, an account that must be re-authorized (only chance brings these);
- real provider content inside an error report (the limit noted for E5);
- pruning in operation, which does not exist yet.

## 4. Measurements

**Canary.** 256 operations on 12-14, 436 on 12-15, 438 a day from 12-16 to 12-20, 420 on 12-21
(hour 03 was lost to the host incident). Every day report says PASS with 0 count mismatches. That
PASS hides F1, because the count check skips operations that did not end `synced` (F3).

**Latency**, write confirmed by the provider, median / p95 in ms **[D14]**:

| | K11 | 12-14 | 12-15 | 12-16 | 12-17 | 12-18 | 12-19 | 12-20 | 12-21 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Google | 365 / 1719 | 401 / 1806 | 490 / 1926 | **738** / 1793 | 723 / 1898 | 383 / 1807 | 398 / 1870 | 378 / 1757 | 381 / 1787 |
| iCloud | 560 / 774 | 577 / 798 | 568 / 800 | 572 / 778 | 555 / 763 | 642 / 871 | 563 / 745 | 552 / 751 | 560 / 751 |

**Database** (`main_bytes`, last capture of the day unless noted):

| 12-14 | 12-15 | 12-16 | 12-17 | 12-18 | 12-19 | 12-20 | 12-21 | 12-22 17:05 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1.23 MB | 1.74 | 2.26 | **2.80** | 3.31 | 3.83 | 4.35 | 4.86 | 5.27 **[D14]** |

Items went from 238 to 242 in the same time (+1.7 %).

## 5. Findings

No finding has an issue yet, although the plan asks for one each.

### F1. Our own older state can come back and beat the user's next change (proposed P0)

**Seen (measured).** Google event deletes in the hourly cycles 12-15 08:20, 12-18 16:20 and
12-21 06:20 ended as `conflict` with reason `merge`: 3 of 198 cycles, 1.5 % **[D14]**. The pilot
calendar still holds the three events. No other writer to that calendar is known.

In 189 cycles the delete was based on revision 2, right after our update, and all of them passed.
In 9 cycles something raised the revision to 3 in between; 6 passed and 3 became conflicts.

**Cause (reproduced against the fake provider, engine code identical to `ca516fe`).**

1. A sync page is requested while our update is on its way, so it lists the event before the update.
2. The update is answered and its new state recorded.
3. The older page is committed over it. `ingest` (`jobs.rs`, `ingest.rs`) takes any object whose
   validator differs and does not check whether the delivery worker recorded a newer state since
   the page was requested. The full read has that check only for *missing* items (#106).
4. The provider refuses the delete because its validator is old. The merge then compares the
   provider's state, which is our own update, with the stale base. It looks like a foreign edit, so
   the delete loses (`deliver.rs` `on_conflict`, `merge.rs` `merge3`).

A throwaway test on the K7 test setup gave:

| Before the next change | Result |
| --- | --- |
| Nothing (control) | Delete `synced`, event gone |
| Stale page committed | Delete `conflict`, event stays |
| Provider changes only the validator and `updated` | Delete `conflict`, event stays |
| Stale page, then a second title edit | Edit reported `synced`, but the provider keeps the **first** title; one conflict record |

**What is not proven.** Whether the three live cases came from a stale page or from a change of
`updated` alone. Both fit the ledger. The conflict records on the node would decide it; reading them
needs a pilot API key or the database. The fix below covers both.

**Category.** Not a canary artefact and not expected behaviour. It does not heal itself, so it is
not a P1. An accepted change is not carried out, which reads as "any loss". The replaced values are
kept in conflict records and no provider data was destroyed, which is the argument against P0. The
owner decides.

**Fix** (engine only; the frozen contract v0.1 does not appear to be touched):

- In `ingest`, before the commit, find the page's objects whose provider state was recorded by the
  delivery worker after the page was requested and whose validator differs. Fetch those again and
  commit the fetched state; repeat if another recording happened meanwhile. Skipping them instead
  would lose a foreign change made after ours, because the cursor moves on.
- When a delete is compared with the provider's state, ignore a difference in `updated` alone.
- Turn the four cases above into tests in `crates/musubi-engine/tests/cases/k7.rs`, plus one with a
  real foreign edit, which must still win over the delete.

### F2. The database grows without new items (P1 by the plan)

`shortcuts.md` sets the stop at twice the size at the end of day 1 while items grew under 20 %. That
was crossed on 12-17; it is now 4.3 times with 1.7 % more items, about 0.5 MB a day. The size is
harmless today, but the threshold is explicit. `Maintain` is a no-op (`jobs.rs`), and the existing
`TenantStore::prune` is never called.

**Fix:** call `prune` from `Maintain` with a set retention, with a test that old journal entries,
tombstones and unused bodies go and that a client with an older cursor is told to resync.

### F3. The tools did not report F1 or F2 (tool gap)

- The canary's day report passes although deletes ended as `conflict`. **Fix:** check the provider
  count after every terminal state, and fail the report on a conflict the canary did not provoke.
- `scripts/pilot-a/monitor.py` checks neither growth nor `wal_bytes`. **Fix:** add both thresholds
  from `shortcuts.md`, with a test each.

### F4. Two canary objects were left behind (tool gap)

An iCloud contact (cycle 12-14 21h) and an iCloud event (12-15 21h) remain because their creates
took about 30 s and the canary does not continue such a cycle. With F1 that makes five leftovers.
**Fix:** resume an unfinished cycle from the ledger on the next run. Removing the five is a write to
the owner's accounts and needs approval (plan Q9).

### F5. Google was slow on two days (P1 to explain)

The Google median was 738 ms on 12-16, just above twice K11 (730 ms), and 723 ms on 12-17. It has
been normal since 12-18. The cause is unknown. **Next step:** compare the ledger samples per target
for both days with the others, to see whether one kind of object or all of them slowed down.

### F6. One Google calendar cannot have push (decision)

Google answers `pushNotSupportedForRequestedResource` for one non-pilot calendar with 209 events.
It is polled instead, and the verifier passes. Read literally, G7 forbids it. **Fix:** reword G7 to
exempt calendars for which Google refuses push, and stop asking again every day.

### F7. Inbound latency was never measured (gap in G9)

**Fix:** have the canary change an object directly at Google and time the event on syncd's SSE
stream. That needs a write credential for the pilot calendar that syncd does not own.

### Host incident on 2026-12-21

Not a syncd finding; see `run-log.md`. The host needs a memory limit on orca-server and swap or an
early OOM killer, otherwise it can happen again during the next run.

## 6. Backups (E3, E4) and drills (G6)

**What they are.** E3: one backup and restore on the pilot host with the pilot image, copied off the
host, with equal counts and a working write afterwards. E4: a daily backup with an off-host copy,
kept 14 days, with the keys stored elsewhere.

**What they need from the owner:**

1. an off-host SSH target, with a key for the pilot host limited to one directory;
2. confirmation that a copy of `config.json` (it holds the keys) is in the password manager;
3. approval of the host change: a backup volume, which means one redeploy, plus the script and timer
   from `docs/ops/pilot-a.md` section 9.

E4 then needs two scheduled runs, so two days, not fourteen.

**Can the pilot close without them?** Not as passed: both are entry gates, and the G6 restore drill
uses the previous day's backup. The owner can waive them as an accepted risk, but then recovery of a
lost node stays unproven for phase 4.

| Drill | Planned | State |
| --- | --- | --- |
| Planned restart | Day 3 | Not run. The restarts on 12-21 were clean and lost nothing, but no write was in flight |
| `kill -9` during canary writes | Day 7 | Not run |
| Restore into a fresh volume | Day 10 | Blocked by E3 and E4 |

## 7. Recommendation

| Option | Buys | Verdict |
| --- | --- | --- |
| End now as passed | Time | No: G2, G6 and G8 are not met |
| Keep going to day 14 unchanged | Five more days of repeats; F1 adds about one leftover every three days | No |
| **Fix, redeploy, new 14-day run** | A run that can pass | **Recommended** |

1. Fix F1 and F2 as separate PRs with tests; fix the canary and the monitor (F3, F4).
2. The owner provides the three items in section 6.
3. One redeploy with the fixes and the backup volume. Log the new digest. That is the new day 1.
4. In the first week: planned restart, `kill -9` during writes, restore drill, RSVP check, two owner
   edits against a pending canary update, and some ordinary owner edits in the real calendars.
5. The second week runs undisturbed and covers the 7-day token expiry again.

The current node can keep running until that deploy; it does no known harm beyond the leftovers.

If the owner classes F1 as P1, the count continues after the fix, but the drills, the RSVP check and
the restore still have to happen, so the end moves past 12-27 anyway.

**Phase 4 entry:** not recommended on the present evidence.

## 8. Accepted residual risks

None accepted yet. To be filled in at the end of the run. Candidates for a decision: F6, waiving E3
and E4 (not recommended), and event classes that only chance brings, such as a provider outage.
