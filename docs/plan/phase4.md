# Phase 4: several placements — implementation plan

Status: plan draft, 2026-12-22. **Phase 4 has not started.** The owner decided (backlog decision D5, 2026-12-22) that it starts after the Pilot A report (A9, [pilot-a.md](pilot-a.md)); this document, the contract text in chapter 7 and the script of live test T2 are the preparation. Nothing here changes code under `crates/`, the frozen contract v0.1 or its hashes ([contract/v0.md](../contract/v0.md) chapter 5).

Sources: [architecture proposal](../architecture/proposal.md) chapters 11.1, 12 (decisions of 11 November 2026 in 12.14 and 11.4), 4.4 and 5.1; [phase 3 plan](phase3.md) (chapters 4.1, 5.2, 11.2); [migration study](../research/migration-musubi.md) decision R8; the links study `docs/research/cross-provider-links.md` on draft PR #119 (gaps G1–G13, contract findings C1–C3); [providers.md](../research/phase0/providers.md) (live test plans, T2). Code facts are from `main` at `de07b3d`. What is not verified is marked **(not verified)**; a number the proposal only suggests is marked **(proposed)**.

## 1. Goal and exit criteria

One event, task or contact lives in several collections, at Google and at DAV servers, and stays the same everywhere. The entity holds the truth; each placement converges to it (proposal 12.2, a star). Phase 4 covers Google (Calendar, Tasks, People) and DAV (generic and iCloud), and the two additions of R8: operations on collections and "this and following" edits.

Each exit criterion of proposal 11.1 has one named test that decides it. The other tests of a package support it; these nine are the gate.

| # | Exit criterion (proposal 11.1) | Named test | Where | Package |
| --- | --- | --- | --- | --- |
| X1 | an edit on one placement is on the others within 1 s of the notification | benchmark `F1` (`fanout_latency`) | `musubi-testkit/src/bin/bench/fanout.rs`, groups `bench-smoke` and `nightly` | L14 |
| X2 | concurrent edits of different fields merge | `link_merge_disjoint` | conformance scenario, `musubi-testkit/conformance/` | L5, L14 |
| X3 | concurrent edits of the same field leave a conflict record | `link_conflict_same_field` | conformance scenario | L5, L14 |
| X4 | a placement that stores less never destroys richer data | `lossy_placement_keeps_richer_data` (property test) | `musubi-engine/tests/cases/links_model.rs` | L0, L5 |
| X5 | no loop between two servers that normalise differently | `link_no_loop_between_normalisers` | `musubi-syncd/tests/links.rs` | L5, L14 |
| X6 | no second invitation | `link_one_invitation` | conformance scenario | L7, L14 |
| X7 | with `propagate`, the record disappears everywhere only on explicit evidence, and mass deletion is held back | `propagate_needs_explicit_evidence` | `musubi-syncd/tests/links_delete.rs` | L6 |
| X8 | a crash at any moment leaves no duplicate and no lost link | `crash_links` | `musubi-syncd/tests/crash_links.rs` (200 kills per PR, 1,000 nightly) | L14 |
| X9 | a restore from an older backup converges | `restore_older_backup_links` | `musubi-syncd/tests/backup.rs` | L14 |

How each named test decides:

- **F1.** Fake Google and fake DAV answer with the delays of phase 3's Z2 (Calendar 350 ms, DAV `PUT` 450 ms, ± 20 %). The clock starts when the node's webhook accepts the fake Google's notification and stops when the fake DAV has committed the conditional write. Gate: median under 1 s over 200 edits, and the core's own share (total minus the time the two requests spent at the fakes) p95 under 150 ms **(proposed, same budget as Z2)**. A target whose own write takes longer than 1 s at the provider (People, 1.6 s in K11) is gated on the core's share only. A source without push (iCloud, Tasks, People) is outside X1 by the proposal's own text (5.1).
- **`lossy_placement_keeps_richer_data`.** Random sequences of application mutations and provider edits over one entity with two to four fake placements, each with a random lossy codec (chapter 3). After every step: a member the codec marks missing, and the part of an approximate member the provider cannot store, is unchanged by any incoming change from that placement; a read without a change changes no entity; at rest every placement's stored state equals its codec's projection of the entity.
- **`link_no_loop_between_normalisers`.** One event placed at a fake Google that truncates seconds and rewrites the description as HTML and at a fake DAV that trims the title and reorders lists. After the last external edit the number of writes both fakes received is at most one per placement, and stays there over ten further polling rounds.
- **`link_one_invitation`.** An event with two attendees, primary at one target and a copy at the other. The fakes count scheduling messages and attendee properties: exactly one invitation per attendee, and the copy's raw body carries no organizer and no attendee.
- **`propagate_needs_explicit_evidence`.** Table test over the ways an item can stop being visible (delta tombstone, `404` on direct read, absence from a full read, account needs sign-in, collection gone, move to another calendar, 21 deletes in 5 minutes). Only the first two delete the other placements; the last is held until each item is confirmed by a direct read.
- **`crash_links`.** The whole binary is killed during fan-out load over two accounts (creates with two placements, edits at either fake, attach, detach). After every restart: each entity has exactly one object per placement at each fake, no object without a placement, and no placement without its entity.
- **`restore_older_backup_links`.** Backup; then edits at both fakes, one new placement and one new attach; restore of the backup. The entity catches up with both providers, the placement made after the backup is found again through its marker (not created twice), and nothing is written to a provider that already has the current state.

Phase 4 must not make single-placement behaviour worse: the conformance matrix of phase 3 and benchmarks Z2, Z7, B3, B3t and D2 keep their budgets.

## 2. Entry conditions and starting point

Phase 4 starts when all of these hold:

