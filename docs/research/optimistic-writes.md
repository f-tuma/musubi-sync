# Optimistic writes: the device shows the change first, the server confirms it later

Design study, 2026-12-22. No code was changed. musubi-sync was read at `de07b3d`, the Musubi app at
`e682dba` (release 0.2.21); its paths start with `musubi:`. The study builds on
`docs/research/client-offload.md` and on the owner decisions R1–R10 in
`docs/research/migration-musubi.md` (clients reach the core only through the Musubi server).

Checked again against `main` at `6779451` (2026-12-25): the broken promise of 3.2 was fixed by #124
(2026-12-23); the rest of G5 and every other gap in 3.3 are still open.

Marks: **[M]** measured, **[I]** inferred from code or documents, **[G]** guess.

## 1. Answer

1. **The device keeps two things apart: the last server state and an ordered list of its own unconfirmed
   operations.** The screen shows the first with the second applied on top. Nothing is ever "undone":
   an operation leaves the list, and the screen shows what is underneath. That one rule gives instant
   feedback, clean rollback and offline replay.
2. **Three claims must stay separate:** *shown* (this device), *saved* (server answered 202) and *delivered*
   (the provider has it). The change looks done at the first, survives losing the device at the second, and
   its marker disappears at the third.
3. **The core already carries most of this**: durable accept in about 2 ms, idempotency keys, revisions,
   per-placement delivery states and conflict records. **No gap needs the frozen contract v0.1.** The gaps
   are in the HTTP API, the engine and the change journal (chapter 3).
4. **One gap was a broken promise, not a missing feature; #124 fixed it.** The API says a field the provider cannot hold is
   refused with 422 before acceptance. The code does not check it: such a write is accepted and then fails,
   or, for some fields, is reported `synced` although the provider never got the value (3.2). An optimistic
   client would turn that into a false "done", so it must be fixed before the client relies on `synced`.
5. **First slice: today's Musubi, not the core** (R1 switches to the core only after phase 7). Event edit,
   move and delete on the web, event delete and task edits on mobile, online only, with one shared state
   machine and a retry that reuses the same key. It needs one small Musubi server change: a repeated key
   returns the original result. Durable offline writes come second.

## 2. The life of one write

### 2.1 What happens today

| Client | Shown immediately | Waits for the server |
| --- | --- | --- |
| Mobile | Event create and update (`musubi:apps/client/store/useEventsStore.ts:119-185, 331-371`), Musubi attendance (`musubi:apps/client/components/calendar/EventDetailModal.tsx:109-141`) | Event delete (`useEventsStore.ts:258`), link and fork, series scope (`:308`), all task writes (`musubi:apps/client/services/taskCollection.ts:247-272`), provider RSVP (`musubi:apps/client/services/api.ts:613-620`) |
| Web | Inline task edits and Kanban moves, one at a time (`musubi:apps/web/src/calendar/components/TaskList.tsx:365-390`, `use-kanban-drag.ts:93-110`) | All event writes, including RSVP and series scope (`musubi:apps/web/src/calendar/event-mutations.ts:135-339`) |

Three weaknesses matter more than the missing cases:

- **A timeout counts as a failure.** Mobile removes a created event on any error, a timeout included, though
  the server may have saved it. Event and task writes send no `Idempotency-Key` (`api.ts:264-286, 378-603`),
  except the task fork.
- **The unconfirmed value is stored as if it were confirmed.** The mobile row goes to SQLite without a marker;
  the previous value lives only in a closure. If the app is killed, nothing knows the row is unconfirmed.
- **There is no queue.** The mobile database has no outbox table (`musubi:apps/client/db/schema.ts`). The web
  excludes mutations from its snapshot on purpose: "nothing offline may look saved"
  (`musubi:apps/web/src/offline/snapshot.ts:60-68`).

A good pattern already exists in the app: `musubi:apps/client/services/settingsSync.ts` keeps pending patches
and re-applies them over every server document. The design below generalises it and makes it durable.

### 2.2 The model on the device

- **`base`**: per entity, the last server document with its revision. Only server answers write it.
- **`ops`**: an ordered list, each with `key` (UUIDv7, also the idempotency key), entity id, `op`, `patch`,
  `base_rev`, state, first attempt time, mutation id and accepted revision.
- **`view`** = `base` + `ops` in order. It is computed and never stored as truth.

