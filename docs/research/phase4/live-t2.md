# Phase 4: live test T2, moves between calendars

Status: **partial**, 2026-12-22 · plan: [phase4.md](../../plan/phase4.md), chapter 8 · script: [`scripts/live/t2_moves.py`](../../../scripts/live/t2_moves.py)

| Half | State | What waits for it |
| --- | --- | --- |
| Google (Q1–Q7) | **run, mostly unanswered.** Q6 is answered. Q1–Q5 are not: Google refuses `events.move` under the scope the plan chose. Q7 (a move by hand) was not made | L6 (`move_is_not_a_delete`, the pairing rule of plan 4.5), the fake Google's `events.move` in L0 |
| iCloud (Q8–Q12) | **open**: no Apple account that is not Pilot A's; the script's list of DAV test accounts is empty | L6 for DAV, the fake DAV's `MOVE` in L0, whether the marker (C1) survives a move at iCloud |
| Generic CalDAV (Q8–Q11) | answered **for Radicale 3.9.4 on localhost only** (section 3) | nothing; it is what the conformance target Radicale will show |

## 1. Question

How does a move of an event between two calendars of one account show in the provider's changes: which ids and UIDs survive, what each side's delta returns and when, and what a direct read of the old address answers. Phase 4 needs it for safeguard 3 of proposal 12.7, "a move is not a delete".

## 2. Google

### 2.1 Method and limits

- 2026-12-22, the Google test account only, approved by the owner for this run. The refresh tokens kept from phase 3 answered `invalid_grant`; the owner gave a new consent for `calendar.app.created` and `calendar.readonly` with the existing K11 client. Before any write the script read the id of the token's primary calendar and continued only because it was the test account.
- Two runs of the script, 133 recorded requests, at most one per second, no `429` or `503`. It wrote only into four calendars it created (`musubi-t2-<run>-a`, `-b`); events had no attendees and every call carried `sendUpdates=none`.
- Run 1 stopped at the refused move. Run 2 used the script as changed in this PR (a refused move is recorded and the run goes on; cleanup, section 2.4).
- Cleanup: every calendar was deleted and then read by its own id until Google answered `404`. Nothing of either run is left in the account.
- Records: account → `owner@example.com`; tokens are not in them. Ids below belong to deleted test objects.

### 2.2 Answers

| # | Question | Answer |
| --- | --- | --- |
| Q1 | `events.move`: do id, `iCalUID`, private properties survive? | **Not answered: `403`.** `POST …/events/{id}/move?destination=…&sendUpdates=none` between two calendars the client itself created is refused with `PERMISSION_DENIED`, `ACCESS_TOKEN_SCOPE_INSUFFICIENT`, method `calendar.v3.Events.Move`. `insert`, `patch`, `delete`, `import`, `instances` and `list` in the same calendars work under `calendar.app.created` |
| Q2, Q3 | deltas and `get` after a move | not answered (no move happened) |
| Q4 | a series with one exception | the move of the series is refused the same way. Known from the setup: instances have ids `<series id>_<start in UTC>` (`…1_20270123T080000Z`), and a changed instance comes in the delta as its own item with `recurringEventId` |
| Q5 | moving back | not asked |
| Q6 | delete in A, then `import` of the same `iCalUID` into B | **answered.** The imported event gets **the same `id`** as the deleted one (`iCalUID` is `<id>@google.com`, and `import` derives the id from it). In the first round after it, A's delta has the id as `cancelled` and B's delta has the same id as `confirmed` with the same `iCalUID`, `sequence` 0 and **no `extendedProperties`** (the deleted event had `private["musubi.t2"]`) |
| Q7 | the same move by hand in Google Calendar | not made in these runs |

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

### 2.4 Deleting a calendar (found by the cleanup)

| request | answer |
| --- | --- |
| `calendars.delete` | `204` |
| `calendarList.list` 27 s later | the calendar is not listed |
| `calendars.get` by id after the delete | `200` with the whole calendar for a while: 3 s for three of the four calendars, **61 s** for the fourth (65 reads, one per second), then `404` |
| a second `calendars.delete` while `get` still answers `200` | **`400 Bad Request`**, not `404` |

T13 saw the same lag once (26 s). The script now deletes a calendar once, remembers that in its journal, and waits up to 90 reads for the `404`.

### 2.5 What it changes in the plan

- **Scope (plan chapter 8, package T2).** `calendar.app.created` does not allow `events.move`. Q1–Q5 need a wider scope on the test account (`calendar.events` is the next one; which narrower one Google accepts is **(not verified)**), which is the owner's decision. Q7 needs none: a move made by hand in Google Calendar shows what L6 has to recognise.
- **Pairing (plan 4.5, package L6).** On Google, "the same remote id in another collection of the account" is not proof of a move: a delete followed by an import of the same `iCalUID` produces exactly that. Both cases keep the record, so pairing by id stays the safe rule. But the reappeared event carries no private properties, so **the marker (C1) is gone on it**: a paired item without its marker, outside the first read after a restore, is marked again, never detached (package L8).
- **Collection delete (package L10).** After `calendars.delete`, `get` by id proves nothing for about a minute and a repeated delete is a `400`. The listing is right at once. So L10 settles a delete by discovery, as chapter 7 (C4) already says, and treats `400` on a repeated delete of a calendar it deleted as "already deleted", with a fake that reproduces both.
- **Whether a real move keeps the private properties** (the marker) is still open; it is Q1.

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

- **Google, Q1–Q5** (move by API): waits for the owner's decision on a wider scope for the test account. **Q7** (move by hand): waits for the owner to move one event in Google Calendar during a run with `--ui`; it needs no new scope.
- **iCloud, Q8–Q12:** everything, including whether `MOVE` is accepted at all, whether iCloud rewrites the body or the name on a move, and what Calendar.app sends. Waits for an Apple account that is not Pilot A's, whose hash is then added to the script's list in a reviewed commit.
- Until both are answered, L6 is not accepted (plan chapter 2, entry condition 5) and the pairing rule of plan 4.5 stays **(not verified)** for Google and iCloud.