1. The A9 report is in and the owner gives the go-ahead (D5).
2. The backlog packages that fix today's single-placement limits are merged, because fan-out multiplies each of them: S3 (per-placement back-off, PR #123), S3b (pending exception hand-over), S17 (projection properties; `project` never keeps what `encode` refuses), S18 (truthful capability descriptors), S19 (Google and DAV in one tenant in the test world), S5 and S5b (iCalendar writer shapes that would otherwise become permanently failed placements).
3. S16 has split the files phase 4 extends: `musubi-engine/src/{deliver,jobs,ingest,project}.rs`, `musubi-store-sqlite/src/tenant.rs`, `musubi-testkit/src/{google,dav}.rs` are all over 800 lines today.
4. S1 (`Maintain` prunes) is merged and its retention (backlog D3, 30 days) is not shorter than the restore window of a tombstone (chapter 4.5).
5. T2 has run and its report is merged (chapter 8). L6 is not accepted before it.

What exists (links study, section 1):

- Entities, items and placements are in the schema and the API since phase 1, always one placement per entity (`musubi-model/src/store.rs` invariant 5, `placement.rs`). Roles, directions and all seven delivery states exist as types.
- `entities` has no canonical document; the entity's document is `items.observed` of its one item. `placements` holds `delivered_hash`, not the delivered document; there is no `local` and no `fidelity`.
- Deliveries are already per placement (`deliveries(mutation, placement)`), delivery is state-based, and step 1 of the projection (insert or ignore per mutation and placement) was built for fan-out (phase 3 plan 4.1).
- The engine never calls `CodecWrite::lift`; the merge decodes the raw state and runs `merge3` over whole documents. All six codecs implement `lift`.
- An item that is gone tombstones its entity (`finish_full_read`, `PageWrite.removals`, `PlacementWrite::gone`).
- Two markers in `musubi-engine/src/project.rs` wait for this phase: the rule for uncarried members is per page codec (`:438`), and a provisional item's raw layer is our canonical JSON (`:736`). L4 removes both.

## 3. Workspace and file ownership

No new crate. The dependency rules of [CONTRIBUTING.md](../../CONTRIBUTING.md) stay: the engine knows no adapter and no SQLite, so tests of engine and one adapter together live in `musubi-syncd/tests`.

New code goes into new modules, so parallel packages do not meet in one file. A file has one owning package; another package may add one registration line to it and nothing else.

| Part | Crate and file | Owner |
| --- | --- | --- |
| contract v0.2, store operations, errors, journal entries, log record bodies | `musubi-model/src/{write,store,mutation,journal,placement}.rs`, `docs/contract/v0.md` | L1 (closed by L16) |
| schema, migration | `musubi-store-sqlite/src/schema.rs` | L1 |
| materialised entities, several placements, held deletes, tombstone restore | `musubi-store-sqlite/src/links.rs` (new), `tests/contract.rs` | L2 |
| `lift_onto`, `mark` | `musubi-google/src/{encode,codec}.rs`, `musubi-ical/src/ical/write.rs`, `musubi-ical/src/vcard/write.rs` and their tests | L3 |
| fan-out, derived deliveries, origin | `musubi-engine/src/fanout.rs` (new), `deliver.rs`, `lib.rs` (`WriteFn`) | L4 |
| incoming merge per placement, loop guards | `musubi-engine/src/incoming.rs` (new), `guard.rs` (new), `ingest.rs`, `project.rs`, `merge.rs` | L5 |
| deletion policy, evidence, move pairing, mass-delete hold | `musubi-engine/src/deletion.rs` (new), `jobs.rs` | L6 |
| copy projection, primary gate | `musubi-engine/src/copy.rs` (new), `attendee.rs` | L7 |
| attach, detach, lossy placement check, link suggestions | `musubi-engine/src/link.rs` (new), `accept.rs` | L8 |
| placement fields | `musubi-engine/src/local.rs` (new) | L9 |
| task hierarchy | `musubi-engine/src/hierarchy.rs` (new), `musubi-google/src/tasks.rs`, `musubi-google/src/write.rs` (`tasks.move`) | L10 |
| collection operations | `musubi-engine/src/collections.rs` (new), `musubi-google/src/collections.rs` (new), `musubi-dav/src/collections.rs` (new), `musubi-syncd/src/collections.rs` (new) | L11 |
| series split | `musubi-engine/src/split.rs` (new), `musubi-ical/src/ical/write/split.rs` (new), `musubi-google/src/split.rs` (new) | L12 |
| REST API | `musubi-syncd/src/placements.rs` (new), `write.rs`, `read.rs`, `lib.rs` (routes), `openapi.yaml` | L13 |
| reference model, lossy fake codecs | `musubi-testkit/src/model.rs` (new), `src/lossy.rs` (new) | L0 |
| normalisers, moves and scheduling counters in the fake servers | `musubi-testkit/src/google/normalise.rs` (new), `src/dav/normalise.rs` (new), `src/google/moves.rs` (new), `src/dav/moves.rs` (new) | L0 |
| conformance `link_*`, crash, power loss, benchmarks | `musubi-testkit/conformance/`, `tests/conformance.rs`, `src/bin/bench/fanout.rs` (new), `musubi-syncd/tests/{links,links_delete,crash_links}.rs` (new), `tests/backup.rs`, `.github/workflows/ci.yml` | L14 |

## 4. Design that the packages share

The proposal decides the behaviour (chapter 12). This chapter fixes only what several packages need to agree on before they start. L1 turns it into types and DDL.

### 4.1 Store

One additive migration of `main.db`, here called `MAIN_Vn`: the number is the next free one when L1 lands (backlog packages S2, S3b and S9 may take versions first). A file of an older version migrates with its data; a binary that knows only the older version refuses the new file (the tests of `MAIN_V4` and `MAIN_V5` are the pattern).

```sql
ALTER TABLE entities ADD COLUMN canonical BLOB;        -- NULL: trivial entity, reads items.observed
ALTER TABLE entities ADD COLUMN policy TEXT;           -- on_remote_delete: NULL (inherit), 'detach', 'propagate'
ALTER TABLE entities ADD COLUMN origin BLOB;           -- placement the current revision came from; NULL: application
ALTER TABLE entities ADD COLUMN restore_until INTEGER; -- set with the tombstone
ALTER TABLE placements ADD COLUMN delivered BLOB;      -- projection last delivered; delivered_hash stays its hash
ALTER TABLE placements ADD COLUMN local BLOB;          -- placement fields (proposal 12.3)
ALTER TABLE placements ADD COLUMN fidelity BLOB;       -- per member: approximate or missing
ALTER TABLE placements ADD COLUMN marked INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX placements_entity_collection ON placements(entity, collection) WHERE tombstone = 0;
CREATE TABLE held_deletes(account BLOB NOT NULL, item BLOB PRIMARY KEY, seen_at INTEGER NOT NULL, checked INTEGER NOT NULL DEFAULT 0);
```