An operation is written to the device before it is sent. Once a send was attempted, its body and key never
change, because the server refuses a known key with another body (`idempotency_key_reused`). A further edit
becomes a new operation; edits not yet attempted may be merged into one.

### 2.3 States

The path is device → Musubi server → `POST /v1/mutations` → accept log → projection → delivery → provider.

| State | Entered by | The user sees | Left by |
| --- | --- | --- | --- |
| **queued** | The user's action. Applied to `view`, stored in `ops` | The change, as done. Offline: a small "waiting to send" mark at once | The sender picks it up |
| **sending** | The request left, or its answer was lost | The change. No mark for the first second | 202 → accepted; 4xx → refused; no answer → same key again |
| **accepted** | 202 with mutation, entity, `rev` | The change. A quiet "syncing" mark if not delivered within about 1 s [G] | `base` reaches `rev` → delivering |
| **delivering** | The server's own document contains the change; the op leaves `ops` | The same pixels, now drawn from `base`; the mark follows the server's `delivery` | Delivery outcome |
| **final** | Mutation `synced` | No mark | – |
| **uncertain** | Mutation `uncertain`: the provider may or may not have it | The change, "not confirmed yet" | The engine finds it, or the user chooses adopt or resend (`POST /v1/mutations/{id}/resolve`) |
| **conflict** | Mutation `conflict` | The provider's value and one line: "Your title 'X' was replaced by a newer change", with *Use mine* and *Keep* | `POST /v1/conflicts/{id}/resolve` |
| **refused** | A 4xx, or `failed` | See 4.1: depends on whether the value was taken back or kept | The user fixes or discards it |

Two rules make the handover invisible:

- **An op is dropped only when `base.rev >= accepted rev`.** A 202 alone is not enough: projection runs after
  it (p50 0.6 ms, p99 11.0 ms, `docs/research/phase3/bench-k10.md:34-43` **[M]**), so an older document could
  still arrive and flash the old value.
- **The op leaves and the new `base` enters in the same render.**

`failed` in the core does not mean "nothing happened"; it carries a reason. `GET /v1/mutations/{id}` has no
separate `rejected` state: a refusal is `failed` with the reason `rejected`, or a synchronous 422.

### 2.4 Which event moves it on

Today: `GET /v1/stream` sends only `{"cursor": seq}`; the reader fetches `/v1/changes` and gets the ids of the
changed entities, placements and collections, without documents (`crates/musubi-syncd/src/read.rs:567-685`).
Neither names the mutation. The client therefore has to poll `GET /v1/mutations/{id}` or hold `?wait=primary`.
The proposed path is one stream per tenant, held by the Musubi server, which passes to its own clients
`{mutation, entity, rev, state, reason, value}` (gaps G3 and G8). `value` says `kept` or `reverted`.

## 3. What the core gives, and what is missing

### 3.1 Already there

| Need | Where |
| --- | --- |
| A durable answer fast enough to be unnoticed | 202 after the accept log: p50 1.9 ms, p99 20.1 ms **[M]** (`docs/research/phase3/bench-k10.md:34-43`) |
| Safe repeat | `Idempotency-Key`: the same body returns the original mutation (`crates/musubi-store-sqlite/src/acceptlog/accept.rs:275-300`), kept 24 h from acceptance (`:28-29`) |
| Reading your own write before it is delivered | `GET /v1/entities/{id}` includes the overlay (`crates/musubi-syncd/src/read.rs:391-406`) |
| Editing an item just created | `create_of` (`crates/musubi-engine/src/accept.rs:316-335`) |
| Stale edit detection | `base_rev`, 409 `stale_revision` with `current` |
| Result per write and per placement | `GET /v1/mutations/{id}`, `crates/musubi-engine/src/deliver/status.rs` |
| Field-level merge with the provider | `merge3`, `crates/musubi-engine/src/merge.rs:186-274`: separate fields merge; on the same field the provider wins and ours is recorded |
| The losing value is not lost | `GET /v1/conflicts?entity=` with `ours`, `theirs`, `base`; `restore` or `dismiss` |
| Rollback after a refusal | `reject` compensates the entity (`crates/musubi-engine/src/deliver.rs:1165-1181`) |

### 3.2 Provider narrowing: the promise and the code

**Fixed in #124 (2026-12-23), after this study.** Accept now checks the patch against every provider the
entity is at, with the codec's own `project` and `encode`, and answers 422 `unsupported_field` naming the
values. A value found unstorable only at delivery fails that mutation and returns the entity to the
provider's state; it never ends `synced`. The text below describes `de07b3d`.

