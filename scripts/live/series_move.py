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

and, for a daily series without exceptions, what a write of one unchanged occurrence does:

  E1  is the etag of an unchanged occurrence its own or that of the series?
  E2  `events.patch` of it with its etag: accepted? What becomes of the etags of the series and of
      the other occurrences, and what does the next read by sync token list?
  E3  the same for another occurrence with its etag from before E2, and for a delete of a third
  E4  a change of the series with its etag from before E2: accepted?

Every case has its own series in the one calendar the run creates. The account check, the journal,
the pace, the redaction, the configuration file and the cleanup are those of `t2_moves.py`; read
its description first. The owner starts it; no CI job, test or agent does.
A run takes about four minutes after the consent. `summary.json` in DIR is the result: it holds the
test events, etags and times, and no name or address of the account.

Usage:
  series_move.py run google --account NAME --config FILE --out DIR
  series_move.py cleanup google --account NAME --config FILE --out DIR
"""

import argparse
import datetime
import functools
import sys
import zoneinfo
from typing import Any, Callable

from t2_moves import PREFIX, Abort, Answer, Google, Run, main, need, when

ZONE = "Europe/Prague"
ROUNDS = 3  # reads after each change, so that a late change of an instance is seen
NONE = {"sendUpdates": "none"}
FIVE = "COUNT=5"


def times(start: datetime.datetime, zone: str = ZONE) -> dict[str, Any]:
    end = start + datetime.timedelta(minutes=30)
    return {k: {"dateTime": t.strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone}
            for k, t in (("start", start), ("end", end))}


def shown(event: dict[str, Any]) -> dict[str, Any]:
    keys = ("id", "status", "summary", "originalStartTime", "start", "end", "sequence", "updated", "etag")
    return {k: event.get(k) for k in keys}


def read(g: Google, label: str, cal: str, eid: str) -> dict[str, Any]:
    ans = need(g.call(label, "GET", f"{g.events(cal)}/{eid}"), 200, 404, 410)
    return {"http": ans.status, **(shown(ans.json()) if ans.status == 200 else {})}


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
    return sorted((shown(i) for i in items), key=lambda i: (str(i["originalStartTime"]), i["id"]))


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
    def listed(n: int) -> dict[str, Any]:
        return {"instances": instances(g, f"{label}-after-{n}", cal, eid)}
    rounds = run.rounds(listed, lambda _: False, ROUNDS)["rounds"]
    by_id = {i: read(g, f"{label}-old-id", cal, i) for i in ids}
    return {"before": held, "rounds": rounds, "exceptions_by_old_id": by_id}


def unchanged(run: Run, g: Google, cal: str, eid: str) -> None:
    """E1 to E4. The etags of a round are read together, the series first."""
    path = g.events(cal)
    tokens: dict[str, str] = {}

    def etags(label: str) -> dict[str, Any]:
        return {"series": read(g, f"{label}-series", cal, eid)["etag"],
                "occurrences": {i["id"]: i["etag"] for i in instances(g, label, cal, eid)}}

    def answer(ans: Answer) -> dict[str, Any]:
        return {"http": ans.status, "etag": ans.json().get("etag") if ans.status == 200 else None}

    g.insert("etag-insert", cal, eid, f"{PREFIX}etag", 0, {
        **times(when(0, 9)), "recurrence": ["RRULE:FREQ=DAILY;COUNT=5"]})
    before = etags("etag-before")
    first, second, third = list(before["occurrences"])[:3]
    own = read(g, "etag-first", cal, first)["etag"]
    run.note("E1 etags before", {**before, "first_by_id": own, "own_etag": own != before["series"]})
    g.sync("etag-sync-before", cal, tokens)

    title = {"summary": f"{PREFIX}changed"}
    ans = g.call("etag-patch", "PATCH", f"{path}/{first}", NONE, title, own)
    rounds = run.rounds(lambda n: etags(f"etag-after-{n}"), lambda _: False, ROUNDS)["rounds"]
    last = rounds[-1]
    run.note("E2 one occurrence changed", {
        "answer": answer(ans), "series_etag_changed": last["series"] != before["series"],
        "other_etags_changed": last["occurrences"].get(second) != before["occurrences"][second],
        "rounds": rounds, "listed_by_sync": g.sync("etag-sync-after", cal, tokens)})

    old = before["occurrences"]
    ans = g.call("etag-patch-old", "PATCH", f"{path}/{second}", NONE, title, old[second])
    gone = g.call("etag-delete-old", "DELETE", f"{path}/{third}", NONE, match=old[third])
    run.note("E3 others by their etag from before", {
        "patch": answer(ans), "delete": {"http": gone.status}, "after": etags("etag-others")})

    ans = g.call("etag-series-old", "PATCH", f"{path}/{eid}", NONE, {"description": "changed"}, before["series"])
    run.note("E4 the series by its etag from before", {"answer": answer(ans), "after": etags("etag-end")})


CHANGES: dict[str, tuple[str, str, dict[str, Any]]] = {
    "hour": ("M1 an hour later", FIVE, times(when(0, 10))),
    "day": ("M3 a day later", FIVE, times(when(1, 9))),
    "rule": ("M4 every other week", FIVE, weekly("INTERVAL=2;COUNT=5")),
    "zone": ("M5 another zone", FIVE, times(when(0, 9), "America/New_York")),
    "fewer": ("M6 the rule ends sooner", FIVE, weekly("COUNT=4")),
    "more": ("M7 the rule ends later", FIVE, weekly("COUNT=8")),
    "until": ("M8 the same end as a date", FIVE, weekly(until(9))),
    "left": ("M9 an hour later, the end as it was", until(9), times(when(0, 10))),
    "along": ("M10 an hour later, the end too", until(9), {**times(when(0, 10)), **weekly(until(10))}),
}


def changed(run: Run, g: Google, cal: str, eid: str, name: str) -> None:
    """One series with its exceptions, changed as `CHANGES` says; for M1 the exceptions again (M2)."""
    question, end, change = CHANGES[name]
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


def google_run(run: Run, g: Google, _: argparse.Namespace) -> None:
    """Every step has its own series, so one that fails leaves the others their answer."""
    cal, tag = g.calendar(run.state["names"][0]), run.state["run"]
    steps: list[tuple[str, Callable[[], None]]] = [
        ("E1-E4 one unchanged occurrence", lambda: unchanged(run, g, cal, f"musubit2{tag}e"))]
    for n, (name, (question, _end, _change)) in enumerate(CHANGES.items()):
        steps.append((question, functools.partial(changed, run, g, cal, f"musubit2{tag}{n}", name)))
    failed = []
    for n, (title, step) in enumerate(steps, 1):
        print(f"step {n} of {len(steps)}: {title}", flush=True)
        try:
            step()
        except Abort as e:
            run.note(f"{title}: failed", str(e))
            failed.append(title)
    if failed:
        raise Abort(f"without an answer: {failed}")


if __name__ == "__main__":
    sys.exit(main("What Google does with the exceptions of a series that moves.", {"google": google_run}))
