# Cross-provider links: state, hard cases, gaps and next packages

Basis: `main` at `de07b3d`. Research only; no code changed. "Link" here means what the proposal calls **one entity with several placements** (`docs/architecture/proposal.md` chapter 12): one event, task or contact kept as one logical record across several providers.

**Status on `main` at `6779451` (2026-12-25).** This study is a snapshot of `de07b3d`: line numbers and the "Today" columns describe that commit. The [phase 4 plan](../plan/phase4.md) (#133) is built on it and is the current source for phase 4; its chapter 7 carries the contract text for C1 and C2 and leaves C3 out of v0.2. Of the packages in section 5:

| Package | State |
| --- | --- |
| P1 codec projection properties | merged in #134 (2026-12-23); the accept check of #124 refuses a field a provider cannot store before acceptance |
| P2 truthful capability descriptors | open: the DAV descriptor still sets no `recurrence`, `zones`, `reminders`, `tasks` or `field_fidelity` (`crates/musubi-dav/src/lib.rs`) |
| P3 two-provider test world | merged in #130 (2026-12-23) |
| P4 per-placement back-off | merged in #123 (2026-12-22) |
| P5 Google exception hand-over | merged as S3b in #175, #177 and #179 (2026-12-25, schema `MAIN_V8` and `MAIN_V9`) |
| P6 live test T2 | Google and Radicale answered in #136 (2026-12-22, [live-t2.md](phase4/live-t2.md)); iCloud is open |

Decision D1 is taken: phase 4 starts after the Pilot A report (backlog decision D5, 2026-12-22, phase 4 plan chapter 2).

Every statement is marked where it is not read directly from code or docs: **(inferred)** = concluded from what was read, **(not verified)** = not checked in this research.

## 0. Verdict

- The design for links exists and is decided by the owner (proposal chapters 12 and 13, decisions in 12.14 and 11.4). It is a **star**: the entity in the middle holds the truth, each placement converges to it by state-based delivery; placements never sync with each other.
- The code implements **exactly one placement per entity**, on purpose (`crates/musubi-model/src/store.rs:24-25`, `crates/musubi-model/src/placement.rs:3-5`, `docs/plan/phase3.md:713`). The data shape (entity, item, placement, roles, directions, delivery states) is in the schema and API since phase 1, so adding a placement is not a redesign.
- The frozen contract v0.1 carries most of what links need (`project`, `lift`, `encode`, `apply`, `locate`, capabilities). **Three things it cannot express** (section 3, C1–C3): an entity marker on an item we did not create, a lift that keeps the precision a provider cannot store, and photo transfer. All three can be added additively (v0.2) but need the owner's OK.
- Everything else is engine, store and API work that **is phase 4** and must not start without the owner's OK.
- Six packages can start now without either (section 5). They fix real limits of today's single-placement system and remove the largest unknowns before phase 4: codec projection properties, truthful capability descriptors, a two-provider test world, per-placement back-off, the Google exception hand-over, and live test T2.

## 1. What exists today

### 1.1 Identities

Four identities that must not merge (proposal 2.4, `docs/architecture/proposal.md:205-223`):

| Identity | In code | Used for |
| --- | --- | --- |
| `EntityId` | `crates/musubi-model/src/id.rs`, table `entities` | the record applications see; assigned at first ingest, so it survives a later second placement (proposal 12.2) |
| `ItemId` | table `items`, `UNIQUE(collection, key)` (`crates/musubi-store-sqlite/src/schema.rs:41-47`) | one copy at one provider |
| remote key + validator | `RemoteKey`, `Validator` (`crates/musubi-model/src/remote.rs`) | sync and conditional writes |
| `uid` | canonical field; **a label, the engine never joins by it** (`docs/contract/v0.md` chapter 2, "Identita a podmínky zápisu") | correlation views only |

A series exception joins its master by `RemoteObject::master`, not by UID (`crates/musubi-engine/src/ingest.rs`, test `exception_joins_master_by_remote_key_not_uid`).

### 1.2 Store

- `entities(id, kind, rev, seq, tombstone, …)` has **no canonical document** (`schema.rs:35-38`). The entity's document is `items.observed` of its one item (`docs/plan/phase3.md:335`: "`items.observed` ve fázi 1–3 nese kanonický stav entity").
- `placements(id, entity, item UNIQUE, collection, role, direction, projection, origin, delivery, tombstone)` plus `delivered_hash` since schema 4 (`schema.rs:51-54`, `:95-105`). Only the **hash** of the delivered projection is stored, not the projection. There is no `local`, `fidelity` or `delivered` document (proposal 12.2 lists all three).
- `conflicts(entity, placement, field, ours, theirs, base, at, resolved)` (`schema.rs:106-109`) and `conflict_mutations` (`:120-123`).
- Outbox: `mutations(pos, entity, op, collection, base_rev, patch, idem_key, …)` and `deliveries(mutation, placement, remote_key, state, attempts, sent_at, outcome)` with `UNIQUE(mutation, placement)` (`schema.rs:242-257`). Deliveries are already **per placement**.
- Deterministic ids: the placement of a create is derived from `(tenant, accept-log position, collection)` and its reserved remote key is the placement id (`crates/musubi-model/src/store.rs:1151-1181`). A replay, the overlay and the projection derive the same one.
- Store invariant 5: "one entity per item and one placement per entity (phase 1)" (`store.rs:24-25`). `finish_full_read` and `PlacementWrite::gone` tombstone **the entity** when the item is gone (`store.rs:258-266`, `:528-530`); the comment names this as phase-1-only behaviour.

### 1.3 Engine

- **Mutation path** (`docs/plan/phase3.md` 4.1, 5.1): accept log → outbox → projection → delivery worker. Delivery is state-based: project the entity, diff against the provider's last state, `CodecWrite::encode` over the last raw body, conditional write. Several pending mutations leave as one write.
- **Merge** (`crates/musubi-engine/src/merge.rs`, `project.rs:415-430`): three-way per field. Base = the item's last raw state decoded by the provider's codec (`ingest::provider_state`, `crates/musubi-engine/src/ingest.rs:189-198`), not a stored delivered document. Disjoint fields merge; same field → incoming wins and the losing value goes to `conflicts`; maps merge per member (overrides, participants, alerts), lists per element (`docs/plan/phase3.md:337`).
- **What the provider cannot carry** is not an edit of ours (`project::uncarried`, `project.rs:432-470`). The comment at `project.rs:438-441` says the rule is per page codec and must become the union over placements in phase 4.
- **Echo suppression, one placement**: same validator → no decode; validator changed without content change → empty diff, nothing delivered (`docs/plan/phase3.md:345`; test `same_validator_is_unchanged_without_decoding` in `ingest.rs`).
- **Uncertain outcomes**: durable `Sent` record before `apply`; after a crash or a lost answer the engine calls `locate`, never a second `apply` (`crates/musubi-model/src/write.rs:11-16`, `docs/plan/phase3.md` 5.3). Crash tests `crash_write`, `crash_replay`, `crash_dav`, `crash_conflict` in `crates/musubi-syncd/tests/`.
- **Deletion guard on read**: more than `guard_threshold` (20) items missing from a full read are re-fetched one by one before anything is tombstoned (`crates/musubi-engine/src/lib.rs:321-323`, `:375-376`, `jobs.rs:1206-1231`).
- **Finding:** the engine never calls `CodecWrite::lift`. `WriteFn` wraps only `encode` and `project` (`crates/musubi-engine/src/lib.rs:111-121`); the merge decodes the current raw state and runs `merge3` over whole documents. `lift` is implemented by all six codecs (`crates/musubi-google/src/encode.rs:258-264`, `crates/musubi-ical/src/ical/write.rs:110-113`, `crates/musubi-ical/src/vcard/write.rs:50`) and covered only by golden tests (`crates/musubi-ical/tests/patch_golden.rs:221`, `crates/musubi-google/tests/writes_golden.rs:75`). The contract text says the engine calls it (`write.rs:17-19`). For phase 4 `lift` is the central function (proposal 12.4, 12.8) and it has no engine caller and no property test today.

### 1.4 Contract v0.1 (frozen, 11 hashed modules, `docs/contract/v0.md` chapter 5)

What it already gives links:

| Need | Contract item | File |
| --- | --- | --- |
| what a provider can store | `CodecWrite::project(canonical) -> canonical` | `crates/musubi-model/src/write.rs:446` |
| remote change as a patch against what we delivered | `CodecWrite::lift(base, current_raw) -> Patch` | `write.rs:450` |
| lossless write-back | `CodecWrite::encode(base_raw, patch)` | `write.rs:442` |
| idempotent create, recovery | `WriteOp::Create { client_key }`, `locate`, `Located::{Found, Absent, Ambiguous, NotVisibleYet}` | `write.rs:146-180`, `:338-370` |
| conflict as a result, not an error | `ApplyOutcome::Conflict`, conditional writes per kind | `write.rs`, `capability.rs` (`conditional_update`, `conditional_delete`) |
| per-field fidelity, marker, reminders, task limits, scheduling | `ProviderDescriptor::{field_fidelity, hidden_marker, reminders, tasks, scheduling}` | `crates/musubi-model/src/capability.rs:20-52` |
| who sends invitations per collection | `RemoteCollection::scheduling`, `SendUpdates::{All, ExternalOnly}` | `provider.rs:443`, `write.rs:130-141` |

`store`, `control`, `journal`, `placement` and `mutation` are **not** in the contract (`docs/contract/v0.md` chapter 1). Store schema, accept-log record bodies, engine and REST API can change without touching the frozen hashes.

### 1.5 Plan

- Proposal 11.1 (`docs/architecture/proposal.md:902`): **phase 4 = several placements**; phase 5 = rules ("mirror calendar A to B"). Phase 4 entry needs live test T2 (moves) first.
- Phase 4 done-criteria, same line: change on one placement is on the others within 1 s of the notification; disjoint concurrent edits merge; same-field edits leave a conflict record; a lossy placement never destroys richer data (property tests); no loop between two fake servers that normalise differently; no second invitation; `propagate` deletes everywhere only on explicit evidence and mass deletion is held; crash at any time without duplicates or lost links; restore from an older backup converges.
- `docs/research/migration-musubi.md:161`, `:231` (R8): "this and following" and collection operations are added to phase 4.
- `docs/plan/pilot-a.md:33`, `:139`: phase 4 is out of Pilot A; the pilot report (A9) carries the recommendation for phase 4 entry.
- Risk 1 of the proposal (11.3): "correctness of several placements is the most delicate part of the project and has no ready pattern".

## 2. Hard cases

"Design" = what proposal chapter 12 decides. "Today" = what the code does with one placement. "For links" = what is missing.

### 2.1 Field mapping and loss

| Case | Design | Today | For links |
| --- | --- | --- | --- |
| General rule | Entity document is the truth; no placement ever replaces it whole; only diffs change it (12.8). `project` says what a provider carries, `lift` brings a remote change back | A field the only placement cannot carry is **refused before accept** (`unsupported_field`, `crates/musubi-model/src/mutation.rs:21-27`). `project` drops only what the server sets or reorders | `project` must become total: drop or approximate everything the provider cannot store. Today Google Tasks `project_task` keeps a due time, recurrence and alerts (`crates/musubi-google/src/encode.rs:717-725`) and `write_task` refuses them (`:735-743`). An entity richer than Tasks could not be placed there at all (gap G4) |
| Recurrence rules | Shared field; merged per occurrence keyed by original start (12.6) | Google `RecurrenceSupport::Full`, fidelity `Exact` for rules, exclusions, overrides (`crates/musubi-google/src/provider.rs:686-688`); DAV descriptor claims `RecurrenceSupport::None` although the codec reads and writes series (`crates/musubi-dav/src/lib.rs:156`, gap G8) | Lossy time or recurrence placement is refused without `allow_lossy` (12.8, decided). Engine-side check over `project`; no contract change |
| Exceptions | One entity per series; overrides are map members, so edits of two different occurrences on two placements merge | Google stores exceptions as separate items joined by `master`; CalDAV as one resource. After our own Google series write the exceptions must be handed over; until then an occurrence can show twice (`crates/musubi-engine/src/deliver.rs:857`, watched in `docs/research/pilot-a/shortcuts.md` section 2) | A doubled occurrence would be **fanned out** to the other placements as a real change (inferred). Must be closed before fan-out (package P5) |
| "This and following" | not in proposal 12; added to phase 4 by R8 | no mutation kind (`docs/plan/phase3.md:366`) | A split at one provider arrives as "series shortened + new series". The new series is a new item → new trivial entity; nothing links it. Needs a product decision how a split propagates (section 6, D5) |
| Time zones | Shared; zone change is a "when" field | Google has no floating time: a floating timed event gets a zone, fidelity `Approximate` (`provider.rs:678-679`). iCal write refuses several shapes fail-closed: end in another zone, VTIMEZONE only on create, open-ended series zone (`crates/musubi-ical/src/ical/write/members.rs:157`, `:331`, `ical/write/zone.rs:18`) | Floating (iCloud) → Google changes when the event happens for a traveller: refused without `allow_lossy`. The iCal refusals turn into `failed` placements instead of loss (correct, but each is a visible hole; gap G9). Override keys are local `DateTime`s: two providers that return a series in different zones would key the same occurrence differently (inferred, **not verified**; property test in P1) |
| Attendees, RSVP | Scheduling fields only on the one `primary` placement; copies are written **without organizer and attendees and with their own UID**; primary gate before copies (12.9) | One placement, role `primary`. Google: organizer changes with `sendUpdates`, own RSVP by `PATCH` with `If-Match`. CalDAV RSVP is not written (no own address, `crates/musubi-syncd/src/lib.rs:375`). RSVP via syncd is live-unverified (`docs/contract/v0.md` chapter 3) | Copy projection (strip participants, new uid) is an engine-side wrapper around `project`; needs no contract change. Attendees added on a copy by a foreign client → `diverged`, never auto-removed (12.9 rule 6) |
| Alarms | **Placement-local**, never propagated; a new copy is created without reminders (12.3, decided) | `alerts` are part of the entity document and written (Google: relative popup/e-mail, max 5, `provider.rs:751-756`; iCal adds VALARMs only to an item without any, `members.rs:87`) | Alerts must move from the shared document to `placement.local`. With one placement the API can keep showing them on the entity; with two it is per placement (`PATCH /v1/entities/{id}/placements/{pid}`, 12.11). API change, not contract |
| Task hierarchy | Parent link propagates only between providers with separate child items (Google Tasks, CalDAV); first version: no decomposition (12.8) | Read only: Google `parent` → `related_to` (`crates/musubi-google/src/tasks.rs:406`), which is a **Google task id, provider-local**; not written by `encode`. | Propagating a parent needs translating the parent's entity to the target placement's remote id (Google: `tasks.move`; CalDAV: `RELATED-TO` uid), and ordering parents before children. Engine + adapter work; `related_to` holding a remote id is a codec bug for cross-provider use (gap G10) |
| Task ordering | Placement-local (12.3) | Google `position` stays in the raw layer only (`docs/plan/phase2.md:117`). Inserting a task renumbers siblings and changes their validators without a delta entry; a later conditional write gets `Conflict` and takes the merge path (`docs/contract/v0.md` chapter 2) | Correct by design, but each fan-out create into a Tasks list costs one extra `GET` + `PATCH` on the next update of every sibling (inferred). Counts against quota (2.6) |
| Task due | Example 1 of 12.8: entity due 12 Nov 15:00, Google holds the date; user moves the date in Google; `lift` changes the date and **keeps 15:00** | refused at accept | The contract's `lift(base, current)` does not see the entity; it returns `{"due": "<date>"}`, which replaces the whole member. Keeping the time needs codec knowledge of the entity value (gap G5, contract C2) |
| Contact fields | Lists merge per element by normalised value (12.6) | Implemented for one placement (`docs/plan/phase3.md:337`); a list merge writes no conflict row. `pref` and name-component order are "uncarried" for People (`project.rs:432`) | Union-of-carriers rule (`project.rs:438`). Apple labels need an `itemN.` group; an unsupported label is left out of a new line (`crates/musubi-ical/src/vcard/write.rs:348`) → silent loss on a new copy (gap G9) |
| Contact photos | Shared field; binary, stored outside the DB by hash (2.7) | Canonical `Photo::{Uri, Embedded{size,…}}` is a marker only (`crates/musubi-model/src/contact.rs:417-431`); photos are not written (`docs/plan/phase3.md:370`); no blob store | CardDAV carries the photo in the vCard; People needs a separate upload call. The contract has no way to hand photo bytes to an adapter (gap G11, contract C3) |
| Contact groups | Placement-local membership (12.3) | `ContactGroup` is read-only (`write.rs` `KindWrite` has no impl) | Stays local; no gap for links |

### 2.2 Dynamics

| Case | Design | Today | For links |
| --- | --- | --- | --- |
| Two sides change different fields | merged (12.6) | implemented per placement vs. our mutations (`merge::merge3`, conformance `write_conflict_disjoint`) | The same function, with base = `delivered` of that placement. Needs the delivered **document** per placement, not only its hash (G1) |
| Two sides change the same field | the change the core processes later wins; loser goes to a conflict record; provider timestamps are never used (12.6, decided) | incoming wins over ours, conflict row (`write_conflict_same_field`); max 3 merge rounds then `conflict` (`deliver.rs:60`, `:391`) | `ConflictRow.placement = None` means "every placement"; with several it must name the losing ones (`store.rs:496-498`). A provider without push (iCloud) is seen late, so an older edit can win; mitigated only by the record (12.6) |
| Edit on one side, delete on the other | deleted placement ends, edit goes to the rest; edit wins over delete even with `propagate` (12.7) | one placement: incoming delete beats our pending update, the mutation ends `conflict` (`docs/plan/phase3.md:336`) | new logic |
| Delete vs unlink | Default `detach`: only that placement ends. `propagate` is an explicit policy on entity, rule or tenant, with seven safeguards (12.7). App: delete entity = everywhere; `DELETE …/placements/{pid}?remote=delete\|keep` | **An absent item tombstones the entity** (`store.rs:258-266`, `:528-530`). App delete = delete the one item | Highest-risk change: the store operations must detach instead of tombstone once an entity has another placement. Safeguards 1 and 4 have a read-side base today (explicit removals vs. full-read absence; guard at 20). Safeguard 3 (a move is not a delete) needs live test T2 (P6) |
| Loops and echoes | Six rules (12.4): same validator; empty diff; normalisation is not a change (diff only between two consecutive observed states of the same placement); skip the origin; write only a real diff; oscillation breaker → `diverged` | first two rules implemented; "response becomes the observed state" implemented (`Applied` stores raw + validator, `docs/plan/phase3.md:318`) | Origin tracking per revision, comparison against `delivered` per placement, and the oscillation breaker are new. The store keeps only one observed state per item, which is enough (inferred) |
| Link creation | `POST /v1/entities/{id}/placements {collection}` (new copy) or `{item, truth}` (join two entities; no common base, so one side is declared the truth); `dry_run` shows the field diff and lossy fields; never automatic, only suggestions (12.10) | none; `MutationOp::Create { collection }` takes one collection | New accept-log record kinds (place, attach, detach). The log format is not in the contract but is versioned and power-loss tested (`crates/musubi-store-sqlite/src/acceptlog/format.rs`), so each new record needs its recovery test |
| Break-up | detach with `remote=keep` → the item gets a new trivial entity; change feed carries `split_from` / `merged_into` (12.10) | none; `ChangeTarget` has `Entity`, `Placement`, `Collection` (`crates/musubi-model/src/journal.rs:20-27`) | A materialised entity stays materialised (12.2): its document is authored data that no provider can restore (12.12) → backup scope grows |
| Partial provider failure | Entity commits first; placements catch up. Primary or only placement rejects → mutation is reverted; a copy or peer rejects → placement `failed`, entity stands; no automatic compensation (12.5) | only-placement revert implemented (compensating projection, `docs/plan/phase3.md:321`); `Delivery` has all seven states (`placement.rs:53-70`); entity `delivery` summary is the worst placement state (`crates/musubi-syncd/src/read.rs:408-425`) | `wait=primary\|all` exists in shape (`crates/musubi-syncd/src/write.rs:344-373` picks the primary placements). Suspended account → placement `suspended`, nothing deleted (12.7) |
| Rate limits | Fan-out multiplies writes by the number of placements (risk 16) | `RateLimited` blocks the account until `Retry-After` (`deliver.rs:1539`); `Transient` and limiter waits are retried by the fixed 15 s recovery pass **without per-placement back-off** (`deliver.rs:1550`, `shortcuts.md` section 2); People writes are serialised per process only (`crates/musubi-google/src/write.rs:86`). `429`/`503` on write is live-unverified (`docs/contract/v0.md` chapter 3) | With N placements an outage of one provider retries N× as much every 15 s. Fix now (P4) |
| Idempotency after a crash | remote id reserved in the accept transaction; state-based delivery; crash between provider accept and commit → `412` → reload → projections equal → `synced` (12.5) | implemented for one placement and proven (`crash_write`, `crash_replay`, power-loss job) | Placement ids of later "place" operations can use the same derivation (position of the placing mutation + collection). Google Tasks has no client id and no marker: `locate` matches by content and may be `Ambiguous` (`docs/plan/phase3.md:352`) → the application resolves; a link target in Tasks keeps this weakness |
| Restore from an older backup | converges; links recovered from markers (12.10, 13.4) | `lost_in_restore` for mutations (`schema.rs:259`) | No marker with the entity id exists for an attached item (G6, contract C1) |

## 3. Gaps, ranked by user impact

"Needs": **P4** = is phase 4 work (owner's OK to start); **C** = contract change (owner's OK; all three are additive v0.2 by the rules of `docs/contract/v0.md` chapter 4, but they change a frozen hash); **now** = can start today.

| # | Gap | User impact | Needs | Real fix | How it is tested |
| --- | --- | --- | --- | --- | --- |
| G1 | No materialised entity: no `entities.canonical`, no `delivered` document / `local` / `fidelity` per placement, no fan-out, no origin tracking | The feature does not exist | P4 | The next free store schema version (`entities.canonical`, `placements.delivered`, `.local`, `.fidelity`, entity `policy`), fan-out in the projection (the insert-or-ignore step of `docs/plan/phase3.md:233` is already built for it), incoming merge per placement against its `delivered` | Model-based property test: random interleavings of edits on N fake placements and app mutations; invariants of 12.8 plus "all placements' projections equal `project(entity)` at quiescence". Two-fake e2e (P3 world). Crash and power-loss jobs extended with a second account |
| G2 | Remote absence tombstones the entity | With links, a delete (or a mis-detected one) at one provider would remove the record; with `propagate` everywhere. Proposal names mistaken deletes as Musubi's worst bug class (12.7) | P4 | `finish_full_read`, `PageWrite.removals`, `PlacementWrite::gone`: end the placement; tombstone the entity only when it was the last one; `propagate` only on explicit evidence (delta tombstone or `404/410` on direct read), after the account's delta round (move pairing), behind the mass-delete hold | Store contract tests (`crates/musubi-store-sqlite/tests/contract.rs`) for each operation with 1 and 2 placements; fake-server scenarios: account loses access, collection vanishes, move between calendars, 21 deletes in 5 min; property: "no sequence of read failures deletes anything at another provider" |
| G3 | Copies would carry attendees | A second invitation from a second organizer to real people; cannot be undone (risk 2) | P4 | Copy projection in the engine: strip `participants`, fresh `uid`, role gate (primary first), `diverged` when a foreign client adds attendees to a copy | Conformance scenario "one invitation": fake Google and fake DAV count scheduling messages; property: raw body of every `copy` placement has no ATTENDEE/`attendees` |
| G4 | `project` is not total; `encode` refuses what `project` keeps | A richer entity cannot be placed at a weaker provider (task with due time → Google Tasks; event with absolute alarm → Google) | now (P1) | Make every codec's `project` drop or approximate exactly what its `encode` cannot write, so `encode(None, diff({}, project(c)))` never fails and decodes back to `project(c)`. The API keeps refusing lossy **mutations** for a single placement by comparing `project(doc) == doc` instead of relying on `encode` failing | Property tests per codec (P1). Golden files for each approximated field |
| G5 | `lift` cannot keep precision the provider lacks | User moves a Google Tasks due date; the 15:00 kept by iCloud and the entity is wiped everywhere (12.8 example 1); same class: all-day vs timed, absolute alarm vs relative | C (C2) | Additive method `CodecWrite::lift_onto(entity, base, current) -> Patch` with default `= lift(base, current)`; Tasks codec overrides it for `due` | Property of 12.8: "a field marked missing or the missing part of an approximate field is unchanged by any sequence of incoming changes from that placement" |
| G6 | No entity marker on attached items; none at all on Google Tasks | After DB loss or restore from an older backup, links of attached items are gone and rules would create duplicates (12.10, 13.4) | C (C1) | Additive `CodecWrite::mark(raw, marker) -> Raw` and `Codec::marker(raw) -> Option<String>` with defaults (no-op / `None`); Google `extendedProperties.private`, People `clientData`, DAV `X-` property. Google Tasks has no field (phase 0); there the link lives only in the DB and the backup | Conformance: marker round-trips through each target and survives a foreign edit (fake rewrites body); restore test: wipe `main.db`, re-read, links re-formed, no duplicate create |
| G7 | Normalisation loops between two providers | Endless writes, quota burn, flapping values | P4 | Rules 3–6 of 12.4: compare incoming against the previous observed state of the same placement only; deliver only where `project_P(entity) != delivered_P`; oscillation breaker → `diverged` | Two fakes with **different** normalisers (truncate seconds, rewrite HTML, trim title, reorder lists); property: write count is bounded after the last external edit |
| G8 | DAV descriptor claims nothing; Google fidelity covers events only | Applications cannot preview loss today (`GET` capabilities is public API, `capability.rs:1-2`); phase 4 `dry_run` and `allow_lossy` would decide on wrong data | now (P2) | Fill `recurrence`, `zones`, `reminders`, `tasks`, `field_fidelity` per profile in `musubi-dav`; add task and contact fields for Google; a test derives the fidelity of each field from `project` and fails when the descriptor disagrees | Descriptor-vs-codec test in the conformance job, all four targets |
| G9 | Fail-closed write limits of the iCal codec become permanent `failed` placements (zone shapes, VALARM merge, attendee add/remove, labels) | A linked event that hits one of them never converges on the DAV side; the label case loses data silently on a new copy | now for the silent one (in P1); the rest per finding of P1 | Implement the refused shapes that `project` claims to carry, or make `project` stop claiming them. `vcard/write.rs:348`: write the Apple `itemN.X-ABLabel` group | P1 property finds each mismatch; one golden per fixed shape |
| G10 | Task `related_to` holds a provider-local id; parent is never written | Subtasks flatten on every copy | P4 (codec part now, inferred) | Decode keeps the remote parent in the raw layer; the engine resolves parent item → entity → target placement's key and orders parent before child; Google write uses `tasks.move` | Fake Google Tasks with `move`; scenario: tree created at one side appears as a tree at the other |
| G11 | No photo transfer | Linked contacts lose or never get photos | C (C3) + P4 | Blob store keyed by hash (proposal 2.7) and an additive adapter call for photo bytes (People upload / CardDAV inline handled by codec) | Fake People photo endpoint; byte-equality test |
| G12 | "This and following" has no model | A series split at one provider leaves the other with the old series plus nothing | P4 + product decision (D5) | See D5 | — |
| G13 | `Conflict` straight from `apply`, `429` on write, iCloud series and conditional delete via syncd are live-unverified (`docs/contract/v0.md` chapter 3) | Fan-out multiplies exactly these paths | now (owner runs live checks) | Extend the next live check as the contract file already asks ("příští kontrola cestu rozliší") | Live check on **test** accounts, raw script like T13/T14 |

### Contract findings in detail

- **C1 marker.** The canonical types have no extension member (`crates/musubi-model/src/event.rs:44-120`, `contact.rs:33-77`), `WriteOp::Update` carries only `target`, `base`, `body` (`write.rs:163-170`) and `Decoded` only the canonical view (`provider.rs:213-223`). What exists: for items **we create**, the placement id already sits at the provider as the Google event id, the DAV resource name or People `clientData["musubi.placement"]` (`crates/musubi-google/src/write.rs:61-63`), and our `uid` in `extendedProperties.private["musubi.uid"]` (`crates/musubi-google/src/codec.rs:124`). A no-contract alternative is to encode the entity id into the `uid` of created copies; it does not cover attached items or Google Tasks and mixes two identities the proposal keeps apart (2.4). Recommendation: C1 as written.
- **C2 lift with the entity.** `lift` is `(base, current)`; the proposal's is `(entity, old, new)` (12.8). Without it the engine would need per-provider field knowledge, which is what codecs are for. Alternative without contract change: treat any member that is `Approximate` at a placement as read-only there (edit reverted by overwrite, as for a foreign invitation, 12.9 rule 5). That is a product decision (D2).
- **C3 photos.** Only needed when photos are in scope for links; can wait for its own decision.
- **Not a contract change** (checked): per-field fidelity of a placement (derive by diffing `canonical` and `project(canonical)`: member equal = exact, absent = missing, different = approximate); copy projection; `allow_lossy`; delete policy; move pairing; all REST endpoints of 12.11; store schema; accept-log records.

## 4. Test strategy

| Layer | What it proves for links | Exists | To add |
| --- | --- | --- | --- |
| Property tests, codecs | `project` idempotent and total; `decode(encode(project(c)))` projects to `project(c)`; `lift(project(a), encode(a→b))` equals `diff(project(a), project(b))`; unchanged read lifts to `{}` | `crates/musubi-ical/tests/patch_proptest.rs`, `codec_proptest.rs`, `crates/musubi-google/tests/codec_proptest.rs`, `tasks_people_proptest.rs` cover decode and patch targeting, **not** `project`/`lift` | P1 |
| Property tests, engine model | Convergence, no loss of uncarried data, bounded writes, detach-not-delete, one invitation. A pure model (entity + N placement states + per-provider normaliser) driven by random operation sequences, checked against the real merge functions | none (engine tests are case-based: `crates/musubi-engine/tests/cases/`) | phase 4, first package |
| Fakes | Two servers with different normalisation, fault injection after commit, scheduling-message counter, move between collections | `crates/musubi-testkit/src/google.rs`, `dav.rs`; write faults (`google_write_faults.rs`, `dav_write_faults.rs`); one account per world (`crates/musubi-syncd/tests/common/whole.rs:1-4`) | P3 (two accounts, one tenant), normaliser knobs in phase 4 |
| Conformance | Each adapter meets the link-relevant contract: marker round-trip, descriptor truth, copy without attendees, lossy placement refused | 31 scenarios (`crates/musubi-testkit/conformance/`), matrix in `tests/conformance.rs` | P2 now; `link_*` scenarios in phase 4 |
| Crash, power loss | No duplicate and no lost link when killed between any two placements' deliveries | `crash_*` tests, `powerloss` job (`docs/research/phase3/powerloss.md`) | second account in the kill loop, phase 4 |
| Live | Moves (T2), `429`, iCloud series, conditional deletes | T9, T13, T14, K10, K11 | P6 |
| Pilot canary | Real normalisation and latency. After phase 4: one canary event, task and contact linked Google ↔ iCloud in the pilot collections; the verifier compares both raw sides against `project(entity)`; gates: zero duplicates, zero scheduling mail, write count per edit ≤ placements, convergence time reported | canary writes each provider separately (`docs/plan/pilot-a.md:87`) | A link canary is a new pilot (needs owner's OK; nothing in this report touches Pilot A) |

A test that fails only under load is logged and fixed, not retried.

## 5. Packages that can start now

None changes a hashed module, the store schema's link shape, or adds a second placement. Each fixes a limit of today's system.

**P1. Codec projection properties** (G4, G9, base for G5/G7)
- Goal: `project`, `encode`, `lift` of all six codecs (Google event/task/contact, iCal event/task, vCard) satisfy the contract's own statements for arbitrary canonical documents.
- Done means: proptests in `musubi-google` and `musubi-ical` for the four properties of section 4, green; every counter-example fixed in the codec (project made total, or the refused shape written) with a golden file; the accept path refuses a lossy single-placement mutation by `project(doc) != doc`.
- Must not break: single-placement behaviour (`unsupported_field` list for the same inputs; conformance and `crates/musubi-syncd/tests/write.rs` unchanged), contract hashes.
- Test level: crate proptests + conformance job once. Ask first: any change of which fields a mutation is refused for.
- Size: feature. Riskiest: `project` feeds `uncarried` and `delivered_hash`; a changed projection changes hashes of existing placements, so the package must show that a stale hash only causes one no-op comparison, never a write.

**P2. Truthful capability descriptors** (G8)
- Goal: `ProviderDescriptor` of `musubi-dav` (profiles `generic`, `icloud`) and `musubi-google` state what the codecs do, for events, tasks and contacts.
- Done means: DAV fills `recurrence`, `zones`, `reminders`, `tasks`, `field_fidelity`; Google adds task and contact fields; a conformance test derives each field's fidelity from `project` and fails on disagreement.
- Must not break: contract hashes (values only, set in adapters); API shape of capabilities.
- Test level: the new test + conformance job. Ask first: nothing (key naming for task/contact fields is decided by the canonical member names).
- Size: small feature. Depends on P1 for the derived values; can start with the hand-filled ones.

**P3. Two-provider test world** (base for every link test; proves isolation today)
- Goal: one `musubi-syncd` under test with one tenant that has a fake Google account and a fake DAV account at once.
- Done means: `World` in `crates/musubi-syncd/tests/common/` takes both fakes; a test writes to each and asserts that the other fake received **no** request body and no validator changed (Pilot gate G3, "no writes outside what a mutation names", as a CI test); kill-and-restart variant.
- Must not break: existing `whole.rs` users; test code stays in tests.
- Test level: the new tests only. Ask first: nothing.
- Size: small feature.

**P4. Per-placement back-off for deliveries** (`deliver.rs:1550`)
- Goal: a placement whose delivery or `locate` ends `Transient`, `NotVisibleYet` or limiter-wait is retried with exponential back-off and jitter, driven by its own due time, not by the fixed 15 s pass.
- Done means: due time per placement in the worker (woken by a timer on the earliest due, not polling); the `shortcut:` comment and the fixed-interval path for these cases deleted; an outage is logged once per placement at `warn` with the next attempt.
- Must not break: `Sent` is never recorded twice; `RateLimited` still blocks the account; recovery after restart.
- Test level: engine case test with a fake clock (request count over a 10-minute outage is logarithmic, not 40). Ask first: nothing.
- Size: small feature.

**P5. Google exception hand-over record** (`deliver.rs:857`, `crates/musubi-google/src/write.rs:751`)
- Goal: after our own Google series write, the instances we changed are never ingested as foreign items and never shown twice, also when the hand-over read fails or the node dies before it.
- Done means: the pending hand-over is recorded in `main.db` in the delivery's transaction (the fix the comment at `deliver.rs:857` names) and completed by ingest or by the next pass; both `shortcut:` comments deleted; `write.rs:751` no longer reports an applied write as rejected.
- Must not break: series writes on DAV; contract hashes; power-loss recovery of `main.db` (new table → the next schema version, with a migration test).
- Test level: `crates/musubi-syncd/tests/write.rs` case with the fake failing the instance read, plus `crash_write` at that point. Ask first: the schema bump.
- Size: feature. Pilot A watches exactly this (shortcuts.md section 2); a finding there raises its priority.

**P6. Live test T2 and the unverified write paths** (G13; entry condition of phase 4)
- Goal: measure on **test accounts** (never the owner's, never the pilot host) how a move between calendars looks in each delta, and close the live-unverified list that fan-out multiplies.
- Done means: `docs/research/phase4/live-t2.md` with raw requests and answers: Google move (`events.move`, UI move) in source and target sync, iCloud/CalDAV `MOVE` and UI move (ids, UIDs, order of delete and create); `429`/`Retry-After` on write; `Conflict` from `apply` for Calendar, People, DAV (`attempts == 2`); iCloud series and conditional delete via syncd.
- Must not break: anything; a measuring script only, run by the coordinator like T13/T14.
- Test level: none (it is the test). Ask first: which test accounts.
- Size: research.

Order: P3 and P4 are independent and small; P1 before P2; P5 after Pilot A's first week of data; P6 any time accounts are free.

## 6. Decisions for the owner

1. **D1 Phase 4 entry.** Start after Pilot A's report (A9), with P1–P6 done first. Recommended.
2. **D2 Precision-keeping lift (G5).** A) contract v0.2 `lift_onto` (recommended: the behaviour the proposal promises in 12.8); B) no contract change, an approximate field is read-only at that placement.
3. **D3 Marker (G6).** A) contract v0.2 `mark`/`marker` (recommended); B) entity id inside the `uid` of created copies only.
4. **D4 Photos (G11).** In or out of the first link version. Recommended: out; contacts link without photo propagation and say so in `fidelity`.
5. **D5 "This and following" (G12).** A) first version treats the new tail series as a new unlinked record and reports it; B) the engine places the tail into the same collections as the head (recommended, but it is new design not in proposal 12 and needs its own chapter).
6. **D6 Alarms in the API.** Moving `alerts` to `placement.local` changes where clients read and write them once an entity has two placements (12.3 is decided; the API shape is not).

## 7. Open risks and limits of this research

- The iCal write limits were taken from their `shortcut:` comments and `docs/research/pilot-a/shortcuts.md`, not re-derived from the code paths; P1 measures them.
- The override-key zone mismatch (2.1, time zones) and the fan-out of a doubled Google occurrence (2.1, exceptions) are inferred, not reproduced.
- P1's effect on stored `delivered_hash` values is the one place where a "test" package can change runtime behaviour; its spec makes that the first thing to prove.
- Microsoft Graph (phase 7) is out of scope here; proposal 12.8 already lists its limits (no RDATE, checklist subtasks, no invitation suppression).
- Nothing here was run: no tests, no live calls, no access to the pilot host.
