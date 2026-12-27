# Moving server work to the user's devices

Design study, 2026-12-22. No code changed and no benchmark was run for it: every number is taken from
this repository's earlier measurements or derived from them. Checked again against `main` at `6779451`
(2026-12-25): chapter 5 marks the gaps that have been fixed since, with their pull request. The Musubi app was read at `e682dba`
(2026-11-28); its paths start with `musubi:`.

Marks: **[M]** measured in the cited document, **[I]** inferred from measurements or code,
**[G]** a guess to be checked.

## 1. Answer

**Do not move sync compute to clients.** Parsing, diffing, merging and link resolution cost almost
nothing on the server, about two CPU minutes a day for 10 000 accounts [I]. Moved to a client, they
would stop when no device is online and would need provider data the server cannot verify.

What limits the server is not CPU:

| Limit | Evidence | Can a client help? |
| --- | --- | --- |
| Provider quota: Google Tasks allows 50 000 requests/day per project | about 400 lists at the normal polling level, about 35 at the active level [M] (`docs/research/phase2/live-k10.md` ch. 5) | Yes: by saying *which* collections are on screen |
| Memory per account | 173–320 KiB, so 1.7–3.1 GiB for 10 000 accounts [M] (`docs/plan/phase1.md`, B7 and B7n) | No |
| Occurrence index on disk | adding 5 000 tasks, 500 of them open series, grows `main.db` from 11 to 137 MB [M] (`docs/plan/phase2.md`, B3t); most of it is the index [I] | Yes: by expanding series itself |
| Provider latency | median 365–650 ms per live request, against 3.1 ms of our own work per increment [M] (B5) | No |

**Recommendation:** keep the server as the only authority and the only holder of credentials. Use the
client for two things: telling the server what the user is looking at, and rendering from masters.
The first step is an optional list of collections on `POST /v1/interest`. It needs no change to the
frozen contract, and a lying client can at worst cause bounded extra polling of its own account.
Measure first (chapter 6).

## 2. What the server computes today

| Work | Where | Cost | Could a client do it? |
| --- | --- | --- | --- |
| Parsing | `crates/musubi-ical`, `crates/musubi-google` | Google 1.42 µs/event (B8); iCalendar 70–87 MB/s (D3) [M] | Technically; pointless and unverifiable |
| Recurrence expansion | `crates/musubi-recurrence`, called from `crates/musubi-engine/src/ingest.rs` and `jobs.rs` (`extend_index`) | about 0.24 ms per series; 10 000 series in 2.3–2.5 s [M] (`docs/research/phase0/recurrence.md`) | **Yes, for display** |
| Diffing | sync tokens and ETags; an equal validator means no decode and no write (`jobs.rs`, ingest path) | inside the 3.1 ms p50 / 5.3 ms p99 of B5 [M] | No |
| Conflict merge | `crates/musubi-engine/src/merge.rs`, only after a provider answers 412 | a whole conflict cycle against a fake provider has a 10 ms median [M] (`docs/research/phase3/bench-k10.md`, Z8) | Only a preview |
| Link resolution | shared accept log and engine identity rules | no separate measurement; inside B5 [I] | No; it decides across accounts |
| Range reads | `crates/musubi-syncd/src/read.rs` | events for 30 days p99 3.7 ms (B3); with 5 000 tasks 70–74 ms, about half of it canonical JSON (B3t) [M] | **Yes**, from a local replica |
| Search | none in `musubi-syncd` | 0 | **Already there** in the app |
| Polling | `jobs.rs` (`synced`, `adaptive`) | idle collection: 60 / 5 / 1 requests per hour at active / normal / sleeping (D2) [M] | **Only a hint** about what matters now |

**Scale check [I].** 10 000 accounts with 50 changes a day are 500 000 changes. At about 10 µs of
decoding and 0.24 ms of expansion each, that is about two CPU minutes a day. Five collections without
push per account at the normal level add 6 million checks a day (70 per second). Charging every check
the full 3.1 ms of B5 wall time gives 0.22 of a core, which is an upper bound because most checks find
nothing. If one of those five collections is a Google Tasks list, that is 1.2 million requests a day, 24
times the default quota.

**The app already does part of this.** There is no native desktop app; desktop means the web client.

- Expansion: `musubi:packages/calendar/src/recurrence.ts` (rrule.js), used by web, mobile, the widget
  and reminders.
- Search: `musubi:apps/web/src/calendar/components/SearchDialog.tsx`.
- Offline copy: SQLite on mobile (`musubi:apps/client/services/db.ts`), an IndexedDB snapshot on web
  (`musubi:apps/web/src/offline/persister.ts`).
- Asking for freshness: a mobile refresh already makes the server sync the user's providers
  (`musubi:apps/client/hooks/useRefreshData.ts`).