The promise: `docs/plan/phase3.md:372`, `docs/architecture/proposal.md` 3.5, `openapi.yaml` and the comment in
`crates/musubi-model/src/mutation.rs:21-27` all say that a write the only placement cannot carry is refused
with 422 before acceptance, because "silent loss is not allowed".

The code: `prepare` (`crates/musubi-engine/src/accept.rs:277-371`) checks the canonical model, attendees,
revision and kind. It never asks the provider's codec. Two results **[I]**, read from code, not run:

- **The codec refuses the field** (a time or recurrence on a Google task,
  `crates/musubi-google/src/encode.rs:735-763`): 202, then `failed` with `unsupported`
  (`deliver.rs:659-671`). This path does not go through `reject`, so the entity keeps a value that can never
  be sent.
- **The codec drops the field** (contact `pref` and the order of name parts, `encode.rs:773-793`; some
  participant and alert members, `:301-345`): the projected difference is empty, `request` returns "nothing to
  send" and the mutation ends **`synced`**.

Real fix (G5): run the placement's `project` and `encode` during accept. A refused field gives 422
`unsupported_field`; a field that would be dropped gives the same 422, or is accepted and listed as
approximated under the strictness rules of proposal 12.8. If a write becomes unsendable only after acceptance,
it is compensated like `reject`. The check needs no new contract type: `ProviderDescriptor.field_fidelity`
exists. Google fills it (`crates/musubi-google/src/provider.rs:742`), DAV does not yet.

### 3.3 Gaps

No row needs the frozen contract. "API" means an HTTP change that needs the owner's OK.

