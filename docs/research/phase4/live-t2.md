# Phase 4: live test T2, moves between calendars

Status: **partial**, 2026-12-22 · plan: [phase4.md](../../plan/phase4.md), chapter 8 · script: [`scripts/live/t2_moves.py`](../../../scripts/live/t2_moves.py)

| Half | State | What waits for it |
| --- | --- | --- |
| Google (Q1–Q7) | **answered** (section 2). Not covered: a series moved by hand | L6 (`move_is_not_a_delete`, the pairing rule of plan 4.5), the fake Google's `events.move` in L0 |
| iCloud (Q8–Q12) | **open**: no Apple account that is not Pilot A's; the script's list of DAV test accounts is empty | L6 for DAV, the fake DAV's `MOVE` in L0, whether the marker (C1) survives a move at iCloud |
| Generic CalDAV (Q8–Q11) | answered **for Radicale 3.9.4 on localhost only** (section 3) | nothing; it is what the conformance target Radicale will show |

## 1. Question

How does a move of an event between two calendars of one account show in the provider's changes: which ids and UIDs survive, what each side's delta returns and when, and what a direct read of the old address answers. Phase 4 needs it for safeguard 3 of proposal 12.7, "a move is not a delete".

## 2. Google

### 2.1 Method and limits

- 2026-12-22, the Google test account only, approved by the owner for this run. The refresh tokens kept from phase 3 answered `invalid_grant`; the owner gave a new consent for `calendar.app.created` and `calendar.readonly` with the existing K11 client. Before any write the script read the id of the token's primary calendar and continued only because it was the test account.
- Five runs of the script on one day, 374 recorded requests, at most one per second, no `429` or `503`. It wrote only into the ten calendars it created (`musubi-t2-<run>-a`, `-b`); events had no attendees and every call carried `sendUpdates=none`.
- Run 1 stopped at the refused move. Runs 2 to 4 used the script as changed in this PR: a refused move is recorded and the run goes on; cleanup as in section 2.4; from run 4 on a `410` on a sync token is recorded and followed by a full read. In runs 3 and 4 the coordinator moved one event by hand in Google Calendar's web interface, signed in as the test account, while the script read both calendars (run 3 stopped at the `410`; run 4 repeated the step). Run 5 had a token with `calendar.events` added, which the owner approved for this run only; the script refuses any write outside the calendars in its journal whatever the scope allows, and the token was revoked after the run (`revoke` answered `200`, the next refresh `invalid_grant`).
- Cleanup: every calendar was deleted and then read by its own id until Google answered `404`. Nothing of any run is left in the account.
- Records: account → `owner@example.com`; tokens are not in them. Ids below belong to deleted test objects.

### 2.2 Answers

Each answer names the runs it rests on. One run is one observation.

| # | Question | Answer |
| --- | --- | --- |
| Q1 | `events.move`: do id, `iCalUID`, private properties survive? | Under `calendar.app.created` alone: **`403`** `ACCESS_TOKEN_SCOPE_INSUFFICIENT`, even between two calendars the client created (`insert`, `patch`, `delete`, `import`, `list` work under it). With `calendar.events`: `200`. `id`, `iCalUID`, `created` and `sequence` survive. **The private extended properties do not arrive in the target** (run 5). The source's cancelled entry does not show them either; only the answer of the move itself still has them, and they are back when the event is moved back by API (Q5). The answer's body is not the moved event: it has `status: cancelled`, the old etag and the target as organizer |
| Q2 | both deltas after the move | run 5 only: in the first round, at once, the source lists the id as `cancelled` and the target lists it as `confirmed` with a new etag. Both sync tokens stayed valid over three moves by API (single, series, back) |
| Q3 | `get` by the old id | run 5 (API) and runs 3 and 4 (by hand): the source answers `200` with `status: cancelled`, not `404`, and the entry is a stub: no `created`, `summary`, `organizer` or private properties, start in 2000. Target: `200`, `confirmed` |
| Q4 | a series with one exception | run 5 only: the series moves whole: the source's delta lists the master and the changed instance as `cancelled`, the target's lists both as `confirmed`, the instance under the same id `<series id>_<start in UTC>` with `recurringEventId`. Moving one instance is refused: `400 cannotChangeOrganizerOfInstance` |
| Q5 | moving back | run 5 only, by API: `200`. The id is `confirmed` again in the first calendar, **with its private properties back**, and `cancelled` in the second. A returning id revives the entry; it does not make a second one. Moving back by hand was not tested |
| Q6 | delete in A, then `import` of the same `iCalUID` into B | runs 2 to 5: the imported event gets **the same `id`** as the deleted one (`iCalUID` is `<id>@google.com`, and `import` derives the id from it). In the first round after it, A's delta has the id as `cancelled` and B's delta has the same id as `confirmed` with the same `iCalUID`, `sequence` 0 and **no `extendedProperties`** (the deleted event had `private["musubi.t2"]`) |
| Q7 | the same move by hand in Google Calendar | **Runs 3 and 4:** the event keeps its `id`, `iCalUID`, `created` and `sequence`; the source keeps the id as a `cancelled` stub and the target has it as `confirmed`, changed 1.08 to 1.16 s after the source (as in the three API moves of run 5); **the private extended properties are gone in the target**; **the source's sync token answers `410 fullSyncRequired`** soon after the move (run 3: a read 4 ms after the source's change still got `200` with no items, the next one 4 s later got `410`; run 4: `200` 3 s before the change, `410` 1 s after it). **Run 4 only** (run 3 stopped at the `410`): the target's token stays valid and its next delta lists the event; a full read of the source with `showDeleted=true` lists the id as `cancelled`. Not measured: a full read without `showDeleted`; by Google's documentation it leaves deleted events out |