## 3. Candidates

### 3.1 Rules for every candidate

1. Provider tokens and app passwords never leave the core (`docs/architecture/proposal.md` ch. 7).
2. A client message is a **request** or a **hint**, never evidence of what a provider holds. It cannot
   write raw state, move a sync cursor, set an ETag or create a link by assertion.
3. A hint can only add checks. With no client, or with a lying one, every collection is still polled at
   least as often as it would be without that client.
4. The tenant comes from the verified token, never from the body. A collection id that is not in the
   caller's tenant is refused, with the same answer as an unknown id.
5. Writes keep passing the server's full validation: `Idempotency-Key`, `base_rev`, capabilities,
   attendee rules (`crates/musubi-syncd/openapi.yaml`, `/v1/mutations`).

### 3.2 Comparison

| Candidate | Server must still verify | Data the client needs | No client online | Server saving | Verdict |
| --- | --- | --- | --- | --- | --- |
| A. Expansion for display | nothing: the result is never sent back | masters, overrides, time zone rules | nothing changes | part of the index and response size; up to 126 MB in the extreme B3t tenant [I] | **Yes, after measuring** |
| B. Collection-scoped interest | tenant, collection ids, rate limit | collection ids | normal and sleeping polling continue | about 36 % of polls for the example user below [I] | **Yes, first** |
| C. Device calendar change signal | same as B | OS calendar permission | same as B | none; it buys latency | Later, product decision |
| D. Local replica from the journal | scope of every read | canonical documents and a cursor | nothing changes | repeated range reads and full refetches; unmeasured | **Yes, with the R10 client** |
| E. Search | nothing | the replica | nothing changes | none today; avoids building a server index | Keep in the client |
| F. Conflict preview | the whole merge, again | base, mine, theirs | the server merges as today | none | Only as UI |
| G. Parsing, diffing, linking | everything, so the work is done twice | raw provider data | the server must do it anyway | negative | **No** |
| H. Polling by the device | cannot be verified | provider credentials | sync stops | large on paper | **No** |

### 3.3 A: expansion for display

- **Trust.** A wrong expansion misleads only the device that made it. The server keeps its own
  expansion for range queries, rules (phase 5) and free/busy (phase 8).
- **Consistency.** This is the real risk. rrule.js and `musubi-recurrence` are two engines and may
  disagree on DST, `RDATE` or overrides, so two devices could show a meeting at different times. The
  fix is one engine: compile `musubi-recurrence` to WASM for web and to a native library for mobile,
  ship it in the R10 client, and run the same golden vectors in both repositories. Proposal 2.5 already
  plans for this. No such build exists yet.
- **Edits.** A client that edits one occurrence sends its `recurrence_id`; the server checks that it
  belongs to the series.
- **Mobile cost.** One series over five years takes about 0.24 ms on the benchmark desktop [M]. A phone
  expanding a few hundred series for a visible month should need milliseconds [G].
- **Saving.** Dropping occurrence bodies helps responses at once. Disk shrinks only if the server also
  indexes less than five years ahead (`index_forward`, `crates/musubi-engine/src/lib.rs`).

### 3.4 B: collection-scoped interest

Today `POST /v1/interest` has no body and marks the **whole tenant** active for 120 s (`touch` in
`crates/musubi-engine/src/lib.rs`). Two consequences:

- Collections the user is not looking at are polled at the active rate too.
- A touch while the tenant is already active queues nothing, so pull-to-refresh cannot force a check.

Proposed request; the empty body keeps today's meaning:

```json
{ "collections": ["<id>", "<id>"], "check_now": true }
```

- **Levels.** Listed collections use the active bounds, the others the normal ones. With several
  devices, the server uses the union of their live interests.
- **Linked records.** The server, not the client, adds the collections that hold linked placements of
  what is shown. Otherwise one meeting in Google and iCloud would refresh in only one of them, which is
  the opposite of the product goal.
- **`check_now`** queues a sync of the listed collections and merges with a queued job. It has a minimum
  spacing per collection and a budget per tenant and per provider project. Refusal is an explicit
  `429` with `Retry-After`, not silence. Pushed collections may be checked too; hashed ones stay
  excluded, because each check downloads every body.
- **Worst case.** A stolen read token can keep its tenant at the active level. That is already possible
  today; the budget is what stops one tenant from draining the shared Tasks quota.
- **Offline and battery.** One small request a minute while the app is in the foreground, as today.
  None in the background.
- **Saving [I].** Eight collections without push, app open two hours a day, two of them visible:
  1 840 requests a day now, 1 180 with scoping (−36 %). The saving falls to zero if everything is
  visible, which may be common in a calendar app. This is why it must be measured.

### 3.5 C: device calendar as a change signal

iCloud offers no push to third parties. A phone that has the same calendar in the OS could send "this
collection may have changed", with no content, through the same endpoint as B.

