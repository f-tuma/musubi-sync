# musubi-sync Pilot A: draft plan

Status: approved by the owner on 2026-12-13 (Q1 real accounts, Q2 separate Dokploy app, Q3 pilot collections only, Q7 14 days; other questions as recommended). Basis: `f-tuma/musubi-sync` main at `2ef15e5`.

Sources: `docs/plan/phase3.md` (K0–K12, 11.2 out of scope, 12.3 risks), `docs/architecture/proposal.md` (4.4, 5.1, 11.1, 11.4), `docs/research/migration-musubi.md` (P8, R1–R10), `docs/research/phase3/{live-k11,live-t9,powerloss}.md`, `docs/contract/v0.md`, Musubi `docs/planning/{sync-refactor-roadmap,calendar-relay-context}.md`.

## 1. Definition

**Pilot A is the first long-running use of `musubi-syncd` on the owner's real accounts, with phase 3 capabilities only (read everything, write to one placement), operated the way a production node will be operated, without any Musubi integration.**

It answers one question that no test so far answers: does a single node keep a correct, loss-free and duplicate-free view of real provider data, and deliver its own writes, over weeks of unattended running, restarts and one restore? K11 and T9 proved correctness in short sessions on objects they created; CI proves it against fakes. Nothing has yet run for days on real data shapes, real token lifetimes, real push channel renewals and real provider outages.

Pilot A is done when the pass gates in section 6 hold for the agreed duration and the pilot report is merged.

### 1.1 Naming overlap with Musubi

Musubi's `calendar-relay-context.md` (gate G4) and `sync-refactor-roadmap.md` (MUSU-44) use "pilot" for a **one-way DAV→Google relay projection** of personal events, built on Musubi's own TypeScript core (C01–C10). That is a different product and, in musubi-sync terms, needs several placements and a rule (phases 4 and 5). Pilot A has nothing of it. Shared ground only: owner-only use, isolated provider collections, explicit list of unsupported operations, pause/cleanup must work. Note also that the roadmap is a historical record (25 Oct 2026) and predates the musubi-sync switch plan (R1–R10). Always say "musubi-sync Pilot A" in Musubi-side documents.

## 2. Scope

### 2.1 In

- One tenant, one user: the owner.
- Google: Calendar (with push), Tasks, People. iCloud: CalDAV events and VTODO, CardDAV.
- Read: initial sync and continuous incremental sync of **all** collections of both accounts (this is where real-data loss would show).
- Write (create, update, delete; series and single occurrence where phase 3 supports it) into **dedicated pilot collections only** (Q3), plus tagged canary contacts.
- Conflicts, uncertain outcomes, `resolve`, as they occur; provoked conflicts by the owner editing pilot objects in provider UIs.
- Google own-attendee RSVP (K8), one scripted check per week with the second test Google account as organizer (addresses owned by the owner, as in T9).
- Operations: container, single replica, one restore drill on a made-up node, error reporting to Rustrak, monitoring.

### 2.2 Explicitly excluded

- Phase 4 and later: several placements, link/fork, attach/detach, fan-out, rules and the "Busy" mask, `local` provider, invitations between tenants, Microsoft Graph, free/busy, OIDC, sharing, federation.
- Musubi integration of any kind: no Musubi code change, no tenant provisioning from Musubi (P1), no token import (P2; R5 decided re-login anyway), no id map (P4), no TS client (P6, R10), no Musubi API rewiring (P7), no deploy into Musubi's compose stack (P8 proper). See section 4.
- Other users or tenants, hosted service, more than one replica, PostgreSQL.
- Collection operations (create/rename/delete calendar), "this and following", moves between collections (phase 3, 11.2; R8 puts them in phase 4).
- CalDAV RSVP and organizer flows: CalDAV channel is `none` (documented `shortcut:` from K8); organizer time change on Google only as observed inbound behavior, not as a pilot write path.
- Release 1.0 criteria: accept latency p99 under 10 ms on a PLP disk, WAL shipping, `restore --replay-log`.
- Contract changes. Contract v0.1 stays frozen; a finding that needs a breaking change stops the pilot (section 7) instead of being patched in.

### 2.3 No backup: an accepted risk

