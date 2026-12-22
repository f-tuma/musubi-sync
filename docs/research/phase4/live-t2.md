# Phase 4: live test T2, moves between calendars

Status: **partial**, 2026-12-22 · plan: [phase4.md](../../plan/phase4.md), chapter 8 · script: [`scripts/live/t2_moves.py`](../../../scripts/live/t2_moves.py)

| Half | State | What waits for it |
| --- | --- | --- |
| Google (Q1–Q7) | **run; Q6 and Q7 answered.** Q1–Q5 are not: Google refuses `events.move` under the scope the plan chose | L6 (`move_is_not_a_delete`, the pairing rule of plan 4.5), the fake Google's `events.move` in L0 |
| iCloud (Q8–Q12) | **open**: no Apple account that is not Pilot A's; the script's list of DAV test accounts is empty | L6 for DAV, the fake DAV's `MOVE` in L0, whether the marker (C1) survives a move at iCloud |
| Generic CalDAV (Q8–Q11) | answered **for Radicale 3.9.4 on localhost only** (section 3) | nothing; it is what the conformance target Radicale will show |

## 1. Question

How does a move of an event between two calendars of one account show in the provider's changes: which ids and UIDs survive, what each side's delta returns and when, and what a direct read of the old address answers. Phase 4 needs it for safeguard 3 of proposal 12.7, "a move is not a delete".

## 2. Google

### 2.1 Method and limits

- 2026-12-22, the Google test account only, approved by the owner for this run. The refresh tokens kept from phase 3 answered `invalid_grant`; the owner gave a new consent for `calendar.app.created` and `calendar.readonly` with the existing K11 client. Before any write the script read the id of the token's primary calendar and continued only because it was the test account.
- Four runs of the script, 268 recorded requests, at most one per second, no `429` or `503`. It wrote only into the eight calendars it created (`musubi-t2-<run>-a`, `-b`); events had no attendees and every call carried `sendUpdates=none`.
- Run 1 stopped at the refused move. Runs 2 to 4 used the script as changed in this PR: a refused move is recorded and the run goes on; cleanup as in section 2.4; from run 4 on a `410` on a sync token is recorded and followed by a full read. In runs 3 and 4 the coordinator moved one event by hand in Google Calendar's web interface, signed in as the test account, while the script read both calendars (run 3 stopped at the `410`; run 4 repeated the step).
- Cleanup: every calendar was deleted and then read by its own id until Google answered `404`. Nothing of any run is left in the account.
- Records: account → `owner@example.com`; tokens are not in them. Ids below belong to deleted test objects.

### 2.2 Answers

| # | Question | Answer |
| --- | --- | --- |
| Q1 | `events.move`: do id, `iCalUID`, private properties survive? | **Not answered: `403`.** `POST …/events/{id}/move?destination=…&sendUpdates=none` between two calendars the client itself created is refused with `PERMISSION_DENIED`, `ACCESS_TOKEN_SCOPE_INSUFFICIENT`, method `calendar.v3.Events.Move`. `insert`, `patch`, `delete`, `import`, `instances` and `list` in the same calendars work under `calendar.app.created` |
| Q2, Q3 | deltas and `get` after a move | not answered (no move happened) |
| Q4 | a series with one exception | the move of the series is refused the same way. Known from the setup: instances have ids `<series id>_<start in UTC>` (`…1_20270123T080000Z`), and a changed instance comes in the delta as its own item with `recurringEventId` |
| Q5 | moving back | not asked |
| Q6 | delete in A, then `import` of the same `iCalUID` into B | **answered.** The imported event gets **the same `id`** as the deleted one (`iCalUID` is `<id>@google.com`, and `import` derives the id from it). In the first round after it, A's delta has the id as `cancelled` and B's delta has the same id as `confirmed` with the same `iCalUID`, `sequence` 0 and **no `extendedProperties`** (the deleted event had `private["musubi.t2"]`) |
| Q7 | the same move by hand in Google Calendar | **answered, twice the same.** The event keeps its `id`, `iCalUID`, `created` and `sequence`. The source keeps the id as `cancelled`; the target has it as `confirmed`, changed 1.1 to 1.2 s after the source. **The private extended properties are gone in the target.** The target's sync token stays valid and its next delta lists the event. **The source's sync token is invalid from the first read after the move: `410 fullSyncRequired`**; the same token had answered `200` 4 s earlier. A full read of the source lists the id as `cancelled` only with `showDeleted=true`. `get` by the old id in the source answers `200` with `status: cancelled`, never `404` |