- iOS posts [`EKEventStoreChanged`](https://developer.apple.com/documentation/eventkit/updating-with-notifications.md)
  when the calendar database changes. I found no Apple statement that it wakes an app that is not
  running, so assume foreground only [G].
- Android has [`ContentUriTrigger`](https://developer.android.com/reference/androidx/work/Constraints.ContentUriTrigger)
  in WorkManager. I found no official confirmation that it is reliable with `CalendarContract` [G].
- It needs full calendar permission, which exposes every calendar on the phone to the app. The app does
  not ask for it today. That is a high price for a lower latency, so it is a product decision.

### 3.6 D: local replica from the journal

The journal gives every client a durable cursor (`/v1/changes`, `/v1/stream`). Musubi's own stream has
no log, so the web client refetches everything on each connect (`musubi:apps/web/src/api/realtime.ts`).

- **Consistency.** The server's order is the only order. The client re-applies its unsent edits on top
  and drops them when the server answers (proposal 5.8, which also rules out CRDT). A stale edit gets
  `409 stale_revision`; a cursor that is too old gets `410` and a new bootstrap.
- **Data at rest.** The device holds readable calendar data, as it does now. Logout and account removal
  must delete it. Mobile uses plain `expo-sqlite`; encrypting it is a separate Musubi decision.
- **Eviction.** Safari may [delete script-writable storage](https://webkit.org/?p=10218) after seven
  days of Safari use without interaction with the site. The replica must always be rebuildable, and
  unsent edits on web must be shown as unsent.
- **Mobile cost.** Applying only changes costs less radio time than refetching ranges [I]. No background
  stream; catch up from the cursor on resume.

### 3.7 G and H: why not

- **G.** A client that sends parsed or merged provider state is asserting something the server cannot
  check without fetching the same object itself. If the server believes it, one compromised phone can
  corrupt the user's other devices and, through delivery, the providers. If it checks, nothing is saved.
- **"Skip the poll, nothing changed"** is the same assertion. A faulty device could hide changes from
  every other device, so this hint is rejected.
- **H.** The device would need the Google refresh token or the iCloud app password, two devices would
  race on one sync cursor, and sync would stop when the phone sleeps.

## 4. Options

| | Option | Gains | Costs and risks | Frozen contract v0.1 |
| --- | --- | --- | --- | --- |
| 1 | **Measure and tune the server** | removes the real limits; helps with no client online | no visible feature | none |
| 2 | **Hints** (B) | fewer polls, faster visible data, real pull-to-refresh | rate limiting must be right; small gain if everything is visible | none; HTTP API and engine only |
| 3 | **Client renders and holds a replica** (A, D, E) | instant and offline UI, smaller index and responses | one expansion engine on three platforms; needs the API gaps in chapter 5 | none; HTTP API, store and engine only |
| 4 | **Direct client access** (R6 B) for reads and SSE | removes the Musubi proxy hop | needs narrower tokens; reopens R6 = A | none; `control.rs` is not frozen, but the owner decided R6 |
| 5 | **Client-driven, end-to-end encrypted**, server as relay | the server cannot read data | see below | **v1**, and a different product |

The freeze covers the public items of 11 `musubi-model` modules (`docs/contract/v0.md`). The HTTP API,
engine, store, `control.rs`, `journal.rs` and `mutation.rs` are outside it. "None" in the table is read
from that list, not proven by an implementation.

**Why not option 5.** Google and iCloud hold the data in readable form, so encryption would hide it only
from our server, not from the providers. In return:

- Provider credentials move to every device.
- Polling, push webhooks, retries and rules stop when no device is online. Phases 5 and 6 (rules,
  mirroring, invitations) assume a server that works without the app.
- The server cannot validate what it cannot read, so it can no longer protect one device from another.
- The adapter contract assumes the server reads provider objects.

The proposal already lists end-to-end encryption as a non-goal for this reason. Reopening it would be a
product decision. If the concern is trust in the host, self-hosting answers it without these losses.

## 5. Gaps found, and their fixes

These are existing gaps this study ran into. The study fixed none, because code changes were outside the
task. None needs the frozen contract or phase 4.

| Gap | Real fix | Decision needed |
| --- | --- | --- |
| Interest covers the whole tenant, and a repeated touch does nothing | chapter 3.4, with tests for foreign ids, the union of devices and the budget | HTTP API change |
| No counters for provider requests, CPU or memory: `/v1/admin/tenants/{id}/stats` has only sizes and counts | request, byte and outcome counters per provider, kind and level, plus index size, in the stats endpoint (proposal 3.6 and 5.7 ask for this) | HTTP API change |
| `Scope` is only `Read` or `Admin` (`crates/musubi-model/src/control.rs`): whoever may write an event may also connect accounts, and `Read` reaches the whole tenant including raw data | a `Write` scope without account management, optional account and collection limits in the claims, raw data only for `Admin`; unknown scope means refused. Required before option 4 | HTTP API change |
| Events cannot be listed without a time range (`kind=event` answers 400, `crates/musubi-syncd/src/read.rs:362`), so a replica cannot bootstrap | allow the listing of masters and overrides, paged, with the journal cursor it is valid from | HTTP API change |
| `/v1/changes` has no documents, so a replica makes one request per changed entity | `include=canonical` on `/v1/changes`, with the page size limited in bytes | HTTP API change |
| A range read cannot return masters without occurrences | `expand=none`, returning series that can intersect the range, with their overrides | HTTP API change |
| `index_forward` is fixed at five years and not in the `sync` configuration (`crates/musubi-syncd/src/config.rs`) | make it configurable, and expand on demand for ranges past the horizon instead of only listing them in `unindexed` | none beyond approval of the code change |
| **Fixed in #176 (2026-12-25).** Ended series were expanded again by the daily extension when their end was unknown | the end of a finite series is stored in `series_last`, so an ended index is not extended | – |
| **Fixed in #131 (2026-12-23).** `Maintain` did nothing, so `TenantStore::prune` was never called and old journal and raw rows stayed in `main.db` | each tenant prunes daily; `sync.retention_days` sets the period (default 30) | – |
| Every sleeping account occupies memory. **Partly fixed in #163 (2026-12-24):** a tenant nobody opened for 20 minutes is closed, and its connections held about 1 MB of heap (`docs/plan/phase1.md`). The engine's own state per account was not measured again | profile the rest first, then load account state on demand | none beyond approval of the code change |
| Google Tasks quota is shared by the whole project | request a higher quota, which [Google does not guarantee](https://developers.google.com/workspace/tasks/limits), and schedule Tasks polls against a project-wide daily budget so that they slow down evenly instead of failing | acceptable delay for tasks: product decision |
| Generic CalDAV servers are only polled | WebDAV-Push where the server offers it (proposal, after 1.0); check first that it fits `PushSource` in the frozen `provider.rs`, and stop if it does not | phase order; possibly contract |

## 6. Recommendation

### 6.1 Measure first

Pilot A is too small to show load (237 to 242 entities, `main.db` 0.9 to 5.3 MB from 13 to 22 December
[M], `docs/research/perf-baseline-2026-12.md`), but it can show the shape
of real use. Collect for one normal week:

1. Provider requests per day by provider, kind and polling level, and the share that found no change.
2. Share of active-level polls that went to collections not on screen. The app has to report visible
   collections for this, so the first step below also delivers this number.
3. Time from a provider change to the journal, per provider.
4. Share of the occurrence index in `main.db`, and response bytes per range read.
5. CPU seconds and resident memory per account.

Metrics carry counts and ids only, never titles, addresses or tokens. Adding counters is a code change,
and deploying them to the pilot needs the owner's approval.

**What the numbers decide** (thresholds are proposals [G]):

- Under 15 % of active polls off screen: ship `check_now` alone, without scoping the levels.
- Index over half of `main.db` for typical users: do option 3 with a shorter horizon. Otherwise do
  option 3 only for offline use and speed.
- CPU under 5 % of a core per 1 000 accounts: close the topic of compute offload.

### 6.2 Smallest safe first step

One change in `musubi-syncd` and `musubi-engine`: `POST /v1/interest` accepts the optional
`collections` and `check_now`, and the counters from points 1 and 2 are added with it.

- **Done means:** an empty body behaves exactly as today; ids outside the tenant are refused; unlisted
  collections never fall below the normal level; linked collections are included; the budget answers
  `429`; and with no interest at all polling matches today's D2 numbers.
- **Works with R6 = A:** the app tells the Musubi server, which forwards it. Pilot A has no Musubi
  integration, so real visibility data comes only once the app is connected to the core.
- **Rollback:** clients send the empty body again. No stored data changes.

### 6.3 Order after that

1. Server fixes that need no client: Tasks budget, index horizon, memory. Ended series are done (#176).
2. `expand=none`, event listing and documents in `/v1/changes`, together with the R10 client.
3. `musubi-recurrence` as WASM and native, replacing rrule.js in the app.
4. Narrower scopes, and only then R6 B, if the proxy hop proves to be slow.

## 7. Open risks

- CPU per account was never measured on a hosted machine. The "CPU is not the limit" conclusion rests on
  desktop benchmarks, with a margin of roughly two orders of magnitude for changes and less for idle
  checks.
- The split of the 126 MB in B3t between index and task data is inferred, not measured.
- The 36 % saving rests on one invented user profile.
- Background behaviour of the iOS and Android calendar signals is unverified.
