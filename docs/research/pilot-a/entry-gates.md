# Pilot A: entry gates (pilot log)

Plan: `docs/plan/pilot-a.md` section 5. Runbook: `docs/ops/pilot-a.md`. Gates run 2026-12-13
against the test accounts only (one Google test account, the iCloud test account of T11); writes
only into `musubi-pilot-…` collections and the canary's contacts.

Deploys (runbook section 7):

| Time (UTC) | Commit | Image | Reason |
| --- | --- | --- | --- |
| 15:51 | `d112848adc4191737af360ea9b9a55e270d844fb` (#111) | `sha256:f40a65597b06…` | first deploy |
| 19:55 | `ca516fe339a0b22fe6fe514a3352d9eadc037c81` (#113) | `sha256:6832f477da19…` | fix of the E7 finding (section 4), CI [49145421583](https://github.com/f-tuma/musubi-sync/actions/runs/49145421583) |

The pinned commit is now `ca516fe`: label `org.opencontainers.image.revision` and Sentry release
`musubi-syncd@ca516fe…` follow it. The schema did not change between the two
(`schema.rs` unchanged). No backup before the second deploy: there is no backup mount yet (E4
deferred); the copy of `main.db` in section 4 is the only one.

## Result

| # | Gate | Result | Evidence |
| --- | --- | --- | --- |
| E1 | CI green on the pinned commit | **PASS** | `ca516fe`: push run [49145421583](https://github.com/f-tuma/musubi-sync/actions/runs/49145421583), `test`, `conformance`, `deny`, `clippy`, `fmt`, `image` green; `bench-smoke` green on PR #113 ([49143128141](https://github.com/f-tuma/musubi-sync/actions/runs/49143128141)). Earlier `d112848`: [49121368699](https://github.com/f-tuma/musubi-sync/actions/runs/49121368699) |
| E2 | Power loss, 200 rounds, on the pinned commit | **PASS** | `ca516fe`: `workflow_dispatch` run [49156605410](https://github.com/f-tuma/musubi-sync/actions/runs/49156605410), job `powerloss`: `ok rounds=200`; `d112848`: [49126060238](https://github.com/f-tuma/musubi-sync/actions/runs/49126060238); section 1 |
| E3 | Backup and restore drill | **DEFERRED** | the owner deferred backups; A3 not run. Since 2026-12-23 done on a made-up node: `restore-drill.md` |
| E4 | Scheduled backup | **DEFERRED** | as E3; no backup timer installed. Since 2026-12-23 not a gate of Pilot A (plan 2.3) |
| E5 | Error reporting, scrubbed | **PASS** | Rustrak events `83310219-5d3b-440e-acc6-5b44007d5f3f` (`d112848`) and `1df63832-4a8c-4989-9c19-124ecf162866` (`ca516fe`); section 2 |
| E6 | Monitoring | **PASS** | two days of hourly captures without a problem, uptime and cron monitors `ok`; section 3 |
| E7 | Verifier and canary, one full cycle | **PASS** on `ca516fe` | canary PASS; verifier FAIL on `d112848` (musubi-sync bug, fixed in #113), PASS on `ca516fe` after a one-off full read; section 4 |
| E8 | Shortcut triage merged | **PASS** | `docs/research/pilot-a/shortcuts.md`, #108 |
| E9 | Stop and rollback rehearsed | **PASS** | section 5 |

**For the redeploy** (`028b7ddf8927b7e01c6db9bc6889bab5486a74d5`, 2026-12-23; `../../ops/pilot-a-redeploy.md`
section 1): E1 **PASS** (`scripts/ci.sh`, 25 of 25 steps), E2 **PASS** (LazyFS and dm-log-writes,
`../phase3/powerloss.md` sections 5 and 6), E3 **PASS** on a made-up node (`restore-drill.md`), E4 not a gate.

The owner started the pilot on the real accounts on 2026-12-14 with E3/E4 still deferred; see
`run-log.md`.

## 1. E2: power loss

`gh workflow run ci.yml --ref main` on each deployed commit (push runs use 30 rounds only):

- `d112848`: run [49126060238](https://github.com/f-tuma/musubi-sync/actions/runs/49126060238),
  `powerloss-syncd: ok rounds=200 acked=710 unacked=35 lost-resent=52`; the nightly of 17:57
  ([49143733803](https://github.com/f-tuma/musubi-sync/actions/runs/49143733803)) green too.
- `ca516fe`: run [49156605410](https://github.com/f-tuma/musubi-sync/actions/runs/49156605410),
  `powerloss-syncd: ok rounds=200 acked=705 unacked=52 lost-resent=44`.

#113 changes no file under `acceptlog` or the outbox.

`git log 2067240..d112848 -- crates/musubi-store-sqlite/src/acceptlog crates/musubi-store-sqlite/src/outbox*`
(since the dm-log-writes run, #96) is not empty:

- `0a6d8ad` (#98) syncs the tenant directory on create;
- `6b642c9` (#99) settles a conflict row's delivery after a crash between commits;
- `fde1f2b` (#103) releases `flock` locks on drop (`LockFile`);
- `a6ef6a4` (#105) hands over a series' exceptions when locate finds the write applied.

None of them changes the order of writes and `fsync`s of the accept log or the outbox (#98 adds a
directory sync, which only strengthens it), so the gate's second condition holds in substance but
not literally; the LazyFS run above covers the current code.

## 2. E5: error reporting

Rustrak project `musubi-syncd-pilot-a` (platform `rust`), DSN in `sentry.dsn` of the node's
`config.json` only, environment `pilot-a`. Alert rule `pilot-a new issue`: new issue → email, at
most every 5 minutes (web UI; the Rustrak MCP has no tool to create alert rules).

Forced `error!` (runbook section 12): a scratch node from the pilot image with the pilot's
`sentry` settings, fresh keys, `/data` on a tmpfs and a 16 KiB tmpfs as backup target;
`POST /v1/admin/backup` failed with `database or disk is full`, logged by `ApiError::internal`
(`crates/musubi-syncd/src/lib.rs:531`). Arrived as issue `MUSUBI-SYNCD-PILOT-A-1`, event
`83310219-5d3b-440e-acc6-5b44007d5f3f`, 80 ms after the log line; commented and resolved.

Fields seen in the event: `message` (`internal error`), `logger`, `level`, `platform`,
`environment`, `release`, `timestamp`, `event_id`, `sdk` (name, version, integration `panic`),
contexts `Rust Tracing Fields` (`error`), `Rust Tracing Location` (`file`, `line`, `module_path`)
and `trace` (`trace_id`, `span_id`); `server_name` empty. No `user`, `request`, `tags`, `extra` or
breadcrumbs. No title, description, address or token.

Repeated after the second deploy with the `ca516fe` image: event
`1df63832-4a8c-4989-9c19-124ecf162866`, release `musubi-syncd@ca516fe…`, the same field list;
the issue reopened as a regression and was resolved again.

Limit: the scratch node held no accounts, so the event had no provider data to scrub; this shows
the transport, the release and environment and the event's shape, not scrubbing on real content.
The pilot node itself has sent no event yet. The first real event in the 14 days gets the same
field check (`report.rs` tests cover the scrubber itself).

## 3. E6: monitoring

- **Uptime:** Rustrak uptime monitor `pilot-a public callback`, `GET` on the public callback path,
  expects `400`, every 5 minutes, down after 2 failures. During the E9 rehearsal the path
  answered `502` (node stopped) and `404` (domains removed). 2026-12-13 16:02 to 2026-12-14
  08:57 UTC: 204 checks, 203 answered `400`, one failed (`404` at 16:22, the E9 rehearsal, below
  the threshold); status `ok`.
- **Stats, account states, disk, failed units:** `scripts/pilot-a/monitor.py` hourly at `:05`
  UTC, checking in to the Rustrak cron monitor `pilot-a-monitor` (runbook section 12). First
  capture 2026-12-13 16:01 UTC: `entities` 220, `items` 220, `head` 556, `main_bytes` 1347584,
  `wal_bytes` 469712, `wal_max_bytes` 469712, `reset_failures` 0, both accounts `active`, disk
  use of the volume's filesystem 43 % (shared with the host's other applications; alert above 80 %).
- **Disk figure:** both readings are right for their time. `disk_used` is
  `shutil.disk_usage` of the volume's mount, i.e. the host's root filesystem (`df` agrees). It
  read 0.43–0.44 until 19:05 UTC on 2026-12-13 and 0.25–0.27 from 20:05 on: dockerd pruned
  unused images at 20:03 UTC, after the second deploy's build, and the build cache is empty
  since. The pilot's own data did not shrink (`main_bytes` grew). The current figure is about 25 %.
- **Two days of output** (gate evidence), `/var/lib/musubi-pilot/monitor/<day>.jsonl`:
  - 2026-12-13: 13 captures (16:01–23:05 UTC, including the E9 rehearsal and the second deploy),
    all with `problems` and `failed_units` empty.
  - 2026-12-14: 9 hourly captures 00:05–08:05 UTC, all with `problems` and `failed_units`
    empty; `reset_failures` 0; `wal_bytes` = `wal_max_bytes` 461472 throughout (flat),
    `truncates` 0; `items` and `entities` 219–221 (the canary's create and delete);
    `head` 936–1392; `main_bytes` 1486848–1654784; both accounts `active`; `disk_used`
    0.247–0.248.
  - Cron monitor `pilot-a-monitor`: 21 check-ins 2026-12-13 16:01 to 2026-12-14 08:05 UTC, all
    `ok`, none missed or timed out; status `ok`.
  - The other timers ran clean in the window: canary hourly, canary report at 00:30, verifier at
    05:00 (`verify-2026-12-14T050010Z.md`: PASS, 0 findings).

## 4. E7: verifier and canary

musubi-pilot at `d69a6a157e148ce327cff172f77588aae021e990` (f-tuma/musubi-pilot #2), on the
pilot host against the node over loopback (runbook section 12).

**First canary attempt** on `68b9484`: exit 2, `DAV: object without data in a query that asked
for it`. iCloud answers a Depth 1 `calendar-query` with a response for the collection itself
(href ending in `/`, `calendar-data` 404) next to the objects; the tool counted it as an object.
Fixed in musubi-pilot #2 (the collection's own href is dropped from every DAV query).

**Canary** 2026-12-13 16:00 UTC: **PASS**, 34 operations, 0 count mismatches, 0 rejected, every
create, update and delete on all six targets `synced`, both daily series (Google and iCloud) with
one changed occurrence listed once. Latency (write confirmed by the provider): DAV median 650 ms,
p95 762 ms (13 samples); Google median 376 ms, p95 1702 ms (21). One object left at the provider
from the failed first attempt (iCloud event, cycle `20261213T15-i-event-create`), for the cleanup.

**Verifier** 2026-12-13 16:00:38 UTC (waited the full `sync_wait_seconds` 900): **FAIL**, one
finding, in the Google pilot events collection: one object only in syncd. The other 12
collections of the two accounts (3 pilot, 9 others, 219 objects) are equal.

The finding is a musubi-sync bug. The canary created a Google series, changed its 2026-12-15
occurrence (an exception event `<series>_20261215T100000Z` at Google), then deleted the series
through syncd (synced 16:00:09). Google's sync-token feed then reports the exception with
`status: cancelled` and `recurringEventId`. syncd keeps it as a live entity (rev 2, not a
tombstone, `status: cancelled`): `EventMeta::is_deleted` in
`crates/musubi-google/src/provider.rs` treats a cancelled event with `recurringEventId` as a
removed occurrence of a live series, also when the series itself is gone. Google's full
`events.list` does not return it, so syncd holds a cancelled occurrence of a series that does not
exist; it stays until a full resync. Every daily canary series adds one. Related to, but not the
case of, the watched `deliver.rs:857` row in `shortcuts.md`.

**Fix:** musubi-sync #113 (`ca516fe`): the last page of a delta removes the exceptions whose
series is gone. Google does not send an existing orphan again, so it needs a full read of the
collection.

**One-off manual step on test data** (2026-12-13 19:53 UTC, during the second deploy): syncd has
no supported way to force a full read of a collection (no API route; a reconnect's discovery
leaves cursors alone); that is a follow-up, not part of this PR. With the canary stopped and the
node scaled to 0, `main.db` of the tenant was copied (SQLite backup API, as uid 10001) to
`/root/musubi-pilot-a-cursor-reset-20261213/main.db` on the pilot host, then
`UPDATE collections SET cursor = NULL` on the one row of the Google pilot events calendar
(checked: exactly one row). On start the engine ran a background full read of that collection
(`full_read_at` 19:55:34); the orphan item is a tombstone since.

**Verifier rerun** 2026-12-13 19:58:25 UTC on `ca516fe`: **PASS**, 0 findings in all 13
collections, no changes outside the pilot collections (G3). The canary kept running hourly
(17:20, 18:20, 19:20 without findings) and resumed after the deploy. The daily series of
2026-12-14 is the first one whose deletion runs through the fix live.

## 5. E9: stop and rollback rehearsal

Runbook section 11 on the pilot host, 2026-12-13 16:21–16:24 UTC, test accounts:

1. **Pause writes:** `musubi-pilot canary stop` (`STOP` written); no non-terminal mutation in the
   ledger, so nothing to wait for and nothing uncertain.
2. **Stop the node:** `docker service scale "$APP=0"` converged in 10 s, the task `Shutdown`,
   exit code 0; bridge stopped; the private API refused connections.
3. **Keep:** volume `musubi-pilot-data` kept; no backup timer exists (E4 deferred).
4. **Cut access:** both public domains deleted in Dokploy; callback and webhook paths answered
   `404`. Google access was **not** revoked: the test account's *Linked apps* page lists the
   pilot client under its consent screen's domain, and *Delete all* there would remove every app
   of that domain from the account, which could reach beyond the pilot; the runbook now says to
   check this first. The Apple app-specific password was not revoked: it belongs to the shared T11
   test account. Neither step touches data.
5. **Collections:** left in place.
6. **After 30 days:** not applicable to a rehearsal.

Rehearsed on `d112848`; the procedure does not depend on the commit, and the second deploy
(section 4) repeated steps 1 and 2 on `ca516fe` (canary stop, scale to 0, clean stop).

Back up: domains recreated, `scale "$APP=1"` (same image digest), bridge started,
`canary resume`; probes `400`/`400`/`404`, private API `401`, both accounts `active`, monitor
clean. The uptime monitor saw one failure (below its threshold of 2).

## 6. Runbook corrections (this PR)

- `jq` replaced by `python3` (sections 2 and 11): the pilot host (Ubuntu) has no `jq`.
- `tailscale serve` flags verified (Tailscale 1.104.5), section 6.2.
- Google *Linked apps* step made concrete (section 11, step 4) and a "bring back" note added.
- New section 12: monitoring (Rustrak alert, uptime, cron monitor, `monitor.py`) and how the
  verifier and canary run on the host.

## 7. What runs where

All on the pilot host, beside Musubi production, touching none of its applications or volumes:
Dokploy project `musubi-sync pilot A`, application `musubi-syncd` (`$APP` =
`musubi-pilot-a-bsvqr9`), branch `deploy/pilot-a` pinned at the commit above, autodeploy off,
one replica, stop-first; volume `musubi-pilot-data`; config in `/etc/musubi-pilot-a/`; bridge
container `musubi-pilot-bridge`; `tailscale serve` on port 8443; units `musubi-pilot-monitor`,
`musubi-pilot-canary`, `musubi-pilot-verify`, `musubi-pilot-canary-report` (timers). Rustrak
project `musubi-syncd-pilot-a` with its alert rule, uptime monitor and cron monitor.