| # | Gap | Real fix | Class |
| --- | --- | --- | --- |
| G1 | 202 returns no `rev`; `accept` has it and drops it (`crates/musubi-syncd/src/write.rs:277-341`). The client cannot chain a second edit or tell when `base` caught up | Return `rev`, also for a repeated key (the outbox must store it) | API + store |
| G2 | The server draws the id of a new item (`write.rs:247`) | Optional `entity` on create, checked as a UUIDv7. The engine already takes the caller's id and answers `AlreadyExists` (`accept.rs:293-295`) | API |
| G3 | The journal knows only entity, placement and collection (`crates/musubi-model/src/journal.rs`). A placement entry is written only when its delivery value changes (`crates/musubi-store-sqlite/src/tenant.rs:1825-1836`), so a second conflict on a placement already in `conflict` tells nobody | Journal targets `Mutation` and `Conflict`, written in the same transaction as the outcome (`journal` is not frozen) | API + store |
| G4 | After a restart the client cannot ask "what is still open?"; `/v1/conflicts` requires an entity | List open mutations and unresolved conflicts per tenant, with a cursor | API |
| G5 | Collections do not expose capabilities, though `crates/musubi-model/src/capability.rs:1-2` says the API does. The check at accept and the late compensation of 3.2 are done (#124) | Expose capabilities per collection and kind, fill `field_fidelity` for DAV | API + engine |
| G6 | `failed` hides two cases: value taken back (`rejected`) or kept (`reauth_required`, `missing_scope`, `unsupported`, and a refusal when the entity has several placements) | Typed list of reasons in `openapi.yaml` and a `value: kept\|reverted` field per delivery | API |
| G7 | A stale `base_rev` refuses the whole write, even if the fields do not overlap | Client: rebase on `current` and send with a new key (4.2). A merge at accept is possible later, but not needed | Client |
| G8 | `/v1/changes` has no documents; a tenant may hold 16 streams | `include=canonical` (already in the client-offload study); the Musubi server holds one stream per tenant and fans out | API + Musubi |
| G9 | After 24 h a settled key is forgotten, so a repeated create would make a second item | G2 closes it for creates. A late update stops on `base_rev`, a late delete on not found | G2 + client |
| G10 | `openapi.yaml` calls `patch` a JSON merge patch; the code takes JSON pointers (`merge.rs:51-72`) | Correct the document and publish the type in the TypeScript client (R10) | API document |
| G11 | The devices have no durable queue, no base/view split and no sender | Shared package with the state machine; SQLite on mobile, IndexedDB on the web | Client |
| G12 | Musubi's own API does not replay an update or delete. Events check the revision first, so a retry after a lost answer looks like someone else's edit (`musubi:apps/api/src/handlers/events.ts:327-345`). Tasks answer 409 `task-mutation-duplicate`. The event key is stored only when there is an outbox intent (`musubi:packages/db/src/queries/event-outbox.ts:32-78`) | Look up the key before the revision and return the original receipt. Store the event key for every write. Creates already replay by id (`events.ts:247-252`) | Musubi API |

## 4. Hard cases

### 4.1 The provider refuses or narrows the change

| Outcome | Value on the server | What the client does |
| --- | --- | --- |
| 422 before acceptance | Never changed | Drops the op, shows the server value, keeps the typed text as a draft: "Google Tasks can't store a time. [Edit]" |
| `failed: rejected`, one placement | Taken back by compensation | The same. The new `base` arrives as a normal change |
| `failed: rejected`, several placements | Kept (proposal 12.5) | Keeps the value and marks the placement: "Not saved in Work calendar" |
| `failed: unsupported` | Since #124: taken back to the provider's state | The same as `failed: rejected`, one placement |
| `failed: reauth_required`, `missing_scope` | Kept, resumes after sign-in | "Sign in to Google to finish syncing", once per account and not per item |

The best refusal never happens: with capabilities on the collection (G5) the editor hides or disables the
field before the user fills it in.

### 4.2 An edit from another device or from the provider

- **Another device was faster:** 409 with `current`. The client compares its patch with what changed between
  its old `base` and `current`. No overlap: new `base_rev`, new key, send again; the user sees both changes.
  Overlap: a conflict line with both values; the client does not choose silently. After three failed
  rebases, as in `settingsSync.ts`, it stops and asks.
- **The provider was faster:** the core merges after a failed conditional write. The whole round (412, read,
  merge, resend) took 409 ms median **[M]**. The user sees something only when the same field was lost.
- **Change against deletion:** the whole item is in conflict and cannot be restored through the API
  (`not_restorable`). Offer "Create it again" from the recorded `ours`, as a new item.

### 4.3 Recurring events

- **This occurrence:** a patch under `recurrenceOverrides/<recurrence id>`. The first override must be sent as
  the whole member (`docs/plan/phase3.md:633`). The device identifies the occurrence by **series id +
  recurrence id**, never by an entity id: after delivery to Google an exception becomes an entity of its own
  (`crates/musubi-engine/src/project.rs:242-254`), and a client matching by id would show it twice or lose it.
- **Whole series:** an ordinary patch. The device shows it at once only if it expands recurrences itself
  (chapter 5). Until then it changes the visible occurrences only for title, colour and other fields that do
  not move time; a change of rule or start waits for the server.
- **This and following:** two dependent changes. The core gets it in phase 4 (R8). It stays non-optimistic
  until the server accepts it as one operation, because half a split is worse than a short wait.

### 4.4 Offline for hours, then replay

- Order is kept per item; different items may go in parallel. Edits never attempted are merged, and a create
  deleted before its first send disappears without a request.
- An op whose send **was** attempted keeps its key. If the first attempt is older than 24 h, the client first
  reads the item by its id and sends only if the change is not there (G2, G9).
- 503 and `Retry-After` stop the whole queue, not one op. Sending restarts when the network returns, the
  app comes to the foreground or the `Retry-After` time passes, not in a fixed loop.
- **Writes that notify other people** are different: Google sends invitations and cancellations itself
  (`sendUpdates=all`). If such an op waited longer than a day, or its event has passed, ask before sending [G].

### 4.5 The app is killed in the middle of a write

| Killed | After restart |
| --- | --- |
| Before the op was stored | The change is lost. So the store commits before the editor closes; both are local, one transaction |
| Stored, not sent | `queued`, sent normally |
| Sent, answer unknown | `sending`, same key; the server returns the original mutation |
| Accepted, outcome unknown | `accepted`; the state comes from G4 or `GET /v1/mutations/{id}` |

On the web only one tab may send; a Web Lock around the sender does that. Safari may delete stored data of a
site not used for seven days (see the client-offload study), so a web edit that was not sent must be visibly
"not sent yet". Logout deletes `base` and `ops`; with unsent ops it asks first.

### 4.6 Two devices

The second device never sees a pending op of the first; it sees the change once the server has it, with the
server's `delivery` state. The first device receives its own change through the stream too and recognises it by
mutation id (G3), so it is not applied twice. Two offline devices are two sequential writes: the second
gets 409 and follows 4.2.

### 4.7 Ids and dependent writes

- **The device draws the entity id** (G2), as Musubi already does for events and tasks. Provider ids stay in
  placements and the UI never uses them, so nothing is renamed after confirmation. Without G2 the client
  would need a map from temporary to real ids through every link, open screen and queued op.
- **Create, then edit:** the edit waits for the 202 of the create, not for the provider, and uses the `rev`
  from it (G1). The core accepts it even before projection.
- **If the first one fails:** a refused create holds its later edits; together they are one draft. After a
  refused edit, later edits of other fields are rebased and sent; edits of the same field are held.
- **Move between calendars:** phase 4 in the core (attach and detach). Until then the client does not imitate
  it with delete and create: that would lose replies and send cancellations.
- **RSVP:** a patch of the user's own participant; the core refuses any other (`not_own_attendee`). Writing
  replies over CalDAV is not built yet, so the client offers it only where capabilities allow (G5).

### 4.8 Rollback without flicker

1. Never blank the item and never reload the list. Remove the op and show `base` in one paint. The web Kanban
   already does this with `flushSync` and an animated return (`use-kanban-drag.ts:93-110`).
2. **A lost answer is not a refusal.** Only an explicit refusal removes an op.
3. If a moved item goes back, animate it from where the user sees it, and respect reduced motion.
4. Explain it once, at the item, with an action. If the item is off screen, use one notice; ten refusals of
   one cause are one notice.
5. Keep what the user typed. A refused text is a draft, not a loss.
6. If the user is editing the item when a new `base` arrives, the open field keeps their text.
7. Do not show a mark that would vanish at once: it appears after about 1 s. Offline and errors show at once.

## 5. Speed

Up to 0.1 s feels instantaneous and up to 1 s keeps the flow of thought
([Nielsen Norman Group](https://www.nngroup.com/articles/response-times-3-important-limits/)); a good web
interaction is at most 200 ms INP ([web.dev](https://web.dev/articles/inp)).

Where the time goes now: the core's share of a live write is about 14 ms median; the rest is the provider.
Live POST → synced was 365 ms median and 1 719 ms p95 at Google, 560 and 774 ms at iCloud; Google contacts
were 1 610 ms median (`docs/research/phase3/live-k11.md`, chapter 10) **[M]**. A faster server therefore cannot
make a confirmed write feel instant. Not waiting for it can.

| Lever | Effect | Allowed by the security model? |
| --- | --- | --- |
| Optimistic write | Feedback in one frame instead of a round trip | Yes: the client sends intent, the server decides |
| Local replica | Opening the app, changing day and searching need no network | Yes, as a rebuildable copy. Later, optional in proposal 5.8 |
| Prefetch of adjacent ranges | Swiping to the next week shows no spinner | Yes; reads only. Useful before the replica exists |
| Recurrences expanded on the device | A changed series redraws at once; ranges need no server | For display only, with the core's `musubi-recurrence` as WASM or native. The server checks the recurrence id |
| Documents in the change stream (G8) | One round trip less for each change from elsewhere | Yes |
| Show the cache first, then sync | Mobile runs provider sync first and blocks on it (`musubi:apps/client/hooks/useRefreshData.ts:64-72`) | Yes; Musubi only |
| Resume the stream from a cursor | Reconnect now causes a full refresh, because there is no event log (`musubi:apps/web/src/api/realtime.ts:66-70`) | Yes; the core has `since` and `Last-Event-ID` |
| `check_now` on the open calendar | Provider changes appear sooner; no effect on own writes | Yes, as a hint; the server limits it |
| The client reports provider state, a merge or "nothing changed" | – | **No.** The server never trusts it |

A pending op is only ever the client's request. The server validates every op as if there were no optimistic
UI, including ids, revision, attendee rights and recurrence id.

## 6. Plan

### 6.1 Slices

| Slice | Contents | Needs |
| --- | --- | --- |
| **1. Instant while online** | Shared state machine. Web: event edit, move, delete. Mobile: event delete, task edit, complete and delete; the existing event create and update move onto the same machine. Same key after a lost answer. Offline still refuses, as today | G12 (owner's OK: Musubi API) |
| **2. Durable and offline** | `ops` in SQLite and IndexedDB, replay, restart, "waiting to send", one sending tab | D1 and D2 |
| **3. Core API ready** | G1–G6, G8, G10. The part of G5 that corrected existing behaviour is done (#124) | Owner's OK for the API |
| **4. Reads as fast as writes** | Prefetch and cache first in Musubi now; replica, `include=canonical` and device expansion with the R10 client | Client-offload order |
| **5. Switch the transport to the core** | The same state machine, another adapter. Occurrence edits, conflict lines, RSVP | R1: after phase 7 |

Slice 1 is the smallest with the largest effect: every web event write now waits, and so do mobile task taps,
probably the most frequent small action **[G]**. It has no new storage and survives the switch to the core,
because the machine depends only on *id + key + base revision*, which both APIs have. Its limit: if the app is
killed while sending, the change may not have been saved, exactly as today. So it must not store the
unconfirmed value as confirmed, and the web warns before closing a tab that is still sending.

### 6.2 Tests

The machine is a pure function `(state, event) → (state, effects)`. Clock, network, storage and key generator
are passed in, so no test sleeps or depends on load.

| Test | Proves |
| --- | --- |
| One test per arrow in 2.3, and a table test in which every pair not listed is refused | No forgotten or accidental transition |
| Rollback for each row of 4.1: `view` equals `base` afterwards and the draft is kept | Clean return |
| Rollback of the first of three ops; the other two stay applied or held as in 4.7 | Rollback is not a snapshot restore |
| Answer lost after the server saved: exactly one item, one key, no rollback | G12 and idempotency |
| Old document between 202 and `rev`: `view` never shows the old value | No flicker |
| Stream event before the 202, twice, and out of order | Order independence |
| 409 without overlap, 409 with overlap, three rebases | 4.2 |
| Restart from stored state at each point of 4.5 | Durability (slice 2) |
| Generated orders of ops, answers and changes: at rest, `view` equals the server state | Convergence |
| Rendered component: one commit between the pending and the final value | The rule "same render" |
| Musubi server: the same key twice returns the same receipt; the same key with another body is refused | G12 |
| Core: a table over kinds, fields and providers: every write is 422, approximated and reported, or really held by the fake provider after `synced` | G5 |

Existing tests to extend: `musubi:apps/client/store/optimisticStores.spec.ts` and
`crates/musubi-engine/tests/cases/k7.rs`.

### 6.3 What to measure

Baseline first, on the current release, or the gain cannot be shown.

| Metric | From → to | Target |
| --- | --- | --- |
| Time to visual feedback | Input event → first frame with the change | p95 ≤ 100 ms on a mid-range phone; web INP ≤ 200 ms |
| Time to saved | Input → 202 on the device | Report p50 and p95; no target before a baseline |
| Time to confirmed | Input → `synced` on the device | Report per provider and kind; compare with the live numbers above |
| Handover flicker | Renders in which a pending field shows an older value | 0 |
| Refused, conflict and rebased writes | Share of all writes, per reason | A rising 422 share means capabilities are missing in the UI |
| Age of the oldest unsent op | At app start and when sending ends | Report; alert on ops older than 24 h |

Record ids, times and reason codes only, never titles or attendees.

## 7. Decisions for the owner

| # | Question | Recommendation |
| --- | --- | --- |
| D1 | "Nothing offline may look saved" (web) and "never an offline optimistic completion" (`musubi:apps/client/services/widgetTaskActions.ts:12-14`) forbid slice 2. Replace them? | Yes, with: *an unsent change is shown, always with a visible mark*. Keep the widget rule until the widget can show that mark |
| D2 | May writes that notify other people wait offline? | Yes, but ask again after a day or once the event has passed |
| D3 | Mark in-progress writes at once, or after a delay? | After about 1 s; offline and errors at once |
| D4 | Allow the API changes G1–G6, G8 and G10? | Yes, capabilities per collection (G5) first |
| D5 | Allow the replay change in Musubi's API (G12)? | Yes; slice 1 depends on it |

## 8. Open risks

- **Chapter 3.2 was read, not run;** #124 has since fixed it with its own tests. The table test above
  remains useful for the capabilities of G5.
- **The core's write path is only partly verified live.** `docs/contract/v0.md`, chapter 3, lists what is
  not: replies, series on iCloud, moving or cancelling an occurrence, uncertain update and delete, 429 and 503.
- **The provider dry run adds work to accept.** Its cost is not measured; the 1.9 ms median must be measured
  again with it.
- **G3 adds journal entries** for each write; the effect on its size and on readers is not measured.
- **Two write paths until the switch.** If slice 1 is built around Musubi's delivery statuses instead of the
  states in 2.3, the switch to the core becomes a rewrite.
- **No field data.** Which writes are the most frequent, and how often they conflict, is unknown until 6.3 runs.