### 2.3 Evidence

```
Run 5, with calendar.events:
POST /calendars/<a>/events/musubit2a81f0cfc0/move?destination=<b>&sendUpdates=none   200
  {"id": "musubit2a81f0cfc0", "status": "cancelled", "etag": <the etag before the move>,
   "organizer": {"displayName": "musubi-t2-a81f0cfc-b"}, "extendedProperties": {"private": {…}}}
GET <a>/events?syncToken=…   [{"id": "musubit2a81f0cfc0", "status": "cancelled"}]
GET <b>/events?syncToken=…   [{"id": "musubit2a81f0cfc0", "status": "confirmed", "sequence": 0}]   (no extendedProperties)
GET <a>/events/musubit2a81f0cfc0   200 cancelled        GET <b>/events/musubit2a81f0cfc0   200 confirmed, no extendedProperties
series:  <a> delta  […1 cancelled, …1_20270123T080000Z cancelled]   <b> delta  […1 confirmed, …1_20270123T080000Z confirmed]
POST <b>/events/musubit2a81f0cfc1_20270123T080000Z/move   400 cannotChangeOrganizerOfInstance
move back:  <a> delta [{"id": …0, "status": "confirmed", "extendedProperties": {"private": {…}}}]   <b> delta [{"id": …0, "status": "cancelled"}]

Runs 1 and 2, with calendar.app.created only:
POST /calendars/<a>/events/musubit256bb54ef0/move?destination=<b>&sendUpdates=none
  403 {"error": {"code": 403, "message": "Request had insufficient authentication scopes.",
       "status": "PERMISSION_DENIED", "details": [{"reason": "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
       "metadata": {"service": "calendar-json.googleapis.com", "method": "calendar.v3.Events.Move"}}]}}
  (the event before: status confirmed, iCalUID musubit256bb54ef0@google.com,
   extendedProperties.private {"musubi.t2": "musubit256bb54ef0"})

DELETE /calendars/<a>/events/musubit256bb54ef2?sendUpdates=none                    204
POST   /calendars/<b>/events/import  {"iCalUID": "musubit256bb54ef2@google.com", …}  200
  id musubit256bb54ef2, iCalUID musubit256bb54ef2@google.com, status confirmed, no extendedProperties
GET /calendars/<a>/events?syncToken=…   [{"id": "musubit256bb54ef2", "status": "cancelled"}]
GET /calendars/<b>/events?syncToken=…   [{"id": "musubit256bb54ef2", "status": "confirmed",
                                          "iCalUID": "musubit256bb54ef2@google.com", "sequence": 0}]
```

Run 4, the move by hand (times UTC; one line per request):

```
19:51:47.750  GET <a>/events?syncToken=T_a        200  items []
19:51:48.779  GET <b>/events?syncToken=T_b        200  items []
19:51:49      GET <a>/events/musubit298c8a5473    200  confirmed, private {"musubi.t2": …}
19:51:50      GET <b>/events/musubit298c8a5473    404
              -- the move: source `updated` 19:51:50.852, target `updated` 19:51:52.013 --
19:51:51.776  GET <a>/events?syncToken=T_a        410  fullSyncRequired, location syncToken
19:51:52.821  GET <a>/events?showDeleted=true     200  … {"id": "musubit298c8a5473", "status": "cancelled"}
19:51:53.817  GET <b>/events?syncToken=T_b        200  [{"id": "musubit298c8a5473", "status": "confirmed",
                                                         "iCalUID": "musubit298c8a5473@google.com", "sequence": 0}]
              GET <a>/events/musubit298c8a5473    200  cancelled, no extendedProperties
              GET <b>/events/musubit298c8a5473    200  confirmed, no extendedProperties
```

