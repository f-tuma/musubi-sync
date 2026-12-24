# Pilot A: shortcut triage (A7)

Basis: `main` at `2ef15e5`; every line number below is a line of that commit (`git show 2ef15e5:<path>`), not of the current file. Plan: `docs/plan/pilot-a.md` (task A7, entry gate E8).

Every `shortcut:` comment under `crates/` (`grep -rn 'shortcut:' crates`) that code on the pilot path runs is listed here with one verdict:

- **accepted**: the limit holds for Pilot A as scoped (one node, one tenant, phase 3 capabilities, writes only into pilot collections and canary contacts); nothing to watch beyond the pass gates.
- **watched**: the limit can show on real data; the row names the metric or log line that shows it and what counts as a finding.
- **fix**: must change before the pilot starts (task A8); the row gives the reason and a one-line outline.

Result: **no shortcut needs a fix before the pilot.** Seven were watched; the `Maintain` no-op (section 2.1) and two more (marked in section 2) are fixed since, four are watched (section 2), the rest accepted (section 3). Section 4 lists those off the pilot path. Section 5 answers whether tenant removal can change provider objects.

## 1. Correction to the plan

The plan (section 8 A8, section 9) expects `deliver.rs` 1550 to flood Rustrak during a provider outage. It does not: a `Transient` (or `Store`, `Stopped`) error of a delivery returns `Step::Wait` from `provider_error` (`crates/musubi-engine/src/deliver.rs:1552`) and logs nothing; only an `Err` out of `deliver_placement` logs, and that at `warn!` (`deliver.rs:367`), which `report.rs` turns into a breadcrumb, not an event (`crates/musubi-syncd/src/report.rs:74-83`: `error!` is an event, `warn!` and `info!` breadcrumbs). The cost of the missing backoff is provider requests, not Rustrak noise, and an outage is silent in the logs; it shows only as deliveries that stay unsettled. So A8's candidate fix is not needed for the pilot; see the 1550 row. Since S3 a placement backs off (up to 15 min) and an outage logs one `warn!` at its start and one at its end.

## 2. Watched

| Shortcut | Limit on the pilot path | Watched by | Finding when |
| --- | --- | --- | --- |
| `crates/musubi-engine/src/deliver.rs:857` (Google exception hand-over) **Fixed by S3b** (`exceptions.rs`); the row holds for a node built before it. | After a Google series write with changed occurrences, until `resolve_unsure` hands the exceptions over, a sync can ingest the exceptions as items while our overrides stay in the series: the occurrence shows twice. Where `locate` misses, the write is resent and Google refuses it if an instance changed. | Canary daily Google series with one changed occurrence (A6): after the delivery is `synced`, `GET /v1/entities?from=…&to=…` over that day lists the occurrence once. Log line `the exceptions of an applied write cannot be read; they stay in the series` (`deliver.rs:881`, `warn!`, breadcrumb). | The occurrence listed twice after the next sync of the collection: P1 (self-healing only once the hand-over retry runs); still twice after the next delta: P0 (duplicate), triggers the `main.db` hand-over record the comment names. |
| `crates/musubi-engine/src/deliver.rs:1447` (absorbed echo) **Fixed by S3** (`deliver/echo.rs`); the row holds for a node built before it. | A Google Tasks or People create whose echo an ingest saw before the answer: a client edit of that echo in the window fails, `reason: absorbed`, even an edit that did land. | Canary ledger (A6): every delivery that ends `failed` with `reason` `absorbed` (`deliver.rs:1470`). The canary edits only after its create is `synced`, so it should never see one. | Any `absorbed` failure: P1, the update is re-sent by the canary; one whose edit is visible at the provider (reported failed but applied) is a P0-candidate for analysis (wrong terminal state). |
| `crates/musubi-engine/src/deliver.rs:1550` (no per-placement backoff) **Fixed by S3** (`deliver/retry.rs`); the row holds for a node built before it. | During a provider outage every unsettled placement is retried every 15 s (`RECOVERY`, `deliver.rs:62`) and nothing is logged (section 1). Pilot load: at most the canary's few open placements, i.e. a few requests a minute per placement. A `429` takes the `RateLimited` path (`deliver.rs:1539`) and blocks the account until `Retry-After`. | Canary ledger: age of the oldest non-terminal mutation; G4 (`uncertain` older than 1 h). Provider status pages for the outage window. | A non-terminal mutation older than 1 h outside a known provider outage: P1. Google quota errors (`403 rateLimitExceeded` or `429`) caused by the retries: P1, then A8 adds a per-placement backoff. |
| `crates/musubi-engine/src/project.rs:736` (provisional raw layer) | A created item's raw layer is our canonical JSON until the delivery stores the provider's state; its validator is empty. | Verifier (A4): an item with an empty validator, or a JSON body in a DAV collection, counts as in flight, not as a difference. | Such an item still present after its mutation is terminal: P1. |
| `crates/musubi-google/src/write.rs` `PeopleLocks` (one order per node) | A node orders the contact deliveries of one Google user across its tenants, and a data directory has one node (`one_writer.rs`). Musubi production writes the same People account (plan section 4, second writer) and shares no store with the node, so nothing orders the two. | Canary ledger: People deliveries ending `failed`, or `RateLimited` waits on People. | More than one People failure a day not explained by a provoked conflict: P1. |
| `crates/musubi-google/src/write.rs:751` (exception refused as rejected) **Fixed by S3b** (a conflict of that occurrence); the row holds for a node built before it. | Our own earlier write of an instance, applied but never handed over (the 857 case) and changed at Google since, is reported `rejected` with `the occurrence is an exception on Google` although it applied. | Canary ledger: any delivery `rejected` with that message. | Any: P1, and analyse with the 857 row (it means a hand-over failed). |

