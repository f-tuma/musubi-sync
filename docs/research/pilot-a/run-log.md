# Pilot A: run log

Plan: `docs/plan/pilot-a.md` section 6 (14 days). Runbook: `docs/ops/pilot-a.md`. Entry gates:
`entry-gates.md`. The deployed commit is unchanged since the entry gates (`ca516fe`).

## 2026-12-14: switch to the owner's accounts (day 1 of 14)

The owner decided to start the pilot on the real accounts with E3 and E4 (backups) still
deferred; they are run later during the 14 days. Until then there is no backup of the node.

**Accounts (plan Q1).** Google: the owner's real account, connected through syncd's own OAuth
client (runbook section 8). iCloud: the owner's real Apple ID with a new app-specific password.
The iCloud account used for the entry gates turned out to be this same Apple ID, so the iCloud
pilot collections `musubi-pilot-events` (VEVENT) and `musubi-pilot-tasks` (VTODO) from the gates
are reused; the owner created new `musubi-pilot-events` and `musubi-pilot-tasks` in the real
Google account. The second test Google account stays only as RSVP organizer (plan section 6).
Writes go only into these four collections and the canary's `musubi-pilot-…` contacts (Q3).

**Tenant switch** (runbook section 8, "preferably into a new tenant"):

1. Canary, verifier and canary-report timers stopped; `canary stop`.
2. Leftover test object removed by ledger: `canary cleanup` on the test tenant listed one object
   (the iCloud event of the failed first canary attempt, `entry-gates.md` section 4);
   `cleanup --confirm` deleted it through syncd, `synced`; no live item left in either iCloud
   pilot collection.
3. A new tenant with its own admin key, a canary key (`admin`) and a verifier key (`read`), so the
   verifier's counts and the canary ledger start clean.
4. The test tenant removed with `DELETE /v1/admin/tenants/{id}` (`204`; its keys answer `401`
   since). Removal stops channels and deletes local files, never provider objects
   (`shortcuts.md` section 5). Its configs, revoked keys, canary ledger and verifier snapshot are
   archived on the host; the provider credentials that served only it (the verifier's Google token
   for the test account, the old app-specific password) were shredded. The old app-specific
   password is still to be revoked at Apple.
5. iCloud connected from a `0600` body file (shredded after), then Google through
   `POST /v1/accounts` and the owner's consent. Both accounts `active` within a minute.
6. Verifier: a new read-only refresh token (`calendar.readonly`, `tasks.readonly`,
   `contacts.readonly`, checked in the token response) through the verifier's Desktop client;
   its primary calendar matches the one syncd connected. iCloud uses the same app-specific
   password (plan A4).
7. Verifier, canary and monitor configs pointed at the new tenant, the new accounts and the four
   pilot collections plus both address books; timers re-enabled.

**First runs** (by hand, 2026-12-14):

- **Monitor** 10:08 UTC: both accounts `active`, `problems` and `failed_units` empty,
  `reset_failures` 0, `entities` = `items` 237.
- **Canary** 10:08 UTC: 23 operations on all six targets, every create, update and delete
  `synced`, 0 count mismatches, 0 rejected, 0 open, both daily series created with one changed
  occurrence. Latency (write confirmed by the provider): DAV median 570 ms, p95 718 ms
  (12 samples); Google median 417 ms, p95 1942 ms (11), within 2× of K11 10.6 (G9). The day
  report read FAIL only because the Google series' occurrence check waits for a calendar sync
  that starts after the update (README of the canary: "Google series not checked yet"); the
  series is checked and deleted by a later hourly run. `POST /v1/interest` does not
  start that sync on a calendar with a push channel; it came with the next change to the
  calendar, the 11:20 UTC hourly run (the 10:20 run sent nothing: hour 10 was done).
- **Canary, day report after the 11:20 run: PASS**, 42 operations, 0 count mismatches, the
  changed occurrence listed once, series checked and deleted, 0 open, 0 objects left at the
  provider. Latency: DAV median 547 ms, p95 718 ms (21); Google median 417 ms, p95 1921 ms (21).
- **Verifier** 10:10 UTC: **PASS**, 0 findings, 12 collections (4 pilot, 8 others), 239 objects
  on each side; first run, so no G3 comparison yet.

Day 1 of 14 is 2026-12-14. Still deferred: E3 and E4.

## 2026-12-21: unplanned node restarts (day 8), caused by the host

Between 03:07 and 03:29 UTC the host ran out of memory (15.6 GB, no swap). All 8 OOM kills hit
another application on the host, orca-server, which has no memory limit. dockerd stalled, the swarm
agent lost its manager session three times (03:17, 03:22, 03:29), and Swarm replaced every swarm task
on the node, the pilot included. There was no redeploy (same image and service spec), no OOM kill of
syncd and no panic.

- **Node:** each stopped syncd exited 0; running since 03:29:50 with no `ERROR`.
- **Canary:** the 03:20 run timed out before planning anything, so hour 03 is missing. The 04:20 run
  passed. 0 open, 0 count mismatches.
- **Monitor:** `entities` = `items` = 241 and `head` 9373 unchanged across the outage,
  `reset_failures` 0. The 04:05 capture reported the failed canary unit.
- **Verifier** 05:00 UTC: **PASS**.

Neither P0 nor P1; for G5 an explained restart caused by the host. No write was in flight, so it does
not replace the restart drill. The day count is unchanged. For the owner: a memory limit on
orca-server, and swap or an early OOM killer on the host.