What caused the `410`: the move by hand, on the source side. The source's token was the only one that failed, both times within 4 s of the move, after 10 (run 3) and 6 (run 4) reads with the same token had answered `200` over 36 and 20 s. The target's token, as old and of an equally new calendar, stayed valid. Runs 1 and 2 made no move, in calendars just as new and with a delete and an import in them, and saw no `410`. Three moves by API in run 5 (single, series, back) caused none: both tokens stayed valid. So Google Calendar's own interface does something `events.move` does not. Not known: what exactly, and whether it depends on the size or age of the calendar.

### 2.4 Deleting a calendar (found by the cleanup)

| request | answer |
| --- | --- |
| `calendars.delete` | `204` |
| `calendarList.list` 12.6 s after the delete of the second calendar of run 1 (no earlier listing was read) | the calendar is not listed, while `get` by id still answers `200` |
| `calendars.get` by id after the delete | `200` with the whole calendar for a while, then `404`: 2 to 3 s for seven of the ten calendars; between 27 and 43 s for one (run 1); **60 and 61 s** for two (runs 2 and 5; 61 and 62 reads, one per second) |
| a second `calendars.delete` while `get` still answers `200` (run 1, once) | **`400 Bad Request`**, not `404` |

T13 saw the same lag once (26 s). The script now deletes a calendar once, remembers that in its journal, and waits up to 90 reads for the `404`.

### 2.5 What it changes in the plan