### 2.1 Fixed: `Maintain` was a no-op (`jobs.rs:126`)

Until this fix nothing called `TenantStore::prune`, so journal entries, tombstoned rows and replaced raw bodies stayed in `main.db`: on day 1 of the pilot it grew 4.3 times while the items grew 1.7 % (finding F2).

- The start of the node and each discovery queue one `Maintain` job per tenant, which runs daily. It removes journal entries, deleted items, resolved conflicts and mutations that ended in a conflict or failed for good, all older than `sync.retention_days` (default 30), and every raw body no item refers to, whatever its age. A deleted item stays while a delivery still needs it; an open conflict always stays.
- It works in bounded transactions and gives the tenant's writer back between them.
- `main.db` does not shrink: SQLite reuses the freed pages. Measured on a synthetic store (240 items of 1.2 KB, every item changed once a day for 120 days, pruned daily): 1.6 MB from day 31 on, 42 MB without pruning. Most of the growth there was replaced raw bodies, so the pilot's file should stop growing with the first run.
- WAL size does not depend on this job: a background thread checkpoints every tenant with a non-empty WAL, and a write that finds 64 MB of WAL resets it (`crates/musubi-store-sqlite/src/storage.rs`).

The G8 stop threshold stays, now as a check that pruning works. From daily `GET /v1/admin/tenants/{id}/stats` (A5): `main_bytes` more than twice its value at the end of day 1 (after the initial sync) while `items` grew less than 20 %, `wal_bytes` above 64 MB at a daily capture, or `reset_failures` above 0 on two consecutive days: P1. Growth from before the fix stays in the file, so on the day it is deployed set `day1` in the monitor's `monitor.json` to that day. Disk use above 80 % of the volume: stop the pilot (section 7 of the plan).

## 3. Accepted

