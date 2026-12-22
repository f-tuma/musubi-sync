# Phase 4: live test T2, moves between calendars

Status: **partial**, 2026-12-22 · plan: [phase4.md](../../plan/phase4.md), chapter 8 · script: [`scripts/live/t2_moves.py`](../../../scripts/live/t2_moves.py) at `444c95a`

| Half | State | What waits for it |
| --- | --- | --- |
| Google (Q1–Q7) | **not run**: the owner approved it for the test account, but both refresh tokens kept from phase 3 answer `invalid_grant`. A new consent of the owner is needed (section 2) | L6 (`move_is_not_a_delete`, the pairing rule of plan 4.5), the fake Google's `events.move` in L0 |
| iCloud (Q8–Q12) | **open**: no Apple account that is not Pilot A's; the script's list of DAV test accounts is empty | L6 for DAV, the fake DAV's `MOVE` in L0, whether the marker (C1) survives a move at iCloud |
| Generic CalDAV (Q8–Q11) | answered **for Radicale 3.9.4 on localhost only** (section 3) | nothing; it is what the conformance target Radicale will show |

No provider was contacted for this report except two token refreshes and nothing else at Google (section 2). Nothing was written to any account.

## 1. Question

How does a move of an event between two calendars of one account show in the provider's changes: which ids and UIDs survive, what each side's delta returns and when, and what a direct read of the old address answers. Phase 4 needs it for safeguard 3 of proposal 12.7, "a move is not a delete".

## 2. Google: prepared, waiting for consent

- Credentials kept from phase 3 (`t13.json`, `k11_script_token.json`, with the OAuth client of K11): both refresh requests answered `400 invalid_grant` on 2026-12-22. No other request was sent, so it is also not confirmed that they belonged to the test account.
- A consent helper is prepared outside the repository (`~/.config/musubi-sync/t2/consent.py`). It uses the existing K11 client, asks only for `calendar.app.created` and `calendar.readonly`, and writes a config only after Google's primary calendar id equals the test account.
- After the consent, the run is `scripts/live/t2_moves.py run google --account <test account> --config <file> --out <new dir> --ui`. Sections Q1–Q7 of this report are written from its output.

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

No assumption of the plan is contradicted by these answers, so `docs/plan/phase4.md` changes only in the status line of package T2.

## 4. Open

- **Google, Q1–Q7:** everything. Waits for the owner's consent on the test account.
- **iCloud, Q8–Q12:** everything, including whether `MOVE` is accepted at all, whether iCloud rewrites the body or the name on a move, and what Calendar.app sends. Waits for an Apple account that is not Pilot A's, whose hash is then added to the script's list in a reviewed commit.
- Until both are answered, L6 is not accepted (plan chapter 2, entry condition 5) and the pairing rule of plan 4.5 stays **(not verified)** for Google and iCloud.