- **Scope (plan chapter 8, package T2).** `calendar.app.created` does not allow `events.move`; `calendar.events` does. The engine never issues a move (plan chapter 6), so this changes only what T2 needs.
- **A move by API matches the plan's assumption** (`cancelled` in the source's delta, the same `id` in the target's, at once). A move by hand does not:
- **The source side of a move by hand arrives as a full read (plan 4.5, package L6).** After it the source's token answers `410`, which the adapter turns into a full read (`musubi-google/src/provider.rs:204-209`), and that read does not ask for deleted events (no `showDeleted` in the adapter). So the engine learns of the source side only as **absence from a full read**, never as a tombstone in a delta. The plan assumed "`cancelled` in the source and the same `id` in the target" in the deltas. The pairing must therefore accept a disappearance seen by a full read, and the wait "for the end of the account's delta round" must include a full read forced by `410`. The target's delta can arrive first, so for a while the id is live in two calendars.
- **Direct read (package L6).** `get` by id of a moved event answers `200` with `status: cancelled`, not `404`. The deletion evidence "`404`/`410` on a direct read" must read `cancelled` as gone at Google.
- **A move and an import differ in the object, not in the deltas (plan 4.5, package L6).** Both show the id `cancelled` in the source's delta and `confirmed` in the target's. What differs:

  | | move (by API run 5; by hand runs 3 and 4) | delete, then import (runs 2 and 5) |
  | --- | --- | --- |
  | `created` in the target | the same as before the move | new (run 5: 19:55:48 before, 19:56:16 after) |
  | the source's entry in the **delta** | a stub of four fields (`kind`, `etag`, `id`, `status`), run 5 | the same stub, runs 2 to 5 |
  | the source's entry by `get` | a stub: no `created`, `summary`, `organizer`, private properties; start in 2000 (runs 3, 4, 5) | **not measured**: `get` was made only before the delete |
  | the source's entry in a `showDeleted` listing (run 4, once) | the same stub | the whole event with `created`, `summary`, `organizer` and private properties |

  What `created` can prove: an event in the target with the same id **and the same `created`** as the item we stored for the source is that event, moved (five moves, the series' exception too, no exception to it). A different `created` is another event under the same id (the imports of runs 2 to 5). What it cannot prove: anything at a provider without such a field, and anything about a client that sets `created` itself on import, which was not tried. The delta never tells a move from a delete. Whether a direct `get` does is open until the next run (the script now reads the deleted event once). So the plan (4.5) treats a disappearance at Google as unproven unless the item is nowhere in the account.
- **The marker does not survive (chapter 7 C1, package L8).** After a move by API, a move by hand and a delete with import, the event in the target has no private extended properties (they return if the event is moved back by API, run 5). The link is kept only by the pairing in that round; L8 marks the paired item again. A link whose move happened after a backup is found again by the same pairing (the backup knows the id), not by the marker.
- **Collection delete (package L10).** After `calendars.delete`, `get` by id proves nothing for about a minute and a repeated delete is a `400`. The listing no longer had the calendar when first read, 12.6 s after the delete; how soon it drops it was not measured. So L10 settles a delete by discovery, as chapter 7 (C4) already says, and treats `400` on a repeated delete of a calendar it deleted as "already deleted", with a fake that reproduces both.
- **A returning id revives the placement (package L6).** Moving back makes the id live again in the first calendar; the engine must take a `cancelled` item that turns `confirmed` as the same item, which is what one item per (collection, remote key) gives.

## 3. Generic CalDAV: Radicale 3.9.4

Method: the script's DAV half against a Radicale 3.9.4 on `127.0.0.1` (no authentication, file storage), with a local copy of the script whose list of DAV test accounts held the Radicale user. 40 requests, exit 0, both collections deleted and read back as gone. Radicale stands for no real provider: these answers say what the protocol allows and what the CI target does, not what iCloud does.

| # | Question | Radicale's answer |
| --- | --- | --- |
| Q8 | `MOVE` between two collections | `201`, no `ETag` and no `Location` in the answer; the same for a series with one exception in one resource |
| Q9 | Both deltas, and the resource after the move | In the first round after the move: `sync-collection` of the source lists the old address with `404`, of the target the new address with `200`. `GET` of the old address is `404`. The moved resource has the same UID, the same `X-MUSUBI-T2` property, both `VEVENT`s of the series, and **the same ETag as before the move** |
| Q10 | Moving back under another resource name | `201`; the first collection lists the new name with `200`, the second the old name with `404`; UID, `X-` property and ETag unchanged |
| Q11 | `DELETE` in A, `PUT` with the same UID in B | source lists the old address with `404`, target the new one with `200` and another ETag (the body has a new `DTSTAMP`). In the deltas it differs from a move only by the ETag |
| Q12 | A move made in a calendar client | not asked: no client was used |

Evidence (addresses shortened to the collection; ETags to eight characters):

```
MOVE …-a/…-single.ics -> …-b/…-single.ics           201
REPORT sync-collection …-a/   …-a/…-single.ics      404 Not Found
REPORT sync-collection …-b/   …-b/…-single.ics      200 OK   etag "c61887ae…"   (before the move: "c61887ae…")
GET …-a/…-single.ics                                404
GET …-b/…-single.ics                                200  UID afb9610b-single  X-MUSUBI-T2:afb9610b
MOVE …-b/…-single.ics -> …-a/…-renamed.ics          201
REPORT sync-collection …-a/   …-a/…-renamed.ics     200 OK   etag "c61887ae…"
REPORT sync-collection …-b/   …-b/…-single.ics      404 Not Found
MOVE …-a/…-series.ics -> …-b/…-series.ics           201  ->  GET: 2 VEVENT, UID afb9610b-series, etag "21d96f3d…"
DELETE …-a/…-twin.ics ; PUT …-b/…-twin2.ics (same UID)
REPORT sync-collection …-a/   …-a/…-twin.ics        404 Not Found
REPORT sync-collection …-b/   …-b/…-twin2.ics       200 OK   etag "03c0c4f6…"
```

What follows for the plan, for Radicale only:

- A move is a disappearance in one collection and an appearance in another, with the UID kept and the resource name free to change. That is what plan 4.5 assumes ("pairs a disappearance with an appearance of the same remote id or UID in another collection"); pairing must use the UID, not the name (Q10).
- A delete followed by a `PUT` with the same UID looks the same in the deltas (Q11). So by UID alone the engine cannot tell a move from a copy made by a client and a delete; both keep the record, which is the safe side for safeguard 3.
- The `X-` property survives a move, so a marker (C1) would too.
- Radicale's ETag follows the content, not the address: equal ETags in two collections do not mean the same resource.

No assumption of the plan is contradicted by Radicale's answers. What Google's answers change is in section 2.5.

## 4. Open

- **Google:** a series moved by hand, a move back by hand, a full read without `showDeleted`, a second really deleted event to compare with the stub, and why the interface's move invalidates the source's token. None blocks L6: the plan takes the harder case (full read, no marker, a held disappearance) as the rule. `get` of a really deleted event is also open: the script asks it from the next run on.
- **iCloud, Q8–Q12:** everything, including whether `MOVE` is accepted at all, whether iCloud rewrites the body or the name on a move, and what Calendar.app sends. Waits for an Apple account that is not Pilot A's, whose hash is then added to the script's list in a reviewed commit.
- For Google the pairing rule of plan 4.5 now rests on these runs, each claim with its count. Entry condition 5 of the plan (chapter 2) still waits for the iCloud half, and the rule stays **(not verified)** for DAV providers other than Radicale.