| Shortcut | Why it holds for Pilot A |
| --- | --- |
| `crates/musubi-dav/src/lib.rs:92` | Collections without `sync-collection` are re-recorded after a restart at the cost of one failed report. iCloud supports `sync-collection`. |
| `crates/musubi-dav/src/write.rs:211` (risk R5 window, CalDAV/CardDAV) | Only where `If-Match` is not enforced (`write.rs:11-13`): a synthetic validator (no ETag from the server) or an iCloud CardDAV `DELETE` (`write.rs:281-284`). On the pilot path that is the delete of a canary contact, which the owner does not edit; an edit in the window is lost together with the deleted contact. |
| `crates/musubi-engine/src/attendee.rs:63` | The canary writes no attendees on iCloud; CalDAV collections have no channel, so adding attendees is refused there and replies are refused too (own address `None`, see `crates/musubi-syncd/src/lib.rs:374`). Meeting changes are not a pilot write path (plan 2.2). |
| `crates/musubi-engine/src/ingest.rs:338` | Ended series are re-expanded on each index extension: CPU only, no wrong data. |
| `crates/musubi-engine/src/jobs.rs:1038` | No pipelining of full-read pages: a slower initial sync of large calendars, nothing else. The report (A9) records the initial sync duration. |
| `crates/musubi-engine/src/lib.rs:425`, `:428` and the `collections` map below them | Locks are per process. One replica (Q2), and a second process on the same `data_dir` cannot start: the accept log takes `<dir>/.lock` (`crates/musubi-store-sqlite/src/acceptlog/mod.rs:685-693`, `AcceptLogError::Locked`). The Dokploy app must stop the old container before starting the new one (runbook A2). Lost runtime state costs one extra full read or watch request per restart. |
| `crates/musubi-engine/src/project.rs:438` | Union of carried members matters only with several placements (phase 4). |
| `crates/musubi-google/src/encode.rs:930` | People's own `displayName` wins after the write; canary contacts only. |
| `crates/musubi-google/src/write.rs:420` | A lost answer to a series update costs one resend that finds its instances ours. |
| `crates/musubi-google/src/write.rs:692` (risk R5 window, People delete) | `deleteContact` takes no etag; only canary contacts are deleted, which the owner does not edit; an edit in the window is lost together with the deleted contact. |
| `crates/musubi-google/src/project.rs` (`contact`) | A contact's weddings and other anniversaries and its online services are not written, though People has `events[]` and `imClients[]`: `project` drops them and an edit of one is refused by name. The canary writes neither. |
| `crates/musubi-ical/src/ical/write/reframe.rs` | An event whose end is in another zone than its start (a flight) gets, on an edit of its times, both lines in the start's zone, the end as a `DURATION`: the instants are right, the end's own zone is gone. The canary writes single-zone times. |
| `crates/musubi-ical/src/ical/write/zone.rs:123`, `ical/write.rs:415`, `patch.rs:162`, `:433` | Write-side limits that refuse the write with a named reason (fail closed): an item of exceptions only gets no new override, vCard 2.1 forms are not patched; `zone.rs:123` only checks more years of a zone than needed. The canary writes single-zone times and no attendee changes; a refusal it meets is its own bug, reported as `failed` in its ledger. |
| `crates/musubi-ical/src/ical/write/members.rs` (`participants`) | Any participant change is writable in the codec, but the engine allows only the own attendee's reply, and on CalDAV there is no own address (`lib.rs:374`), so every CalDAV reply is refused. |
| `crates/musubi-ical/src/ical.rs:504` | A `DATE` EXDATE on a timed series with several times a day keeps the other times. Read side; the verifier compares the raw layer, which is unaffected. Any such series the owner notices is a P2. |
| `crates/musubi-model/src/store.rs:1155` | One reserved key form for every provider; mapped to DAV resource names. |
| `crates/musubi-store-sqlite/src/acceptlog/accept.rs:521` | One tenant: one open outbox. |
| `crates/musubi-store-sqlite/src/acceptlog/accept.rs:626` | A tenant delete racing an apply stops the log (fail closed). Tenant deletion is not part of the pilot (plan section 7 step 3). |
| `crates/musubi-store-sqlite/src/acceptlog/mod.rs:58` | The 1 ms group window affects latency only; G9 reports latency. |
| `crates/musubi-store-sqlite/src/acceptlog/mod.rs:519` (whole log in memory for replay) | Segments are deleted once applied and durable after each rotation (64 MB or 1 h, `mod.rs:53-56`; `accept.rs:694-711`), so a start reads at most a few segments. At the pilot's write rate that is well under 64 MB. The disk alert (E6) covers a log that stops rotating. |
| `crates/musubi-store-sqlite/src/acceptlog/restore.rs:16` | 2^40 positions after a backup is out of reach. |
| `crates/musubi-store-sqlite/src/outbox.rs:326` | A crash leaves one hidden file; it goes with the tenant directory. |
| `crates/musubi-store-sqlite/src/outbox.rs:805` | **Fixed** (section 2.1). A `failed` delivery kept its idempotency key taken for good, now for the retention; the canary uses a new key per call. |
| `crates/musubi-store-sqlite/src/schema.rs:165` | `data_dir` is `/data`, UTF-8. |
| `crates/musubi-store-sqlite/src/tenant.rs:915` and `crates/musubi-syncd/src/read.rs:325` | Series past the index are listed in `unindexed` until `ExtendIndex` catches up; the owner's data is far below 10 000 series. |
| `crates/musubi-syncd/src/crypto.rs:51` | Without an OS RNG nothing can run safely. |
| `crates/musubi-syncd/src/lib.rs:374` | CalDAV RSVP is out of scope (plan 2.2); replies are refused, not mis-written. |