### 2.3 Evidence

```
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

What caused the `410`: the move, on the source side. The source's token was the only one that failed, both times at the first read after the move, after 9 (run 3) and 6 (run 4) reads with the same token had answered `200` over 36 and 24 s. The target's token, as old and of an equally new calendar, stayed valid. Runs 1 and 2 made no move, in calendars just as new and with a delete and an import in them, and saw no `410`. Not known: whether `events.move` by API does the same (Q1–Q5), and whether it depends on the size or age of the calendar.

### 2.4 Deleting a calendar (found by the cleanup)

| request | answer |
| --- | --- |
| `calendars.delete` | `204` |
| `calendarList.list` 27 s later | the calendar is not listed |
| `calendars.get` by id after the delete | `200` with the whole calendar for a while: a few seconds for most of the eight calendars, **61 s** for the slowest (65 reads, one per second), then `404` |
| a second `calendars.delete` while `get` still answers `200` | **`400 Bad Request`**, not `404` |

T13 saw the same lag once (26 s). The script now deletes a calendar once, remembers that in its journal, and waits up to 90 reads for the `404`.

### 2.5 What it changes in the plan

- **Scope (plan chapter 8, package T2).** `calendar.app.created` does not allow `events.move`. Q1–Q5 need a wider scope on the test account (`calendar.events` is the next one; which narrower one Google accepts is **(not verified)**), which is the owner's decision.
- **The source side of a move arrives as a full read (plan 4.5, package L6).** After a move by hand the source's token answers `410`, which the adapter turns into a full read (`musubi-google/src/provider.rs:204-209`), and that read does not ask for deleted events (no `showDeleted` in the adapter). So the engine learns of the source side only as **absence from a full read**, never as a tombstone in a delta. The plan assumed "`cancelled` in the source and the same `id` in the target" in the deltas. The pairing must therefore accept a disappearance seen by a full read, and the wait "for the end of the account's delta round" must include a full read forced by `410`. The target's delta can arrive first, so for a while the id is live in two calendars.
- **Direct read (package L6).** `get` by id of a moved event answers `200` with `status: cancelled`, not `404`. The deletion evidence "`404`/`410` on a direct read" must read `cancelled` as gone at Google.
- **Pairing by id is not proof of a move (plan 4.5, package L6).** A delete followed by an import of the same `iCalUID` gives the same id in another calendar too. Both cases keep the record, so pairing by id stays the safe rule.
- **The marker does not survive (chapter 7 C1, package L8).** After a move by hand and after delete and import, the event has no private extended properties. The link is kept only by the pairing in that round; L8 marks the paired item again. A link whose move happened after a backup is found again by the same pairing (the backup knows the id), not by the marker.
- **Collection delete (package L10).** After `calendars.delete`, `get` by id proves nothing for about a minute and a repeated delete is a `400`. The listing is right at once. So L10 settles a delete by discovery, as chapter 7 (C4) already says, and treats `400` on a repeated delete of a calendar it deleted as "already deleted", with a fake that reproduces both.
- Whether `events.move` by API behaves like the move by hand (private properties, the `410`) is still open; it is Q1–Q5.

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

- **Google, Q1–Q5** (move by API, a series, moving back): waits for the owner's decision on a wider scope for the test account. A series was not moved by hand either.
- **iCloud, Q8–Q12:** everything, including whether `MOVE` is accepted at all, whether iCloud rewrites the body or the name on a move, and what Calendar.app sends. Waits for an Apple account that is not Pilot A's, whose hash is then added to the script's list in a reviewed commit.
- Until both are answered, L6 is not accepted (plan chapter 2, entry condition 5) and the pairing rule of plan 4.5 stays **(not verified)** for Google and iCloud.