- **Trivial entity** (`canonical IS NULL`): exactly as today. **Materialised entity:** the document in `entities.canonical` is the truth and `items.observed` of each item is what that provider last returned. An entity is materialised in the transaction that gives it a second placement and stays materialised (proposal 12.2).
- Invariant 5 of `store.rs` becomes: one item per (collection, remote key); one entity per item; at most one live placement of an entity per collection (proposal 13.3, rule 1).
- An item that is gone ends **its placement**. The entity gets a tombstone only when that was its last live placement, or when the deletion policy says so (4.5). A tombstoned entity keeps `canonical` and its ended placements until `restore_until`; `prune` removes them after it and never before.
- `conflicts.placement` names the placement whose delivery lost. `None` is no longer written for an entity with more than one placement.

### 4.2 Fan-out and its durability

- A revision of a materialised entity records its origin. The transaction that writes the revision (projection of a mutation, or the page that carried a provider's edit) sets `placements.delivery = pending` on every **other** live placement whose `delivered` differs from its codec's projection of the new document. The origin placement is never written for its own change.
- Deliveries of an application mutation are derived in step 1 of the projection, as built in phase 3.
- Deliveries caused by a provider's edit have no mutation. The delivery worker turns each pending placement that has no open delivery into a **`Derive` record in the accept log** (entity, revision, placement), which the applier writes to `outbox.db` as a delivery keyed by the record's position. `Sent` and `Outcome` then work as today. This is the fix phase 3 asked for (its plan 4.1 and risk R10): a derived delivery written with `synchronous=NORMAL` could be lost in a power cut while the page survived. The `pending` flag is in `main.db`, written with the page, so a crash between the page and the `Derive` record repeats the derivation and loses nothing.
- Delivery stays state-based: project the entity for the placement, diff against `delivered`, `encode` over the last raw state, conditional write. `Applied` stores the answer as the new observed state and the projection as `delivered`.
- A copy or peer that rejects a change becomes `failed` and the entity stands. The primary or only placement rejecting it reverts the mutation (proposal 12.5).
- Uncarried members (`project.rs:438`): a member is "not our edit" only when **no** live placement of the entity carries the difference. A value only another placement carries is kept.

### 4.3 Incoming change

For a page that brings a new state of an item that is a placement of a materialised entity, in the page's transaction (proposal 12.4):

1. Same validator: nothing. Decode; if the codec's patch from the previous observed state to the new one is empty: store the observed state, nothing else.
2. Otherwise `lift_onto(entity, previous observed, new raw)` (chapter 7, C2) gives the patch for the entity. Placement fields go to `placements.local`; scheduling members are taken only from the primary placement.
3. A member the patch changes and the entity also changed since `delivered` is a conflict: the incoming value wins and the losing value is written to `conflicts` with this placement (proposal 12.6, decided).
4. The entity gets a revision with this placement as origin, and the other placements become pending (4.2).

Loop guards beyond the first two (L5): normalisation is never a change, because only two consecutive observed states of the same placement are compared; only a real difference to `delivered` is written; and the **oscillation breaker**: the same member of the same entity returning between two placements three times in 10 minutes **(proposed)** stops propagation of that member to the placement, which becomes `diverged` with a journal entry. The counter lives in the tenant's memory; a restart resets it, which costs at most three more rounds.

### 4.4 Placing, attaching, detaching

- New kinds of accepted mutation next to create, update and delete (`MutationOp`, `store.rs`, not in the contract): `Place { collection, role, allow_lossy }`, `Attach { item, truth }`, `Detach { placement, remote: keep | delete }`, `SetLocal { placement }`, `Restore`, `Split` (L12), and create with several placements and a policy. The accept log's record body gets a version bump; a binary that does not know a record kind refuses to start on it, and every new kind has its replay and crash test.
- The placement id of `Place` is derived from (tenant, position of the placing mutation, collection), like a create's today, so replay, overlay and projection derive the same one.
- Lossy placement (proposal 12.8, decided): members that change **when** something happens (time, zone, recurrence) refuse the placement with `lossy_placement` unless `allow_lossy`; other lossy members are placed and listed in `fidelity`; a kind the collection lacks is refused. The check compares the document with the codec's projection; no contract change.
- `Attach` joins two entities with no common base: the side named in `truth` is written over the other. The surviving id is the one attached to; the journal carries `merged_into` and, for `Detach … remote=keep`, `split_from`.
- Every placement of a materialised entity carries the marker where the codec has a field for it (chapter 7, C1). `Detach … remote=keep` removes it.

### 4.5 Deletion

Default `detach`; `propagate` on the entity, else on the tenant (`PATCH /v1/settings`). The rule level of proposal 12.7 arrives with rules in phase 5. The seven safeguards of 12.7 are L6's done criteria. Fixed here:

- Evidence is a delta tombstone, or `404`/`410` on a direct read of the item. Absence from a full read is never evidence.
- Propagation waits for the end of the account's delta round and pairs a disappearance with an appearance of the same remote id or UID in another collection of the account. How each provider reports a move is what T2 measures (chapter 8); until its report is merged, the pairing rule is **(not verified)**.
- Mass-delete hold: more than 20 deletes from one account within 5 minutes, or a tenth of a collection **(proposed)**, go to `held_deletes`; each is confirmed by a direct read before anything propagates, and the journal carries the hold.
- Restore window: 30 days **(proposed)**. `POST /v1/entities/{id}/restore` places the entity again under new remote ids; an event with attendees comes back as a copy without them.

### 4.6 Scheduling

At most one `primary` placement per entity carries organizer and attendees. A `copy` is written without them and with its own UID; a change of an event with attendees reaches the primary first and the copies only after the primary accepted it. A copy of somebody else's invitation follows the organizer: a shared member edited on the copy is overwritten back and the journal says so. Attendees a foreign client adds to a copy are never taken into the entity; the placement becomes `diverged` (proposal 12.9, rules 1–6). All of it is a wrapper around `project` in the engine (`copy.rs`).

## 5. Packages

```
T2 live moves ───────────────────────────────────────────────(→ L6)
T15 live write paths ────────────────────────────────────────(→ L15)
L0 model and fakes ─┐
L1 interfaces ──────┼─ L2 store ─┬─ L4 fan-out ─┬─ L5 incoming ─┬─ L6 deletion ──┐
                    └─ L3 codecs ┘              │               ├─ L7 scheduling ┤
                                                │               ├─ L8 attach ────┼─ L13 API ─ L14 proof ─ L15 live check ─ L16 contract v0.2
                                                ├─ L9 placement fields ──────────┤
                                                ├─ L10 task hierarchy ───────────┤
                                                └─ L12 series split ─────────────┤
L1 ─ L11 collection operations ──────────────────────────────────────────────────┘
```

Every package runs only its own fast check while it is built; the project's full check runs once when it merges (locally, through `heavy`). One review per package by a different model than its author.

### T2. Live test: moves between calendars (the owner starts it)

- **Goal:** know how a move between two calendars of one account shows in each provider's changes, before the deletion rules are accepted.
- **Done means:** `docs/research/phase4/live-t2.md` answers Q1–Q12 of chapter 8 with the raw requests and answers; anonymised fixtures for the fakes' move behaviour; the pairing rule of chapter 4.5 confirmed or corrected in this plan.
- **Tests:** none; it is the measurement. The script was run against a local Radicale and a stub of the Calendar API before it was committed, never against a provider.
- **Files:** `scripts/live/t2_moves.py` (in this PR), `docs/research/phase4/live-t2.md`, fixtures under `crates/musubi-testkit/fixtures/`.
- **Depends on:** test accounts from the owner (chapter 10, question 4).

### T15. Live check of the write paths fan-out multiplies (the coordinator runs it)

- **Goal:** close the list "not verified live" of `docs/contract/v0.md` chapter 3 on test accounts: `Conflict` straight from `apply` for Calendar, People and DAV (`deliveries[].attempts == 2`), `429`/`503` with `Retry-After` on a write, a series at iCloud through syncd, conditional delete through syncd.
- **Done means:** `docs/research/phase4/live-t15.md`; each deviation fixed in the adapter with a fake that reproduces it; the list in `v0.md` shortened by L16.
- **Tests:** one conformance scenario per deviation found.
- **Files:** report only; the driving script stays outside the repository like K11's, because it holds a node's tenant key.
- **Depends on:** S3, S3b.

### L0. Reference model, lossy fake codecs, normalising fakes

- **Goal:** the tools X4, X5, X6 and X8 are decided with exist before the engine code they judge.
- **Done means:**
  - `model.rs`: a pure model of one entity with N placements (documents as JSON, a projection per placement, the rules of chapter 4) that takes the same operations as the engine and says what every placement must hold at rest;
  - `lossy.rs`: `FakeProvider` codecs built from a list of losses (member missing; date without time; seconds cut; text rewritten; list reordered), each a lawful `CodecWrite` including `lift_onto` and `mark`;
  - generators for documents, operation sequences and loss lists, shrinking to the shortest failing sequence;
  - the fake Google and fake DAV take a normaliser, answer `events.move` and WebDAV `MOVE`, and count scheduling messages and attendee properties per object.
- **Tests:** `model_agrees_with_itself` (the model's projections are idempotent and its merge is order-independent for disjoint members); `lossy_codec_laws` (the four laws of chapter 7 for every generated codec); `google_moves.rs` and `dav_moves.rs` for the shape of the fakes' answers, replaced by T2's fixtures once they exist.
- **Files:** as in chapter 3, plus `musubi-testkit/tests/{lossy_codec_laws,google_moves,dav_moves}.rs`.
- **Depends on:** L1 for `lift_onto` and `mark`; the model and generators can start at once.

### L1. Interfaces: contract v0.2, store operations, schema, records

- **Goal:** fix every interface so L2–L12 run in parallel.
- **Done means:** chapter 7 in code (`write.rs`) with `docs/contract/v0.md` chapters 2, 4, 5 and 6 updated in the same PR; `TenantStore` operations for chapter 4.1 as signatures; `MAIN_Vn` as DDL; the new `MutationOp` kinds and the `Derive` record with the body version; journal entries (`merged_into`, `split_from`, conflict, held deletion, origin of an entity change); API errors (`lossy_placement`, `kind_not_supported`, `placement_exists`, `second_scheduling_placement`, `read_only_invitation`, `attendees_will_be_notified`, `placement_field`).
- **Tests:** `contract_freeze` with the new hash of `write.rs`; `contract_additive` extended with a codec written against v0.1 that compiles unchanged and whose `lift_onto` equals its `lift`; `main_vn_migration_keeps_single_placements` (a file of the previous version with data migrates, every entity stays trivial, an older binary refuses the result); `acceptlog_unknown_record_stops_start`.
- **Files:** as in chapter 3, `musubi-testkit/tests/{contract_freeze,contract_additive}.rs`, `musubi-store-sqlite/src/acceptlog/format.rs`.
- **Depends on:** the go-ahead. Changing the frozen modules before it is out of the question.

### L2. Store: materialised entities and several placements

- **Goal:** chapter 4.1 in `musubi-store-sqlite`.
- **Done means:** materialisation in the placing transaction; `finish_full_read`, page removals and `PlacementWrite::gone` end the placement and tombstone the entity only for the last one; `held_deletes`; tombstone with `restore_until` and `prune` that respects it; conflicts name their placement; backup still copies `main.db` before `outbox.db`.
- **Tests:** in `tests/contract.rs`, each write operation with one and with two placements: `placement_gone_keeps_entity`, `last_placement_gone_tombstones_entity`, `one_live_placement_per_collection`, `prune_keeps_a_tombstone_until_restore_until`, `materialised_entity_survives_its_second_placement_ending`.
- **Files:** `musubi-store-sqlite/src/links.rs`, `tests/contract.rs`.
- **Depends on:** L1.

### L3. Codecs: `lift_onto` and `mark`

- **Goal:** all six codecs (Google event, task, contact; iCalendar event and task; vCard) implement the two v0.2 methods.
- **Done means:** `lift_onto` keeps what the provider cannot store (Tasks: the time of a due date; Google: a floating time's lack of zone; iCalendar and vCard: members their `project` approximates); `mark` writes, replaces and removes the marker (`extendedProperties.private["musubi.entity"]`, People `clientData`, `X-MUSUBI-ENTITY`) without touching another byte of an iCalendar or vCard body; the Tasks codec returns `Unsupported` from `mark`.
- **Tests:** per codec, the four laws of chapter 7 as property tests (`lift_onto_keeps_what_the_provider_cannot_store`, `mark_round_trips`); golden files for each approximated member and for a marked body; `no_reserialize.rs` stays green; conformance `link_marker_survives_foreign_edit` against all four targets.
- **Files:** as in chapter 3, `musubi-google/tests/`, `musubi-ical/tests/`.
- **Depends on:** L1, S17.

### L4. Engine: fan-out

- **Goal:** chapter 4.2.
- **Done means:** create with several placements; pending placements and `Derive` records; origin never written; per-placement delivered document; partial failure as in 4.2; union rule for uncarried members; a provisional item's raw layer is the provider encoding. Both `shortcut:` markers of `project.rs` are deleted with their cause.
- **Tests:** `fanout_delivers_to_every_placement`, `origin_placement_gets_no_write`, `copy_rejection_keeps_the_entity`, `primary_rejection_reverts_the_mutation`, `derive_is_repeated_after_a_kill_before_its_record` (crash point between page commit and the log record), `value_only_another_placement_carries_is_kept`; benchmark F2 (deliveries per edit equal placements minus origin).
- **Files:** `musubi-engine/src/{fanout,deliver,lib}.rs`, `tests/cases/fanout.rs`.
- **Depends on:** L2, L3.

### L5. Engine: incoming merge and loop guards

- **Goal:** chapter 4.3; the engine calls `lift_onto` for every incoming change of a materialised entity.
- **Done means:** the six rules of proposal 12.4; merge per member, per occurrence (key: original start) and per list element; conflict rows with their placement; oscillation breaker with `diverged`.
- **Tests:** `lossy_placement_keeps_richer_data` and `model_converges` (property tests against L0's model); `link_merge_disjoint`, `link_conflict_same_field`; `edit_beats_delete_on_another_placement`; `link_oscillation_diverges` (two fakes that rewrite the same member differently); `link_no_loop_between_normalisers`.
- **Files:** `musubi-engine/src/{incoming,guard,ingest,project,merge}.rs`, `tests/cases/links_model.rs`.
- **Depends on:** L4, L0.

### L6. Deletion

- **Goal:** chapter 4.5 and proposal 12.7.
- **Done means:** policy on entity and tenant; the seven safeguards; `suspended` for an account that needs sign-in, lost access or a vanished collection, with nothing deleted and nothing sent; removing an account detaches its placements and deletes nothing at the provider; `restore`.
- **Tests:** `propagate_needs_explicit_evidence` (X7); `move_is_not_a_delete` (fixtures from T2); `mass_delete_is_held_until_confirmed`; `lost_access_deletes_nothing` (property: no sequence of read failures deletes anything at another provider); `edit_wins_over_propagated_delete`; `restore_places_again_without_attendees`.
- **Files:** `musubi-engine/src/{deletion,jobs}.rs`, `musubi-syncd/tests/links_delete.rs`.
- **Depends on:** L5, T2.

### L7. Scheduling across placements

- **Goal:** chapter 4.6.
- **Done means:** copy projection; primary gate; read-only shared members on a foreign invitation; `diverged` for attendees added to a copy; delete of a meeting (`notify_attendees`, `cancelled`/`declined`/`deleted` in the answer); deleting a copy of a meeting never cancels it.
- **Tests:** `link_one_invitation` (X6); property `copy_has_no_attendees` over every raw body a copy delivery sends; `primary_gate_holds_copies_until_accepted`; `edit_on_a_copy_of_an_invitation_is_overwritten`; `delete_with_attendees_needs_notify`.
- **Files:** `musubi-engine/src/{copy,attendee}.rs`, `tests/cases/copies.rs`.
- **Depends on:** L5, S8.

### L8. Attach, detach, markers, lossy placement

- **Goal:** chapter 4.4.
- **Done means:** `Place`, `Attach`, `Detach` with `dry_run` (member diff and lossy members); the three levels of proposal 12.8; marker written with every placement write and removed on `remote=keep`; links formed again from markers after a restore or a lost `main.db`; suggestions (same UID in two own accounts, same title and time, same contact e-mail), never an automatic join.
- **Tests:** `attach_joins_two_entities_and_reports_merged_into`; `detach_keep_leaves_a_trivial_entity_without_marker`; `lossy_time_placement_is_refused_without_allow_lossy`; `links_form_again_from_markers`; `tasks_placement_without_marker_is_reported_in_fidelity`; replay and crash test per new record kind.
- **Files:** `musubi-engine/src/{link,accept}.rs`, `tests/cases/attach.rs`.
- **Depends on:** L5.

### L9. Placement fields

- **Goal:** reminders, colour, own reply, order in a task list and group membership live in `placements.local` and never travel (proposal 12.3, decided).
- **Done means:** `SetLocal`; a new copy has no reminders unless the application sets them; the API shape of question 3 (chapter 10).
- **Tests:** `new_copy_has_no_reminders`; `alert_edit_stays_on_its_placement`; `single_placement_alerts_keep_working` (today's clients).
- **Files:** `musubi-engine/src/local.rs`, `tests/cases/local.rs`.
- **Depends on:** L4.

### L10. Task hierarchy

- **Goal:** a parent link travels between providers with separate child items, Google Tasks and CalDAV (proposal 12.8).
- **Done means:** the decoded `related_to` is no longer a provider's id: the engine resolves parent item → entity → the target placement's key, delivers a parent before its children, and Google writes the link with `tasks.move`.
- **Tests:** conformance `link_task_tree` (a tree made at one target appears as a tree at the other); `child_waits_for_its_parent`.
- **Files:** `musubi-engine/src/hierarchy.rs`, `musubi-google/src/{tasks,write}.rs`.
- **Depends on:** L4.

### L11. Collection operations (R8)

- **Goal:** create, rename and delete a calendar, task list or address book at the provider.
- **Done means:** chapter 7, C4 in the adapters (Google `calendars`, `tasklists`; DAV `MKCALENDAR`, extended `MKCOL`, `PROPPATCH`, `DELETE`); a create whose answer was lost is settled by the next discovery, never by a second create; a deleted collection's URL is never used again (iCloud brings back the content of a deleted calendar created again at the same URL, live-k13.md 4.5); iCloud's address book cannot be created (live-t14.md 3.1) and says so in its capabilities; deleting a collection suspends its placements first and follows the deletion policy.
- **Tests:** conformance `collection_create`, `collection_rename`, `collection_delete`, `collection_uncertain_create`; `deleted_collection_url_is_not_reused`.
- **Files:** as in chapter 3.
- **Depends on:** L1 and the owner's answer to question 1.

### L12. "This and following" (R8)

- **Goal:** split a series at an occurrence, as a mutation and as an incoming change.
- **Done means:** `Split` shortens the series and creates the tail as a second entity, in every collection the head is in, in one accepted mutation; an incoming "series shortened and a new series in the same collection, starting at the cut" is recognised as a split and the tail is placed where the head is (question 2); an unrecognised pair is a shortened series plus a new unlinked record, reported in the journal.
- **Tests:** `split_reaches_every_placement`; `incoming_split_is_not_duplicated`; `split_is_one_mutation_after_a_kill`; golden files for the two iCalendar resources and the two Google events.
- **Files:** as in chapter 3.
- **Depends on:** L4, S5b.

### L13. Server API

- **Goal:** proposal 12.11 in `musubi-syncd`.
- **Done means:** create with `placements` and `policy`; `POST`, `PATCH` and `DELETE …/placements`; `dry_run`, `allow_lossy`; `GET /v1/entities/{id}?include=placements` with state and fidelity; conflicts per placement; `restore`; `link-suggestions`; `PATCH /v1/settings`; the change feed entries of L1; `wait=primary|all` over several placements; `openapi.yaml` updated.
- **Tests:** `musubi-syncd/tests/links.rs`: `create_in_two_collections_reaches_both`, `tenant_a_cannot_place_into_tenant_b`, `dry_run_changes_nothing`, `wait_all_reports_each_placement`; secrets stay out of answers and logs on the new routes.
- **Files:** as in chapter 3.
- **Depends on:** L6, L7, L8, L9.

### L14. Proof

- **Goal:** the nine named tests of chapter 1, in the project's full check.
- **Done means:** `link_*` and `collection_*` scenarios in the conformance matrix against fake Google, fake DAV (both profiles) and Radicale; `crash_links`; the power-loss job with a second account; `restore_older_backup_links`; benchmarks F1–F3 (F3: writes per external edit stay bounded over 10,000 edits).
- **Tests:** X1–X9 green; the list of skipped scenarios equals the matrix.
- **Files:** as in chapter 3.
- **Depends on:** L10, L11, L12, L13.

### L15. Live check (the coordinator runs it, test accounts only)

- **Goal:** one event, one task and one contact linked between the Google test account and the DAV test account through the whole `musubi-syncd`.
- **Done means:** `docs/research/phase4/live-l15.md`: zero duplicates, zero scheduling mail, writes per edit at most the number of placements, convergence time per direction, a move between calendars, a delete at each side under both policies. Objects only in collections the check creates. Never Pilot A's accounts or host.
- **Tests:** every deviation becomes a conformance scenario with a fake that reproduces it.
- **Files:** `docs/research/phase4/live-l15.md`; the driving script stays outside the repository (it holds a node's tenant key).
- **Depends on:** L14, T15.

### L16. Contract v0.2

- **Goal:** close v0.2 as phase 3's K12 closed v0.1.
- **Done means:** `docs/contract/v0.md` chapters 2, 3, 5 and 6 complete with the results of L14 and L15; `contract_freeze` and `contract_additive` green. A breaking change forced by L15 means `docs/contract/v1.md` under the rules of `v0.md` chapter 4.
- **Tests:** `contract_freeze`, `contract_additive`; the conformance matrix equals the table in `v0.md` chapter 3.
- **Files:** `docs/contract/v0.md`.
- **Depends on:** L15.

## 6. Out of scope

- Rules and derived placements (`origin = rule`, `direction = out`, the "busy" mask): phase 5. The columns exist; nothing sets them.
- Local attendees, the core's inbox, `SCHEDULE-AGENT=CLIENT`: phase 6. Microsoft Graph, including the Graph half of T2: phase 7.
- Contact photos (links study C3, question D4 there): a linked contact says `photo` is missing in `fidelity`. Contact groups stay placement-local and read-only.
- Changing the primary placement of a meeting; splitting one entity into several items at a weaker provider (proposal 12.9 rule 7, 12.8).
- Native provider moves as a write (`events.move`, WebDAV `MOVE`): the engine observes moves and never issues one; moving a record is `Place` and `Detach`.
- A link canary on Pilot A's accounts: a new pilot with its own decision.

## 7. Contract v0.2: proposed text (paper only)

This chapter is a proposal. It changes no file of the contract. L1 applies it after the go-ahead, in one PR with the new hash of `crates/musubi-model/src/write.rs` in `docs/contract/v0.md` chapter 5; `contract_freeze` fails on any other order. All items are additive by `v0.md` chapter 4 ("a new trait method with a default implementation"): an adapter or codec written against v0.1 compiles unchanged and behaves as before. Only `write.rs` changes; `provider.rs` and `capability.rs` keep their hashes unless the owner accepts C4.

### C1. Entity marker

```rust
// trait CodecWrite<K>
/// The entity marker `raw` carries, if any.
fn marker(raw: &Raw) -> Option<String> { let _ = raw; None }

/// `raw` with the marker set (`Some`) or removed (`None`), nothing else changed.
/// `Unsupported` when this kind has no hidden field for it.
fn mark(raw: &Raw, marker: Option<&str>) -> Result<Raw, Unsupported> {
    let _ = (raw, marker);
    Err(Unsupported::new("no marker field"))
}
```

Text for `v0.md` chapter 2: *A placement of an entity that lives in several places carries the entity's marker in a hidden field of the object, where the kind has one. The marker is an opaque string of at most 64 characters of `[A-Za-z0-9_-]`; the engine chooses it and the codec stores and returns it unchanged. `mark` never changes what `decode` returns, and `decode` never shows the marker in the canonical form. `mark` keeps every other byte of an iCalendar or vCard body. A codec without a field for it returns `Unsupported`; the link then lives only in the store.*

- Why: without it, links of items the engine did not create are lost with the database or an older backup, and rules would later create duplicates (links study G6; proposal 12.10, 13.4; marker allowed by decision 9 of 12.14).
- Both methods sit on `CodecWrite`, not `Codec` as the study sketched: a marker exists only where we write, and this keeps the change to one hashed module.
- `mark(_, None)` is needed by `Detach … remote=keep`: a marker left behind would join the item to its former entity again after a restore.
- `ProviderDescriptor::hidden_marker` (in v0 already) stays the provider-level hint for applications. Per kind the answer is `mark`'s result: Google has the field for events and contacts and not for tasks.
- Rejected: the entity id inside the `uid` of copies. It covers neither attached items nor Tasks, and it merges two identities the proposal keeps apart (2.4).

### C2. Lift that sees the entity

```rust
// trait CodecWrite<K>
/// The remote change from `base` to `current` as a patch for `entity`.
fn lift_onto(entity: &K::Canonical, base: &K::Canonical, current: &Raw) -> Result<K::Patch, Unsupported> {
    let _ = entity;
    Self::lift(base, current)
}
```

Text for `v0.md` chapter 2: *`lift_onto` is `lift` for an entity that is richer than this provider can store. `base` is the canonical view of the object's previous state at this provider, `current` its new raw state. The patch applies to `entity` and keeps, in every member it sets, the part this provider cannot store. Four laws hold for every input: (1) when `lift(base, current)` is empty, `lift_onto` is empty; (2) after the patch, `project(entity)` equals `project` of the decoded `current` in every member the patch names; (3) a member that `project(entity)` drops is not in the patch; (4) when `project(entity) == entity`, `lift_onto` equals `lift`.*

- Why: proposal 12.8, example 1. The entity's due is 12 November 15:00, Google Tasks holds the date, the user moves it to the 14th. `lift` returns the date and would wipe 15:00 everywhere; `lift_onto` returns 14 November 15:00 (links study G5).
- The engine calls `lift_onto` for every incoming change of a materialised entity and keeps comparing projections to decide what a change is.
- Rejected: making an approximate member read-only at that placement. It breaks the behaviour the proposal promises, and the user's edit in Google Tasks would be overwritten back.

### C3. Photos: not in v0.2

No way to hand photo bytes to an adapter is added. Linked contacts do not carry photos in the first version (chapter 6).

### C4. Collection operations: needed by R8, not among the two changes of D5

R8 puts creating, renaming and deleting collections into phase 4. `ProviderWrite` writes objects only, so this needs a third additive item. The owner decided two (D5); this one is question 1 of chapter 10 and is proposed here so the decision has a text.

```rust
// trait ProviderWrite
/// Creates, renames or deletes a collection. `Unsupported` by default.
async fn collection(&self, cx: &AccountCx, op: &CollectionOp) -> Result<CollectionOutcome, SyncError> {
    let _ = (cx, op);
    Ok(CollectionOutcome::Unsupported)
}
```

with `CollectionOp::{Create { kind, name, client_key }, Rename { target, name }, Delete { target }}` and `CollectionOutcome::{Applied { collection }, Rejected { rejection }, Uncertain, Unsupported}`, both `#[non_exhaustive]` with constructors. After `Uncertain` the engine runs discovery and never a second create; `discover` is the `locate` of collections. Which operations a kind supports is a new field with a serde default on `KindCapabilities` (`#[non_exhaustive]`), which would change the hash of `capability.rs` too.

### Verification

`contract_freeze` with the new hashes; `contract_additive` keeps its v0.1 provider and codec and gains the assertion that their defaults answer as stated; the laws of C1 and C2 as property tests for all six codecs (L3) and for the generated lossy codecs (L0); conformance `link_marker_survives_foreign_edit`.

## 8. Live test T2

T2 of [providers.md](../research/phase0/providers.md) asks how a move between calendars shows in each provider's changes. Phase 4 needs the Google and CalDAV halves; the Graph half moves to phase 7 with the adapter. The script is [`scripts/live/t2_moves.py`](../../scripts/live/t2_moves.py). **The owner starts it.** No CI job, test or agent runs it.

Rules of the script:

- Dedicated test accounts only, never an account of Pilot A; it prints the account and waits for its name to be typed before the first request.
- It writes only into two calendars it creates (`musubi-t2-<run>-a`, `-b`). Events have no organizer and no attendee and Google calls carry `sendUpdates=none`, so no provider sends mail.
- Credentials come from one JSON file of mode `0600`, never from arguments. The DAV password goes only to the configured host and its sibling hosts over TLS.
- At most one request per second; `429` and `503` wait as `Retry-After` says and are recorded.
- What it created is in `state.json` before the next request. It cleans up at the end, also after a failure, and `cleanup` finishes a broken run. It checks that nothing is left and exits non-zero otherwise.
- Every request and answer is saved without tokens, passwords, account names and the DAV principal id.

| # | Question | Decides |
| --- | --- | --- |
| Q1 | Google `events.move`: do `id`, `iCalUID` and `extendedProperties.private` survive, and what happens to the etag? | pairing by remote id; marker (C1) survives a move |
| Q2 | Which entries do the source's and the target's incremental sync return, and after how many reads? | "wait for the end of the account's delta round" is enough, or a delay is needed |
| Q3 | What does `get` by the old id answer in the source and in the target? | the direct read used as deletion evidence must not take a moved item for a deleted one |
| Q4 | A series with one exception: what moves, what do the instance ids become, can one instance move? | pairing of series; `Split` (L12) |
| Q5 | Moving back into the calendar that holds the cancelled entry with the same id | a returning id revives the placement instead of creating a second one |
| Q6 | Delete in A and import with the same `iCalUID` into B: how does it differ from a move? | UID alone must not pair when ids differ, or must (the answer sets the rule) |
| Q7 | The same move made by hand in Google Calendar | the interface uses `move`, or delete and create |
| Q8 | CalDAV `MOVE` between two collections: status, ETag, for one event and for a series in one resource | whether `MOVE` is usable at all (iCloud **(not verified)**) |
| Q9 | `sync-collection` of source and target after it; UID, the `X-` property and the body after the move | pairing by UID; marker (C1) survives |
| Q10 | Moving back under another resource name | pairing must not rely on the resource name |
| Q11 | `DELETE` in A and `PUT` with the same UID in B | the same rule as Q6 for DAV |
| Q12 | The same move made by hand in the provider's calendar client | what real clients do: `MOVE`, or `PUT` and `DELETE`, and in which order |

How to run it:

1. Put the credentials of the **test** accounts into a file, `chmod 0600` (format in the script's header). Google: a refresh token of the test account with scopes `calendar.app.created` and `calendar.readonly`.
2. `scripts/live/t2_moves.py run google --config <file> --out <dir> --ui`, then the same with `dav`. `--ui` adds Q7 and Q12, where the script waits while the owner moves one event by hand.
3. If it ends with "CLEANUP FAILED", fix the cause it names and run `cleanup` with the same `--out`.
4. Hand the output directory to the coordinator, who writes `docs/research/phase4/live-t2.md` and the fixtures, anonymised again by hand.

## 9. CI, benchmarks, risks

Since 2026-12-22 the checks run locally, not on GitHub (owner decision); the job names below are the groups of `.github/workflows/ci.yml`, which the local command runs. Builds and test suites run as `heavy <command>`, benchmarks as `heavy --measure <command>`.

| Job | Change |
| --- | --- |
| fmt, clippy, deny | none |
| test | the tests named in chapter 5; `crash_links` (200 kills); migration `MAIN_Vn`; `contract_freeze`, `contract_additive` |
| conformance | `link_*`, `collection_*` against fake Google, fake DAV (both profiles) and Radicale |
| bench-smoke | F1 and F2 at small scale (times with the ×10 guard, counts without relief) |
| nightly | `crash_links` 1,000 kills; full F1–F3; property tests with 10× the cases |
| powerloss | second account in the node run |

| # | Risk | Mitigation |
| --- | --- | --- |
| R1 | Correctness of merging, loops and deletion across providers has no ready pattern (proposal risk 1) | the model and the property tests exist before the engine code (L0); every rule of chapter 4 is a law the model checks |
| R2 | A mistaken delete spreads to every provider (proposal risk 4) | default `detach`; evidence only; hold; T2 before L6; `lost_access_deletes_nothing` as a property |
| R3 | A second invitation reaches real people and cannot be taken back (proposal risk 2) | attendees only on the primary; `copy_has_no_attendees` over every body sent; live checks invite only the owner's addresses |
| R4 | The materialised document is authored data no provider can restore (proposal 12.12) | backup order unchanged; markers; `restore_older_backup_links`; `prune` never before `restore_until` |
| R5 | Fan-out multiplies writes and quota (proposal risk 16); every create in a Tasks list costs each sibling one extra read and write later | F2 and F3 count writes; S3's back-off per placement; People one write at a time per Google user (S21) |
| R6 | The marker is visible to other applications with access to the calendar | opaque id only; allowed by the owner (12.14, decision 9); stated in the API documentation |
| R7 | Google Tasks has no marker and no client id | link only in the store and the backup; an uncertain create may be ambiguous and the application resolves it, as today |
| R8 | A provider without push is seen late, so an older edit can win (proposal 12.6) | the conflict record holds both values; provider timestamps stay unused (decided) |
| R9 | A changed projection (S17, L3) changes the stored `delivered_hash` of existing placements | L4 proves that a stale hash costs one comparison and never a write (`stale_delivered_hash_writes_nothing`) |
| R10 | Scope: seventeen packages, larger than phase 3 | L0–L5 are the core; L9–L12 hang off L4 and can be cut from the first release by the owner without touching X1–X9 |

## 10. Questions for the owner

Each blocks only the package named; none blocks this PR.

1. **Collection operations in the contract (C4, blocks L11).** R8 needs a third additive item beside the two of D5. Recommended: accept C4 into v0.2, in the same hash change as C1 and C2.
2. **Incoming "this and following" (blocks L12).** The links study's question D5. Recommended: the engine places the tail wherever the head is; the alternative leaves the tail as a new unlinked record.
3. **Reminders in the API (blocks L9).** Decided: they belong to the placement. Open: the shape. Recommended: while an entity has one placement, `alerts` stays readable and writable on the entity as today; from the second placement on it is only in `placements[].local`, and a patch of the entity's `alerts` is refused with `placement_field`.
4. **Test accounts for T2, T15 and L15.** Phase 3's iCloud checks used the owner's Apple ID with an app password; Pilot A now runs on the owner's real accounts. The DAV half needs an Apple account that is not the pilot's, and the Google half the existing test account with a new refresh token. Without a second Apple account the iCloud half waits; a generic CalDAV test account can answer Q8–Q11 for the protocol but not for iCloud.
5. **Numbers the proposal only suggests.** Oscillation: three returns in 10 minutes. Mass-delete hold: more than 20 in 5 minutes or a tenth of a collection. Restore window: 30 days. F1 core share: p95 under 150 ms. Recommended: accept all four as configurable defaults.