## 4. Off the pilot path

Test and benchmark code, not in the `musubi-syncd` binary: `crates/musubi-testkit/**` (`dav.rs:459`, `:1968`, `google.rs:670`, `:1984`, `harness.rs:53`, `lazyfs.rs:150`, `lib.rs:1275`, `bin/bench/main.rs:401`, `:490`), `crates/musubi-google/benches/decode.rs:37`, `crates/musubi-store-sqlite/benches/acceptlog.rs:20`. `crates/musubi-google/src/codec.rs:532` is the doc comment of a test that documents a `uid` limit, not a shortcut itself.

## 5. Can `DELETE /v1/admin/tenants/{id}` change provider objects?

**No.** Tenant removal itself sends no write to any provider object. Its only provider calls are Google `channels.stop` requests.

- The route (`crates/musubi-syncd/src/lib.rs:290`) runs `admin::delete_tenant` (`crates/musubi-syncd/src/admin.rs:62-77`), which calls `remove_tenant` (`admin.rs:79-97`): `Engine::remove_account` for each account, then `ControlStore::delete_tenant` (rows: tombstone on `tenants`, delete from `api_keys`, `accounts`, `oauth_states`, `jobs`, `channels`; `crates/musubi-store-sqlite/src/control.rs:373-386`), `forget_tenant`, the commit bus, and `Storage::delete_tenant`, which removes the tenant directory (`crates/musubi-store-sqlite/src/storage.rs:263-274`).
- `Engine::remove_account` (`crates/musubi-engine/src/lib.rs:643-658`) marks the account `Removing` and runs `removal` (`lib.rs:662-688`): per collection `stop_channels` then `purge_collection`, a local store operation (`crates/musubi-store-sqlite/src/tenant.rs:1342`), then the remaining channels, then `delete_account`.
- `stop_channels` (`lib.rs:695-720`) calls `drop_channels` (`crates/musubi-engine/src/jobs.rs:779-818`), whose only provider call is `PushSource::unsubscribe` (`jobs.rs:810`). Google's is `channels.stop` (`crates/musubi-google/src/push.rs:57-67`, `:111-113`). The DAV provider has no push source (it keeps the default `Provider::push`, which returns `None`, `crates/musubi-model/src/provider.rs:117-119`), so iCloud gets no request at all.
- A removal resumed after a crash runs the same `removal` from the account's `Discover` job (`jobs.rs:152-156`); every other job of a `Removing` account is dropped (`jobs.rs:157-161`).
- Pending mutations are not delivered by the removal: a delivery checks the account state before any provider call and waits unless it is `Active` (`crates/musubi-engine/src/deliver.rs:520-522`); after the tenant is deleted its outbox goes with its directory, and accept-log records of a deleted tenant are skipped (`crates/musubi-store-sqlite/src/acceptlog/accept.rs:625-633`).

One caveat: the delivery path does not take the collection or account lock, so a delivery that passed the `Active` check at `deliver.rs:520` before `remove_account` set `Removing` still finishes its provider write. That is a mutation a client submitted earlier, not something the removal causes. Plan section 7 already covers it: step 1 stops the canary and waits until no mutation is non-terminal before anything else, and step 3 defers the tenant delete until after the analysis.