Decided by the owner on 2026-12-23: Pilot A serves only him, so it runs without backups outside the host. **If the host or its disk is lost, the pilot starts a new run from nothing, and the writes accepted but not yet delivered are lost.** The originals of everything else are with Google and iCloud. The local copy made before a deploy stays; it protects the deploy, not the host. Backups (E4) are a gate again before the first user other than the owner.

## 3. Who and what runs where

**Q1. Which accounts?** Recommended: the owner's **real** Google account and real Apple ID (app-specific password), plus the existing second test Google account only as RSVP organizer. Test accounts were already covered by K11/T9; their data is small and synthetic. Alternative: test accounts only (safer, but then the pilot proves little that K11 did not).

**Q2. Where does the node run?** Recommended: **Dokploy on the production server as a separate application, not inside Musubi's `docker-compose.dokploy.yml` stack**, single replica, named volume for `data_dir`, accept log in the same volume (default layout). Reasons: it must run 24/7 for push renewals and token refresh (a laptop sleeps), and it rehearses P8 (image, volume, secret config, single replica, public callback/webhook) without coupling to Musubi's release. Alternative: an always-on home machine as a systemd service with Tailscale Funnel, as in K11 (no container needed, but nothing learnt about deployment).

So: **a container is needed** (task A1). The config JSON (`crates/musubi-syncd/src/config.rs`) is mounted as a Dokploy secret file, mode 0600, never as env or arguments; `SENTRY_DSN` may come from env.

**Q4. Public surface and domain.** Recommended: a dedicated subdomain (not the Musubi API host), where the reverse proxy forwards only `/v1/oauth/google/callback` and `/v1/webhooks/google` from the internet; the rest of `/v1/*` (tenant API, admin, backup) is reachable only over the tailnet or an SSH tunnel. `syncd` has one `listen` address, so the path allow-list lives in the proxy (Traefik under Dokploy; check how Dokploy expresses a path allow-list before A2).

**Q5. Google OAuth client.** Recommended: a separate Google Cloud OAuth client for musubi-sync (R5 already means re-login, so no client sharing with Musubi is needed now), **publishing status "In production", unverified, owner as the only user**. A client in "Testing" status issues refresh tokens that expire after 7 days, which would break the pilot weekly. The scopes are the code's (`calendar.readonly`, `calendar.events`, `tasks`, `contacts`; P11 scope alignment with Musubi is not a Pilot A topic). To confirm: which client and status K11 used.

**Filesystem and disk.** The pilot host's filesystem must be one covered by the dm-log-writes run (ext4, XFS, btrfs `nodatacow`; `powerloss.md` 6). The VPS disk must honour FLUSH/FUA (phase 3 risk R1(c)); this is an assumption to state in the report, not something the pilot can prove.

## 4. What Musubi does: nothing

Given R1 (switch only after phase 7) and R2–R4 (phases 5 and 6 before the switch), Pilot A has **Musubi do nothing**.

- **Shadow read rejected.** Musubi production reading syncd would need P6 (TS client) and P9 (auth model), would put a pre-1.0 service on a production read path, and buys nothing the verifier (A4) does not: the verifier compares syncd against the providers themselves, which is the stronger check.
- **Musubi's client reading syncd rejected.** R6 says clients go through the Musubi server only.
- **Coexistence is a feature.** If the owner's accounts are also connected to Musubi production, Musubi keeps syncing and writing as today. syncd sees those writes as inbound changes, which tests conflicts against a second real writer. Two pollers on one Google account is negligible quota. The only Musubi-side action: none, unless the owner wants a note in Musubi's tracker that this pilot exists (Q6).

**Q6.** Record Pilot A in Musubi's tracker? Recommended: no; this plan and the musubi-sync repo are the record.

## 5. Entry gates

All must hold on the exact commit that is deployed (pinned by image digest; Sentry `release` follows it).

