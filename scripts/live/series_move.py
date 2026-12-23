#!/usr/bin/env python3
"""Live test: what Google does with the exceptions of a series that moves.

Neither Google's documentation nor an earlier measurement says it, so musubi-syncd refuses to move
a Google series that has a changed occurrence, or to give it another rule (backlog S3b). This run answers, for a weekly series
at 9:00 whose 2nd occurrence is moved to 14:00, 3rd cancelled and 4th renamed:

  M1  the series starts an hour later: is the 2nd still at 14:00, the 3rd cancelled, the 4th renamed?
  M2  the same exceptions written again under the new instances: does each hold?
  M3  the series starts a day later
  M4  the series repeats every other week: which exceptions are left?
  M5  the series is in another time zone
  M6  the rule alone changes and still has every exception: it ends an occurrence sooner
  M7  the same, and it goes on for longer
  M8  the same, and its end is written as a date (`UNTIL`) instead of a number, the days unchanged
  M9  a series that ends at its last 9:00 starts an hour later, its `UNTIL` as it was: is the last
      occurrence lost, as the rule says?
  M10 the same with the `UNTIL` an hour later too, as musubi-syncd writes it: are there five?

Every case has its own series in the one calendar the run creates. The account check, the journal,
the pace, the redaction, the configuration file and the cleanup are those of `t2_moves.py`; read
its description first. The owner starts it; no CI job, test or agent does.

Usage:
  series_move.py run google --account NAME --config FILE --out DIR
  series_move.py cleanup google --account NAME --config FILE --out DIR
"""

import argparse
import datetime
import sys
import zoneinfo
from typing import Any

from t2_moves import PREFIX, Abort, Google, Run, main, need, when

ZONE = "Europe/Prague"
ROUNDS = 3  # reads after each change, so that a late change of an instance is seen
NONE = {"sendUpdates": "none"}


def times(start: datetime.datetime, zone: str = ZONE) -> dict[str, Any]:
    end = start + datetime.timedelta(minutes=30)
    return {k: {"dateTime": t.strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone}
            for k, t in (("start", start), ("end", end))}


def instances(g: Google, label: str, cal: str, eid: str) -> list[dict[str, Any]]:
    """Every occurrence as Google lists it, the cancelled ones too."""
    items: list[dict[str, Any]] = []
    query = {"showDeleted": "true", "maxResults": "250"}
    while True:
        page = need(g.call(label, "GET", f"{g.events(cal)}/{eid}/instances", query), 200).json()
        items += page.get("items", [])
        if "nextPageToken" not in page:
            break
        query["pageToken"] = page["nextPageToken"]
    keys = ("id", "status", "summary", "originalStartTime", "start", "end", "sequence", "updated")
    return sorted(({k: i.get(k) for k in keys} for i in items), key=lambda i: (str(i["originalStartTime"]), i["id"]))


def weekly(end: str) -> dict[str, Any]:
    return {"recurrence": [f"RRULE:FREQ=WEEKLY;{end}"]}


def until(hour: int) -> str:
    """The end of the weekly series at its 5th occurrence, at `hour`."""
    at = when(28, hour).replace(tzinfo=zoneinfo.ZoneInfo(ZONE)).astimezone(datetime.timezone.utc)
    return at.strftime("UNTIL=%Y%m%dT%H%M%SZ")


def series(g: Google, cal: str, name: str, eid: str, end: str) -> list[dict[str, Any]]:
    """The series with its three exceptions; its occurrences, in order."""
    g.insert(f"{name}-insert", cal, eid, f"{PREFIX}{name}", 0, {
        **times(when(0, 9)), **weekly(end)})
    own = exceptional(instances(g, f"{name}-fresh", cal, eid), 9)
    for status in make_exceptions(g, name, cal, own):
        if status not in (200, 204):
            raise Abort(f"{name}: an exception is refused with {status}")
    return instances(g, f"{name}-before", cal, eid)


def exceptional(listed: list[dict[str, Any]], hour: int) -> list[str]:
    """The ids of the 2nd, 3rd and 4th occurrence of a weekly series at `hour`."""
    ids = []
    for week in (1, 2, 3):
        at = when(7 * week, hour).replace(tzinfo=zoneinfo.ZoneInfo(ZONE))
        found = [i["id"] for i in listed
                 if datetime.datetime.fromisoformat(i["originalStartTime"]["dateTime"]) == at]
        if len(found) != 1:
            raise Abort(f"{len(found)} occurrences at {at}")
        ids += found
    return ids


def make_exceptions(g: Google, label: str, cal: str, own: list[str]) -> list[int]:
    """Moves the first of `own` to 14:00, cancels the second and renames the third; the answers."""
    path = g.events(cal)
    return [
        g.call(f"{label}-move-2nd", "PATCH", f"{path}/{own[0]}", NONE, times(when(7, 14))).status,
        g.call(f"{label}-cancel-3rd", "DELETE", f"{path}/{own[1]}", NONE).status,
        g.call(f"{label}-rename-4th", "PATCH", f"{path}/{own[2]}", NONE,
               {"summary": f"{PREFIX}demo"}).status]


def after(run: Run, g: Google, label: str, cal: str, eid: str, held: list[dict[str, Any]],
          ids: list[str]) -> dict[str, Any]:
    """The occurrences after a change, and each of `ids` read by its id from before."""
    def read(n: int) -> dict[str, Any]:
        return {"instances": instances(g, f"{label}-after-{n}", cal, eid)}
    rounds = run.rounds(read, lambda _: False, ROUNDS)["rounds"]
    by_id = {i: g.event(f"{label}-old-id", cal, i) for i in ids}
    return {"before": held, "rounds": rounds, "exceptions_by_old_id": by_id}


def google_run(run: Run, g: Google, _: argparse.Namespace) -> None:
    cal = g.calendar(run.state["names"][0])
    five = "COUNT=5"
    changes: dict[str, tuple[str, str, dict[str, Any]]] = {
        "hour": ("M1 an hour later", five, times(when(0, 10))),
        "day": ("M3 a day later", five, times(when(1, 9))),
        "rule": ("M4 every other week", five, weekly("INTERVAL=2;COUNT=5")),
        "zone": ("M5 another zone", five, times(when(0, 9), "America/New_York")),
        "fewer": ("M6 the rule ends sooner", five, weekly("COUNT=4")),
        "more": ("M7 the rule ends later", five, weekly("COUNT=8")),
        "until": ("M8 the same end as a date", five, weekly(until(9))),
        "left": ("M9 an hour later, the end as it was", until(9), times(when(0, 10))),
        "along": ("M10 an hour later, the end too", until(9), {**times(when(0, 10)), **weekly(until(10))}),
    }
    for n, (name, (question, end, change)) in enumerate(changes.items()):
        eid = f"musubit2{run.state['run']}{n}"
        held = series(g, cal, name, eid, end)
        ans = g.call(f"{name}-change", "PATCH", f"{g.events(cal)}/{eid}", NONE, change)
        run.note(f"{question}: answer", {"http": ans.status})
        need(ans, 200)
        run.note(question, after(run, g, name, cal, eid, held, exceptional(held, 9)))
        if name == "hour":
            now = instances(g, "again-fresh", cal, eid)
            own = exceptional(now, 10)
            run.note("M2 the exceptions again: answers", make_exceptions(g, "again", cal, own))
            run.note("M2 the exceptions again", after(run, g, "again", cal, eid, now, own))


if __name__ == "__main__":
    sys.exit(main("What Google does with the exceptions of a series that moves.", {"google": google_run}))