| # | Gate | Evidence |
| --- | --- | --- |
| E1 | CI green on the pinned commit: `test`, `conformance`, `bench-smoke` (Z2 core overhead in budget), `deny` | CI run link or `scripts/ci.sh` summary in the pilot log |
| E2 | Power loss: LazyFS `powerloss` job green on the pinned commit (200 rounds: `scripts/ci.sh --nightly --only powerloss`) and no `acceptlog`/outbox change since the last dm-log-writes run (`powerloss.md` 6) | run link or summary; `git log` of `crates/musubi-store-sqlite/src/acceptlog` since the commit of that run |
| E3 | Backup and restore drill with the pinned commit **on a made-up node** (since 2026-12-23; before, on the pilot host; the report says what that leaves unproven): start node, connect test accounts, write, `musubi-syncd backup`, copy off-host, stop, `restore` into an empty volume, start, entity and item counts equal, a write after restore gets a position above the marker | `docs/research/pilot-a/restore-drill.md` (A3) |
| E4 | **Not for Pilot A** (2.3); a gate before the first user other than the owner. Scheduled backup running: daily `backup` into a dated dir, off-host copy, retention 14 days; config and keys (`token_key`, `signing_key`) stored separately from backups (without `token_key` a restored node cannot use its tokens) | first two scheduled runs listed |
| E5 | Error reporting: Sentry DSN to a Rustrak project for the pilot; one forced `error!` arrives; check that an event carries no titles, descriptions, addresses or tokens (scrubbing in `report.rs`, here on real data) | screenshot-free note in the pilot log: event id and the field list seen |
| E6 | Monitoring: external uptime probe of the public callback path (expects its error status, proves the proxy and node are up); daily `GET /v1/admin/tenants/{id}/stats` captured (`wal_bytes`, `wal_max_bytes`, `items`, `entities`, `reset_failures`); disk usage alert on the volume | A5 output for two days |
| E7 | Verifier (A4) and canary writer (A6) pass one full cycle against the test accounts on the pilot host | their first report |
| E8 | Shortcut triage (A7) merged: every `shortcut:` on the pilot path is listed as accepted, watched, or fixed | doc PR |
| E9 | Stop and rollback procedure (section 7) written and rehearsed once on the test accounts | runbook PR (A2) |

## 6. Running the pilot and pass gates

**Q7. Duration.** Decided: **14 consecutive days** on the real accounts, which covers several Google push channel renewals, many access token refreshes, iCloud polling over weekends and at least one real provider hiccup. A finding of category P0 (below) restarts the clock after its fix; P1 does not.

**Workload.**
- Reads: whatever the owner does in Google and iCloud apps, normally.
- Canary writer (A6), hourly: per target (Google event, task, contact; iCloud event, VTODO, contact) one create, one update, one delete; daily one recurring series with one changed occurrence (Google) and one on iCloud (series via syncd on iCloud is not yet verified live, K11 section 9); every call with an `Idempotency-Key`, recorded in its own ledger before sending. It calls `POST /v1/interest` while running, like an app would.
- Owner, about twice a week: edit a pilot object in the provider UI while a canary update is pending, to produce real conflicts.
- Weekly: Google RSVP check (organizer = second test account invites the owner; owner answers through syncd; organizer sees the answer).
- Drills: day 3 planned restart; day 7 `kill -9` during canary writes. No restore on day 10, because there is no backup (2.3); the E3 drill makes the restored node the running one instead, and lost mutations must answer `410 lost_in_restore` there (phase 3 3.5).

**Pass gates (all over the full duration).**

| # | Outcome | Measured by |
| --- | --- | --- |
| G1 | **Zero data loss, inbound.** Daily verifier: for every collection, the set of provider objects (id/href + etag or content hash, read with its own read-only credentials, not syncd's) equals syncd's items (`GET /v1/items`, raw layer), allowing only objects changed within the last polling interval; every difference is explained or a P0 | A4 daily report |
| G2 | **Zero data loss and zero duplicates, outbound.** Every canary mutation reaches a terminal state (`synced`, `conflict` with a conflict record, or `failed` with a reason that is not a syncd bug); each canary object exists at the provider exactly once while it should and not at all after delete | A6 ledger vs provider listing |
| G3 | **No writes outside pilot collections.** syncd writes only what a mutation names (phase 3 has no rules or fan-out); the canary ledger names only pilot collections and tagged contacts; the verifier shows no etag change in real collections that the owner cannot account for | A4, owner spot check of flagged items |
| G4 | No `uncertain` older than 1 h without a `resolve`; no `Ambiguous` left open | A6 |
| G5 | No unexplained Rustrak error group; no panic; node restarts only planned ones | Rustrak, container restart count |
| G6 | Drills pass: restart and `kill -9` lose no acknowledged mutation and duplicate nothing (the restore is judged in E3) | drill notes in the report |
| G7 | Push and polling stay alive: no Google collection without push for longer than one renewal period; account state stays `active` (no `missing` caused by token expiry) | `GET /v1/accounts/{id}`, A5 |
| G8 | Resource bounds: `wal_bytes` stays under the configured limit, `reset_failures` 0, data dir growth roughly linear with items (`Maintain` prunes daily; threshold in `docs/research/pilot-a/shortcuts.md` 2.1) | A5 |
| G9 | Latency reported, not gated: live "write confirmed by provider" median and p95 per provider from the canary, compared with K11 10.6 (Google 365 / 1 719 ms, iCloud 560 / 774 ms); inbound change → SSE time for Google with push. A regression above 2× the K11 numbers is a P1 to explain | A6, report |

About latency: the phase 3 gate Z2 was reworded (live-k11.md 10.7, accepted): it now bounds **core overhead** against fakes (p95 under 150 ms, median under 50 ms, met in CI), while the proposal's total target (median under 400 ms, p95 under 1 s) is reported only, because the provider itself takes most of it (People writes 1.6 s alone). **Q8.** Keep total latency a non-gate for Pilot A? Recommended: yes (G9 as above).

**Finding categories.** P0: any loss, duplicate, write outside pilot collections, unrecoverable start refusal, secret or personal data in a report. P1: wrong but self-healing behavior, latency regression, noisy errors. P2: cosmetic, docs. Each finding becomes an issue; fixes go through normal PRs and CI; the deployed digest changes only for P0/P1 fixes, each change logged.

## 7. Stop and rollback

Provider data is never touched by stopping. syncd changes provider data only by delivering mutations, so stopping the node and the canary stops all writes.

1. **Pause writes:** stop the canary; wait until its ledger has no non-terminal mutation (or 10 min); record anything left as uncertain with its collection, all of which are pilot collections.
2. **Stop the node:** stop the Dokploy app (SIGTERM). Emergency: stop immediately; the worst case is one uncertain write in a pilot collection.
3. **Keep, do not delete:** keep the volume and the copies made before deploys for 30 days for analysis. Do not call `DELETE /v1/admin/tenants/{id}` before the analysis; to confirm in A7: that tenant removal only stops Google channels and deletes local files, never provider objects.
4. **Cut access:** remove the app's access in the Google account settings; revoke the Apple app-specific password. This touches no data.
5. **Pilot collections and canary contacts:** left in place. Deleting them is a separate cleanup the owner approves explicitly (Q9), done by the canary's cleanup mode or by hand; iCloud resurrects content of a deleted calendar recreated at the same URL (live-k13.md 4.5), so use new names next time.
6. **After 30 days:** delete the volume and those copies (they hold personal data and encrypted tokens), unless the owner extends retention.

Nothing in Musubi needs rolling back, because Musubi did nothing (section 4).

**Q9.** Who deletes pilot collections and canary contacts at the end? Recommended: the canary's cleanup mode, run once after the owner approves the list it prints.

## 8. Tasks

PR-sized, numbered A1–A9. Tools that hold credentials and touch real accounts (A4, A6) live **outside the repository**, like the T/K live scripts (phase 3 11.1): secrets from 0600 files, never arguments; their reports go into `docs/research/pilot-a/`. **Q10.** Keep them out of the repo? Recommended: yes, for consistency with every earlier live check; revisit if a third party should run a pilot.

| # | Task | Where | Depends on |
| --- | --- | --- | --- |
| A1 | **Container image.** Multi-stage `Dockerfile` (release build, non-root user, `/data` volume, config path argument), CI job building it on main; image labelled with the commit. Add an unauthenticated liveness route only if the probe in E6 cannot use the callback path | musubi-sync | — |
| A2 | **Pilot runbook.** `docs/ops/pilot-a.md`: Dokploy app definition, secret config file, proxy path allow-list, OAuth client setup (Q5), deploy and pin procedure, backup schedule (not used by Pilot A, 2.3), stop and rollback (section 7) | musubi-sync docs | A1 |
| A3 | **Restore drill on a made-up node** (E3) and its report | `docs/research/pilot-a/restore-drill.md` | A2 |
| A4 | **Verifier.** Reads providers directly with its own read-only credentials (Google `calendar.readonly`, Tasks and People read scopes; iCloud same app password is acceptable) and syncd's items; per-collection diff with in-flight allowance; daily report | out of repo; reports in repo | — |
| A5 | **Monitoring.** Rustrak project and alert on new issue groups; uptime probe; daily `stats` and account-state capture; disk alert | ops | A2 |
| A6 | **Canary writer.** Hourly workload of section 6, ledger before send, terminal-state wait via `GET /v1/mutations/{id}`, duplicate count at the provider, latency samples, cleanup mode | out of repo | A4 (shares listing code) |
| A7 | **Shortcut triage for the pilot path** (`docs/research/pilot-a/shortcuts.md`): at least `deliver.rs` 857 (Google exception hand-over may show an occurrence twice), 1447 (edited echo reported failed; fixed by S3), 1550 (transient errors retried every 15 s without backoff: Rustrak noise in a provider outage; fixed by S3), `jobs.rs` 126 (`Maintain` is a no-op: no pruning, no maintenance checkpoint), `acceptlog/mod.rs` 519 (whole log held in memory for replay), `musubi-dav/src/write.rs` 211 and `musubi-google/src/write.rs` 692 (risk R5 windows), `attendee.rs` 63 and the CalDAV RSVP `shortcut:` (channel `none`); each accepted, watched (with the metric), or fixed. Also confirms tenant removal never deletes provider objects | musubi-sync docs | — |
| A8 | **Fixes required by A7**, one PR each, only those marked "fix" (candidate: per-placement backoff for 1550 if a provider outage would flood Rustrak) | musubi-sync | A7 |
| A9 | **Pilot report and exit decision**: `docs/research/pilot-a/report.md` with G1–G9 results, drills, findings and their PRs, accepted residual risks, and the recommendation for phase 4 entry | musubi-sync docs | 14 days |

Order: A1, A4, A7 in parallel → A2, A6, A8 → A3, A5 → entry gates E1–E9 without E4 on test accounts → switch the tenant to the real accounts (re-connect, Q1) → 14 days → A9.

## 9. Risks

| Risk | Mitigation |
| --- | --- |
| Real personal data on a shared production server | separate app and volume; API not public (Q4); scrubbed error reports (E5); deletion after 30 days (section 7) |
| Google refresh token expiry or revocation mid-pilot | Q5; G7 watches account state; re-consent is a P1, not a reset |
| Canary floods the owner's real contacts on phones | prefix `musubi-pilot-`, at most a few live at once, deleted within the hour |
| A provider outage makes a node built before S3 retry every 15 s for every placement | A7/A8; Rustrak grouping; S3 backs off per placement |
| Unbounded growth (pruning not keeping up, in-memory replay) over 14 days | G8 metrics; A7 decides the threshold that stops the pilot |
| Second real writer (Musubi production) on the same calendars | intended; conflicts are recorded, never silently overwritten (K11 4) |
| VPS disk not honouring FLUSH/FUA | stated assumption; damage means a new run (2.3) |
| The host or its disk is lost: no backup exists | accepted by the owner on 2026-12-23 (2.3): a new run, and the loss of writes not yet delivered; the originals are with Google and iCloud |

## 10. Open questions for the owner (summary)

| # | Question | Recommended |
| --- | --- | --- |
| Q1 | Real or test accounts | real Google and iCloud of the owner; second test Google account only as RSVP organizer |
| Q2 | Where it runs | separate Dokploy app on the production server, container, single replica |
| Q3 | Writes into real collections | no; only dedicated pilot collections the owner creates in the provider UIs, and tagged canary contacts |
| Q4 | Public surface | dedicated subdomain, only OAuth callback and Google webhook public; API over tailnet |
| Q5 | Google OAuth client | separate client, "In production" unverified, owner only |
| Q6 | Note in Musubi's tracker | no |
| Q7 | Duration | 14 days (decided); P0 restarts the clock |
| Q8 | Total write latency as a gate | no; report against K11, regression above 2× is P1 |
| Q9 | Cleanup of pilot objects at the end | canary cleanup mode after owner approval of the printed list |
| Q10 | Verifier and canary in or out of the repo | out, like earlier live checks; reports in the repo |

Not verified while drafting: which OAuth client and publishing status K11 used; how Dokploy/Traefik expresses a path allow-list; whether tenant removal touches provider objects (A7 checks); the owner's data volume.
