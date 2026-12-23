#!/usr/bin/env python3
"""Live test T2: how a move between calendars shows in each provider's changes.

Plan: docs/plan/phase4.md, chapter 8 (questions Q1-Q12). The owner starts it; nothing else does:
no CI job, no test and no agent runs this file. It talks to the provider directly, never to a
musubi-syncd node.

Which account: `--account` must be on the list `TEST_ACCOUNTS` below (kept as SHA-256 of the
lower-case name, so the repository does not publish addresses), and before anything is written
the provider is asked whose the credentials are; the answer must be the same account. An empty,
unlisted or other account is refused. To allow a new test account, add its hash in a reviewed
commit: `printf %s name@example.com | sha256sum`. Accounts of Pilot A never go on the list.

What it writes: only two calendars it creates itself, named `musubi-t2-<run>-a` and `-b`, and
events inside them. Events have no organizer and no attendees, and Google calls carry
`sendUpdates=none`, so no provider sends mail.

Cleanup: `state.json` (the journal) holds the provider, the account, the run id and the two
calendar names before the first request. The end of a run, an interrupted run (Ctrl-C included)
and the `cleanup` command all delete by that journal: what it names and what the provider lists
under exactly those names. Cleanup reports success only after the provider has answered, for
each calendar by its own id or address, that it is gone; what it cannot prove is reported as
unresolved and the run does not end clean. The journal is written exactly as it is, never
redacted. A journal of another provider or account is refused.

Input: one JSON file, mode 0600, never arguments or the environment:
  {"google": {"client_id": "...", "client_secret": "...", "refresh_token": "..."},
   "dav":    {"url": "https://caldav.icloud.com/", "username": "...", "password": "<app password>"}}
Google scopes: `calendar.app.created` (writes only to calendars this client created) and
`calendar.readonly` (whose the token is, and the leftover scan). Google refuses `events.move`
under these (docs/research/phase4/live-t2.md); the run records that and goes on. Q1-Q5 need
`calendar.events` as well; the script still writes only into the calendars in its journal.

Output directory (must not exist or be empty; created 0700): one JSON file per request and
answer, `state.json`, and `summary.json` with the observations per question. Tokens, passwords,
account names and the DAV principal id are replaced before a file is written, and only the
answer headers on `HEADERS` are kept. Check the files again before any becomes a fixture.

Usage:
  t2_moves.py run google|dav --account NAME --config FILE --out DIR [--ui]
  t2_moves.py cleanup google|dav --account NAME --config FILE --out DIR
`--ui` adds the steps where the owner moves an event by hand in the provider's own client while
the script reads both calendars. Standard library only. At most one request per second; `429`
and `503` wait for `Retry-After`. Redirects are not followed.
"""

import argparse
import base64
import datetime
import hashlib
import json
import os
import re
import secrets
import stat
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from typing import Any, Callable
from xml.sax.saxutils import escape

# SHA-256 of the lower-case account name. Nothing else may be written to.
TEST_ACCOUNTS: dict[str, set[str]] = {
    "google": {"8413a4a49d3c47f3491e49387d6da1a74ab57a93e19e5e51637f9a4342101f9a"},
    "dav": set(),
}
PREFIX = "musubi-t2-"
GOOGLE_API = "https://www.googleapis.com/calendar/v3"
GOOGLE_TOKEN = "https://oauth2.googleapis.com/token"
PACE = 1.0  # seconds between request starts
MAX_WAIT = 120  # longest Retry-After the run accepts, seconds
READS = 10  # rounds spent waiting for a change to show
UI_READS = 90  # rounds spent watching while the owner moves an event by hand
GONE_READS = 90  # rounds spent waiting for a deleted calendar to stop answering (live: 30 to 45 s)
HEADERS = {"etag", "location", "content-type", "content-length", "retry-after", "dav", "date",
           "last-modified"}
D = "{DAV:}"
C = "{urn:ietf:params:xml:ns:caldav}"


class Abort(Exception):
    """The run cannot go on; cleanup still happens."""


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect would carry the credentials to a host nobody checked: it is an answer, not a hop."""

    def redirect_request(self, *_: Any, **__: Any) -> None:
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def digest(name: str) -> str:
    return hashlib.sha256(name.strip().lower().encode()).hexdigest()


def now() -> str:
    return datetime.datetime.now(datetime.UTC).isoformat(timespec="milliseconds")


class Answer:
    def __init__(self, status: int, headers: dict[str, str], body: bytes):
        self.status, self.headers, self.body = status, headers, body

    def json(self) -> Any:
        return json.loads(self.body) if self.body else None

    def xml(self) -> ET.Element:
        return ET.fromstring(self.body)


class Run:
    """Paced, recorded HTTP and the journal of what this run may have created."""

    def __init__(self, out: str, secret_values: list[str], names: dict[str, str]):
        self.out = out
        self.secrets = [s for s in secret_values if s]
        self.names: dict[str, str] = {}
        self.segments: set[str] = set()
        for real, shown in names.items():
            self.hide(real, shown)
        self.last = 0.0
        self.count = len([f for f in os.listdir(out) if f[:4].isdigit()])
        self.held: list[tuple[str, dict[str, Any]]] | None = None
        self.state: dict[str, Any] = self.load("state.json") or {}
        # `cleanup` after a broken run adds to that run's observations.
        self.summary: dict[str, Any] = self.load("summary.json") or {}

    def hide(self, real: str, shown: str) -> None:
        if real:
            self.names[real] = shown
            self.names[urllib.parse.quote(real, safe="")] = shown

    def load(self, name: str) -> Any:
        path = os.path.join(self.out, name)
        if not os.path.exists(path):
            return None
        with open(path) as f:
            return json.load(f)

    def save(self, name: str, value: Any, exact: bool = False) -> None:
        """Writes `value` durably, with every secret and account name replaced unless `exact`."""
        path = os.path.join(self.out, name)
        text = json.dumps(value, indent=1, ensure_ascii=False)
        with open(path + ".tmp", "w") as f:
            f.write(text if exact else self.clean(text))
            f.flush()
            os.fsync(f.fileno())
        os.replace(path + ".tmp", path)

    def journal(self, **change: Any) -> None:
        """The journal is what cleanup acts on, so it is written exactly: a replaced name in it
        would make cleanup look for something else. It holds no secret and no address."""
        self.state.update(change)
        self.save("state.json", self.state, exact=True)

    def note(self, question: str, value: Any) -> None:
        value = json.loads(self.clean(json.dumps(value, ensure_ascii=False)))
        self.summary[question] = value
        self.save("summary.json", self.summary)
        print(f"  {question}: {json.dumps(value, ensure_ascii=False)[:300]}")

    def clean(self, text: str) -> str:
        for s in self.secrets:
            text = text.replace(s, "REDACTED")
        for real, shown in self.names.items():
            text = text.replace(real, shown)
        for segment in self.segments:  # a principal id may be one letter: only as a whole path segment
            text = re.sub(rf"(?<=/){re.escape(segment)}(?=/)", "DSID", text)
        return text

    def release(self) -> None:
        """Writes the records held back until the names in them were known."""
        held, self.held = self.held or [], None
        for name, record in held:
            self.save(name, record)

    def call(self, label: str, method: str, url: str, headers: dict[str, str], body: bytes | None,
             auth: str) -> Answer:
        """One request, repeated only on 429/503 as `Retry-After` says. Every attempt is recorded."""
        for attempt in range(4):
            time.sleep(max(0.0, self.last + PACE - time.monotonic()))
            self.last = time.monotonic()
            req = urllib.request.Request(url, data=body, method=method,
                                         headers={**headers, "Authorization": auth})
            try:
                with OPENER.open(req, timeout=60) as r:
                    ans = Answer(r.status, dict(r.headers.items()), r.read())
            except urllib.error.HTTPError as e:
                ans = Answer(e.code, dict(e.headers.items()), e.read())
            self.count += 1
            record = (f"{self.count:04d}-{label}.json", {
                "label": label, "attempt": attempt, "at": now(),
                "elapsed_ms": round((time.monotonic() - self.last) * 1000),
                "request": {"method": method, "url": url, "headers": headers,
                            "body": body.decode() if body else None},
                "status": ans.status,
                "headers": {k: v for k, v in ans.headers.items() if k.lower() in HEADERS},
                "body": ans.body.decode("utf-8", "replace"),
            })
            if self.held is None:
                self.save(*record)
            else:
                self.held.append(record)
            if 300 <= ans.status < 400:
                raise Abort(f"{label}: redirect ({ans.status}) is not followed; configure the final address")
            if ans.status not in (429, 503):
                return ans
            wait = ans.headers.get("Retry-After", "")
            self.summary.setdefault("throttled", []).append(
                {"label": label, "status": ans.status, "retry_after": wait})
            if not wait.isdigit() or int(wait) > MAX_WAIT:
                raise Abort(f"{label}: {ans.status} with Retry-After {wait!r}")
            time.sleep(int(wait))
        raise Abort(f"{label}: still throttled after 4 attempts")

    def rounds(self, read: Callable[[int], dict[str, Any]], seen: Callable[[list[dict[str, Any]]], bool],
               limit: int = READS) -> dict[str, Any]:
        """Repeats `read` until `seen` holds over all rounds so far, at most `limit` times. Each
        round carries its time, so the order in which the sides changed can be read off."""
        done: list[dict[str, Any]] = []
        for n in range(1, limit + 1):
            done.append({"round": n, "at": now(), **read(n)})
            if seen(done):
                return {"seen_after_rounds": n, "rounds": done}
        return {"seen_after_rounds": None, "rounds": done}


def need(ans: Answer, *ok: int) -> Answer:
    if ans.status not in ok:
        raise Abort(f"unexpected status {ans.status}: {ans.body[:300]!r}")
    return ans


def when(day: int, hour: int) -> datetime.datetime:
    base = datetime.datetime.now(datetime.UTC).replace(minute=0, second=0, microsecond=0)
    return (base + datetime.timedelta(days=30 + day)).replace(hour=hour)


def by_hand(args: argparse.Namespace, text: str) -> bool:
    if args.ui:
        print(f"\nBY HAND, NOW: {text}\nThe script reads both calendars until it sees the move "
              f"(at most {UI_READS} rounds).")
    return bool(args.ui)


def any_row(rounds: list[dict[str, Any]], side: str, test: Callable[[dict[str, Any]], bool]) -> bool:
    return any(test(row) for r in rounds for row in r[side])


# --- Google ---------------------------------------------------------------------------------


class Google:
    def __init__(self, run: Run, cfg: dict[str, str]):
        self.run, self.api = run, cfg.get("api_base", GOOGLE_API)
        form = urllib.parse.urlencode({
            "grant_type": "refresh_token", "client_id": cfg["client_id"],
            "client_secret": cfg["client_secret"], "refresh_token": cfg["refresh_token"]}).encode()
        req = urllib.request.Request(cfg.get("token_uri", GOOGLE_TOKEN), data=form, method="POST")
        try:
            with OPENER.open(req, timeout=60) as r:
                token = json.load(r)["access_token"]
        except urllib.error.HTTPError as e:
            raise Abort(f"token refresh failed: {e.code} {e.read()[:200]!r}") from e
        run.secrets.append(token)
        self.auth = "Bearer " + token

    def identity(self) -> str:
        """The account the token belongs to: the id of its primary calendar."""
        return str(need(self.call("identity", "GET", "/users/me/calendarList/primary"), 200).json()["id"])

    def call(self, label: str, method: str, path: str, query: dict[str, str] | None = None,
             body: Any = None) -> Answer:
        # Whatever the token's scope allows, a write goes only into a calendar this run created
        # (its id is in the journal), or creates one of the run's two calendars: by its
        # journalled name, and only while the journal has no id for that name.
        ids: dict[str, str | None] = self.run.state["ids"]
        ours = [f"/calendars/{urllib.parse.quote(c, safe='')}" for c in ids.values() if c]
        inside = any(path == o or path.startswith(o + "/") for o in ours)
        name = body.get("summary") if isinstance(body, dict) else None
        creates = (method, path) == ("POST", "/calendars") and name in ids and ids[name] is None
        target = (query or {}).get("destination")
        if method != "GET" and not (inside or creates) or (target and target not in ids.values()):
            raise Abort(f"{label}: refusing to write outside this run's calendars")
        url = self.api + path + ("?" + urllib.parse.urlencode(query) if query else "")
        headers, data = {}, None
        if body is not None:
            data, headers = json.dumps(body).encode(), {"Content-Type": "application/json"}
        return self.run.call(label, method, url, headers, data, self.auth)

    def events(self, cal: str) -> str:
        return f"/calendars/{urllib.parse.quote(cal, safe='')}/events"

    def sync(self, label: str, cal: str, tokens: dict[str, str]) -> list[dict[str, Any]]:
        """One pass of `events.list` (all pages) from the calendar's sync token; keeps the new one."""
        items: list[dict[str, Any]] = []
        lost: list[dict[str, Any]] = []
        query = {"maxResults": "250"} | ({"syncToken": tokens[cal]} if cal in tokens else {})
        while True:
            ans = need(self.call(label, "GET", self.events(cal), query), 200, 410)
            if ans.status == 410 and "syncToken" not in query:
                raise Abort(f"{label}: 410 on a read without a sync token")
            if ans.status == 410:
                # The token was invalidated (live, 2026-12-22: seconds after a move by hand). What a
                # client then gets is a full read; deleted entries are asked for so they show.
                lost = [{"id": None, "full_sync_required": True}]
                query = {"maxResults": "250", "showDeleted": "true"}
                continue
            page = ans.json()
            items += page.get("items", [])
            if "nextPageToken" not in page:
                tokens[cal] = page["nextSyncToken"]
                return lost + [{k: i.get(k) for k in ("id", "status", "iCalUID", "etag", "updated", "sequence",
                                                      "recurringEventId", "extendedProperties")} for i in items]
            query["pageToken"] = page["nextPageToken"]

    def event(self, label: str, cal: str, eid: str) -> dict[str, Any]:
        ans = self.call(label, "GET", f"{self.events(cal)}/{eid}")
        body = ans.json() if ans.status == 200 else {}
        return {"http": ans.status, **{k: body.get(k) for k in ("id", "status", "iCalUID", "etag",
                                                               "extendedProperties")}}

    def watch(self, label: str, a: str, b: str, tokens: dict[str, str], eid: str,
              limit: int = READS) -> dict[str, Any]:
        """Each round: the changes of both calendars and `get` by id in both, until both sides
        list `eid`. So the answer of `get` at the moment the tombstone shows is on record."""
        def read(n: int) -> dict[str, Any]:
            return {"a": self.sync(f"{label}-a-{n}", a, tokens), "b": self.sync(f"{label}-b-{n}", b, tokens),
                    "get_a": self.event(f"{label}-get-a-{n}", a, eid),
                    "get_b": self.event(f"{label}-get-b-{n}", b, eid)}
        return self.run.rounds(read, lambda rs: all(any_row(rs, s, lambda i: i["id"] == eid) for s in "ab"),
                               limit)

    def insert(self, label: str, cal: str, eid: str, title: str, day: int, extra: dict[str, Any]) -> None:
        zone = "Europe/Prague"
        body = {"id": eid, "summary": title,
                "start": {"dateTime": when(day, 9).strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone},
                "end": {"dateTime": when(day, 10).strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone},
                "extendedProperties": {"private": {"musubi.t2": eid}}, **extra}
        need(self.call(label, "POST", self.events(cal), {"sendUpdates": "none"}, body), 200)

    def move(self, label: str, src: str, dst: str, eid: str) -> Answer:
        return self.call(label, "POST", f"{self.events(src)}/{eid}/move",
                         {"destination": dst, "sendUpdates": "none"})

    def calendar(self, name: str) -> str:
        # `None` in the journal: the create was sent and its id is not known (yet).
        self.run.journal(ids=self.run.state["ids"] | {name: None})
        cal = self.call("calendar", "POST", "/calendars", body={"summary": name})
        if 400 <= cal.status < 500:  # a definite refusal: nothing was created under this name
            self.run.journal(ids={k: v for k, v in self.run.state["ids"].items() if k != name})
        cid: str = need(cal, 200).json()["id"]
        self.run.journal(ids=self.run.state["ids"] | {name: cid})
        return cid

    def listed(self, label: str) -> dict[str, str]:
        """Name and id of the calendars the account lists under exactly this run's names."""
        found: dict[str, str] = {}
        query = {"maxResults": "250"}
        while True:
            page = need(self.call(label, "GET", "/users/me/calendarList", query), 200).json()
            found |= {c["summary"]: c["id"] for c in page.get("items", [])
                      if c.get("summary") in self.run.state["names"]}
            if "nextPageToken" not in page:
                return found
            query["pageToken"] = page["nextPageToken"]


def google_run(run: Run, g: Google, args: argparse.Namespace) -> None:
    tag = run.state["run"]
    a, b = (g.calendar(name) for name in run.state["names"])
    tokens: dict[str, str] = {}
    g.sync("initial-a", a, tokens)
    g.sync("initial-b", b, tokens)
    single, series, twin, ui = (f"musubit2{tag}{n}" for n in range(4))
    g.insert("insert-single", a, single, f"{PREFIX}single", 0, {})
    g.insert("insert-series", a, series, f"{PREFIX}series", 1, {"recurrence": ["RRULE:FREQ=DAILY;COUNT=5"]})
    g.insert("insert-twin", a, twin, f"{PREFIX}twin", 2, {})
    g.insert("insert-ui", a, ui, f"{PREFIX}ui", 3, {})
    inst = need(g.call("instances", "GET", f"{g.events(a)}/{series}/instances"), 200).json()["items"]
    exception = inst[1]["id"]
    need(g.call("patch-instance", "PATCH", f"{g.events(a)}/{exception}", {"sendUpdates": "none"},
                {"summary": f"{PREFIX}exception"}), 200)
    before = g.event("get-single-before", a, single)
    g.sync("settle-a", a, tokens)

    # Q1-Q3: a single event moved by the API.
    ans = g.move("move-single", a, b, single)
    run.note("Q1 google move answer", {"http": ans.status, "before": before,
             "after": {k: (ans.json() or {}).get(k) for k in ("id", "iCalUID", "etag", "status",
                                                             "extendedProperties")}})
    moved = ans.status == 200  # live, 2026-12-22: 403 under `calendar.app.created` alone
    if moved:
        run.note("Q2 Q3 google both calendars and get by id after move", g.watch("moved", a, b, tokens, single))

    # Q4: a series with one exception.
    ans = g.move("move-series", a, b, series)
    run.note("Q4 google series move answer", {"http": ans.status})
    if ans.status == 200:
        run.note("Q4 google both calendars after series move", g.watch("series", a, b, tokens, series))
        run.note("Q4 google exception after series move", {"source": g.event("get-exc-a", a, exception),
                                                            "target": g.event("get-exc-b", b, exception)})
        ans = g.move("move-instance", b, a, exception)
        run.note("Q4 google move of one instance", {"http": ans.status, "body": ans.json()})

    # Q5: back to the calendar that holds the cancelled entry with the same id.
    ans = g.move("move-single-back", b, a, single) if moved else ans
    run.note("Q5 google move back answer", {"http": ans.status if moved else "not asked: the first move was refused"})
    if moved and ans.status == 200:
        run.note("Q5 google both calendars after move back", g.watch("back", a, b, tokens, single))

    # Q6: not a move, but looks like one: delete in A, import with the same iCalUID into B.
    uid = need(g.call("get-twin", "GET", f"{g.events(a)}/{twin}"), 200).json()["iCalUID"]
    need(g.call("delete-twin", "DELETE", f"{g.events(a)}/{twin}", {"sendUpdates": "none"}), 204)
    # Is a deleted event told from a moved one by a direct read? (A moved one is a stub.)
    gone = g.call("get-twin-deleted", "GET", f"{g.events(a)}/{twin}")
    run.note("Q6 google get of the deleted event", {"http": gone.status, "fields": sorted(gone.json() or {})})
    zone = "Europe/Prague"
    ans = g.call("import-twin", "POST", f"{g.events(b)}/import", body={
        "iCalUID": uid, "summary": f"{PREFIX}twin",
        "start": {"dateTime": when(2, 9).strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone},
        "end": {"dateTime": when(2, 10).strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone}})
    imported = ans.json() or {}
    run.note("Q6 google delete then import", {"http": ans.status, "old_id": twin, "new_id": imported.get("id"),
                                              "same_ical_uid": imported.get("iCalUID") == uid})
    run.note("Q6 google both calendars after delete and import", run.rounds(
        lambda n: {"a": g.sync(f"twin-a-{n}", a, tokens), "b": g.sync(f"twin-b-{n}", b, tokens)},
        lambda rs: any_row(rs, "a", lambda i: i["id"] == twin)
        and (ans.status != 200 or any_row(rs, "b", lambda i: i["id"] == imported["id"]))))

    # Q7: the same move made in Google Calendar's own interface, read while it happens.
    if by_hand(args, f"in Google Calendar, move the event `{PREFIX}ui` from calendar "
                     f"`{run.state['names'][0]}` to `{run.state['names'][1]}`."):
        run.note("Q7 google both calendars during a move by hand", g.watch("ui", a, b, tokens, ui, UI_READS))


def google_cleanup(run: Run, g: Google) -> None:
    """Deletes every calendar this run may have created and proves each gone by its id.

    A create whose answer was lost left a name without an id in the journal. The account's list
    can show such a calendar late, so the list is read for all READS rounds before the name is
    given up as unresolved; it is never taken as proof that nothing exists. A known id counts as
    gone only when `get` by that id answers 404, within GONE_READS rounds (T13: a deleted
    calendar still answers for a while). Anything else is reported as unresolved."""
    ids: dict[str, str | None] = dict(run.state["ids"])
    unknown = [name for name, cid in ids.items() if cid is None]

    def scan(n: int) -> dict[str, Any]:
        found = g.listed(f"cleanup-scan-{n}")
        for name, cid in found.items():
            if ids.get(name) is None:
                ids[name] = cid
                run.journal(ids=dict(ids))
        return {"found": found}
    if unknown:
        # A list without the calendar is no proof: read on until it shows, or the rounds end.
        run.rounds(scan, lambda rs: all(cid is not None for cid in ids.values()))
    else:
        scan(0)
    unresolved = [f"{name}: created without a known id and never listed" for name, cid in ids.items()
                  if cid is None]
    for name, cid in ids.items():
        if cid is None:
            continue
        path = f"/calendars/{urllib.parse.quote(cid, safe='')}"
        got = need(g.call("cleanup-get", "GET", path), 200, 404)
        if got.status == 200:
            if got.json().get("summary") != name:
                raise Abort(f"calendar {cid} does not carry the name {name}; nothing more deleted")
            # Deleted once is enough: a deleted calendar still answers `get` for a while, and a
            # second delete in that time is answered 400 (live, 2026-12-22).
            if cid not in run.state.get("deleted", []):
                need(g.call("cleanup-delete", "DELETE", path), 204, 404)
                run.journal(deleted=run.state.get("deleted", []) + [cid])
        gone = run.rounds(lambda n: {"http": need(g.call(f"cleanup-check-{n}", "GET", path), 200, 404).status},
                          lambda rs: bool(rs[-1]["http"] == 404), GONE_READS)
        if gone["seen_after_rounds"] is None:
            unresolved.append(f"{name}: {cid} still answers after its delete")
    run.note("cleanup google", {"calendars": ids, "unresolved": unresolved})
    if unresolved:
        raise Abort(f"unresolved: {unresolved}")


# --- CalDAV ---------------------------------------------------------------------------------


def ics(uid: str, title: str, day: int, marker: str, series: bool) -> bytes:
    stamp = datetime.datetime.now(datetime.UTC).strftime("%Y%m%dT%H%M%SZ")

    def vevent(start: datetime.datetime, name: str, extra: list[str]) -> list[str]:
        return ["BEGIN:VEVENT", f"UID:{uid}", f"DTSTAMP:{stamp}", f"DTSTART:{start:%Y%m%dT%H%M%SZ}",
                f"DTEND:{start + datetime.timedelta(hours=1):%Y%m%dT%H%M%SZ}", f"SUMMARY:{name}",
                f"X-MUSUBI-T2:{marker}", *extra, "END:VEVENT"]
    lines = ["BEGIN:VCALENDAR", "VERSION:2.0", "PRODID:-//musubi-sync//t2//EN"]
    lines += vevent(when(day, 9), title, ["RRULE:FREQ=DAILY;COUNT=5"] if series else [])
    if series:
        second = when(day + 1, 9)
        lines += vevent(second, f"{PREFIX}exception", [f"RECURRENCE-ID:{second:%Y%m%dT%H%M%SZ}"])
    return ("\r\n".join(lines + ["END:VCALENDAR"]) + "\r\n").encode()


class Dav:
    def __init__(self, run: Run, cfg: dict[str, str]):
        self.run, self.root, self.username = run, cfg["url"], cfg["username"]
        self.host = urllib.parse.urlsplit(self.root).hostname or ""
        basic = base64.b64encode(f"{cfg['username']}:{cfg['password']}".encode()).decode()
        run.secrets.append(basic)
        self.auth = "Basic " + basic
        self.home = ""

    def call(self, label: str, method: str, url: str, headers: dict[str, str] | None = None,
             body: bytes | None = None) -> Answer:
        # The password goes only to the configured host over TLS, whatever a server's answer
        # names. iCloud alone answers from sibling hosts (`pNN-caldav.icloud.com`).
        parts = urllib.parse.urlsplit(url)
        host = parts.hostname or ""
        same = host == self.host or (self.host.endswith(".icloud.com") and host.endswith(".icloud.com"))
        if not same or (parts.scheme != "https" and host not in ("127.0.0.1", "localhost")):
            raise Abort(f"{label}: refusing to send credentials to {parts.scheme}://{host}")
        # A write goes only to one of the run's two collections or to something inside it,
        # wherever the address came from (a server's answer may name any path).
        if method not in ("GET", "PROPFIND", "REPORT"):
            for address in [url] + [v for k, v in (headers or {}).items() if k.lower() == "destination"]:
                if not self.inside(address):
                    raise Abort(f"{label}: refusing to write outside this run's collections")
        return self.run.call(label, method, url, dict(headers or {}), body, self.auth)

    def inside(self, address: str) -> bool:
        """`address` is one of the run's collections or lies in one, with no way out of it."""
        parts = urllib.parse.urlsplit(address)
        path = urllib.parse.unquote(parts.path)
        if not self.home or (parts.hostname or "") != (urllib.parse.urlsplit(self.home).hostname or ""):
            return False
        if any(seg in ("..", ".") for seg in path.split("/")) or "\\" in path:
            return False
        home = urllib.parse.unquote(urllib.parse.urlsplit(self.home).path)
        return any(path.startswith(f"{home}{name}/") for name in self.run.state["names"])

    def prop(self, label: str, url: str, prop: str) -> str:
        body = f'<propfind xmlns="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><prop>{prop}</prop></propfind>'
        ans = need(self.call(label, "PROPFIND", url, {"Depth": "0", "Content-Type": "application/xml"},
                             body.encode()), 207)
        tag = (C if prop.startswith("<c:") else D) + prop.strip("</>").split(":")[-1]
        href = ans.xml().find(f".//{tag}/{D}href")
        if href is None or not href.text:
            raise Abort(f"{label}: no {prop} in the answer")
        return urllib.parse.urljoin(url, href.text)

    def identity(self) -> str:
        """The account the server accepted: the user name, once the server has shown that user's
        principal and calendar home. The two answers are written after the principal id in them
        is known, so it is replaced in them too."""
        self.run.held = []
        try:
            principal = self.prop("principal", self.root, "<current-user-principal/>")
            home = self.prop("home", principal, "<c:calendar-home-set/>")
            for url in (principal, home):
                for segment in urllib.parse.urlsplit(url).path.split("/"):
                    if segment and segment not in ("calendars", "principal", "principals", "users", "dav"):
                        self.run.segments.add(segment)
        finally:
            self.run.release()
        self.home = home if home.endswith("/") else home + "/"
        return self.username

    def members(self, label: str, url: str) -> list[str] | None:
        """Addresses directly inside `url`; `None` when `url` does not exist."""
        ans = need(self.call(label, "PROPFIND", url, {"Depth": "1", "Content-Type": "application/xml"},
                             b'<propfind xmlns="DAV:"><prop><resourcetype/></prop></propfind>'), 207, 404)
        if ans.status == 404:
            return None
        hrefs = [urllib.parse.urljoin(url, h.text or "") for h in ans.xml().findall(f"{D}response/{D}href")]
        return [h for h in hrefs if h.rstrip("/") != url.rstrip("/")]

    def collection(self, name: str) -> str:
        url = f"{self.home}{name}/"
        body = (f'<c:mkcalendar xmlns="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><set><prop>'
                f'<displayname>{name}</displayname><c:supported-calendar-component-set>'
                f'<c:comp name="VEVENT"/></c:supported-calendar-component-set></prop></set></c:mkcalendar>')
        need(self.call("mkcalendar", "MKCALENDAR", url, {"Content-Type": "application/xml"}, body.encode()), 201)
        return url

    def sync(self, label: str, col: str, tokens: dict[str, str]) -> list[dict[str, Any]]:
        body = (f'<sync-collection xmlns="DAV:"><sync-token>{escape(tokens.get(col, ""))}</sync-token>'
                f'<sync-level>1</sync-level><prop><getetag/></prop></sync-collection>')
        ans = need(self.call(label, "REPORT", col, {"Depth": "0", "Content-Type": "application/xml"},
                             body.encode()), 207)
        root = ans.xml()
        token = root.find(f"{D}sync-token")
        if token is None or not token.text:
            raise Abort(f"{label}: no sync-token in the answer")
        tokens[col] = token.text
        out = []
        for r in root.findall(f"{D}response"):
            status = r.findtext(f"{D}status") or r.findtext(f"{D}propstat/{D}status") or ""
            out.append({"href": r.findtext(f"{D}href") or "", "status": status,
                        "etag": r.findtext(f"{D}propstat/{D}prop/{D}getetag")})
        return out

    def put(self, label: str, url: str, body: bytes) -> Answer:
        return need(self.call(label, "PUT", url, {"Content-Type": "text/calendar; charset=utf-8"}, body),
                    201, 204)

    def get(self, label: str, url: str) -> dict[str, Any]:
        ans = self.call(label, "GET", url)
        text = ans.body.decode("utf-8", "replace") if ans.status == 200 else ""
        lines = text.replace("\r\n ", "").splitlines()
        return {"http": ans.status, "etag": ans.headers.get("ETag"),
                "uids": sorted({ln[4:] for ln in lines if ln.startswith("UID:")}),
                "marker": sorted({ln for ln in lines if ln.startswith("X-MUSUBI-T2")}),
                "vevents": text.count("BEGIN:VEVENT")}

    def move(self, label: str, src: str, dst: str) -> Answer:
        return self.call(label, "MOVE", src, {"Destination": dst, "Overwrite": "F"})

    def watch(self, label: str, a: str, b: str, tokens: dict[str, str], gets: dict[str, str],
              seen: Callable[[list[dict[str, Any]]], bool], limit: int = READS) -> dict[str, Any]:
        """Each round: the changes of both collections and a `GET` of each address in `gets`."""
        def read(n: int) -> dict[str, Any]:
            return {"a": self.sync(f"{label}-a-{n}", a, tokens), "b": self.sync(f"{label}-b-{n}", b, tokens),
                    **{k: self.get(f"{label}-{k}-{n}", url) for k, url in gets.items()}}
        return self.run.rounds(read, seen, limit)


def ends(name: str) -> Callable[[dict[str, Any]], bool]:
    return lambda row: bool(row["href"].endswith("/" + name))


def dav_run(run: Run, d: Dav, args: argparse.Namespace) -> None:
    tag = run.state["run"]
    a, b = (d.collection(name) for name in run.state["names"])
    tokens: dict[str, str] = {}
    d.sync("initial-a", a, tokens)
    d.sync("initial-b", b, tokens)
    single, series, twin, ui = (f"{PREFIX}{tag}-{n}.ics" for n in ("single", "series", "twin", "ui"))
    d.put("put-single", a + single, ics(f"{tag}-single", f"{PREFIX}single", 0, tag, False))
    d.put("put-series", a + series, ics(f"{tag}-series", f"{PREFIX}series", 1, tag, True))
    d.put("put-twin", a + twin, ics(f"{tag}-twin", f"{PREFIX}twin", 2, tag, False))
    d.put("put-ui", a + ui, ics(f"{tag}-ui", f"{PREFIX}ui", 3, tag, False))
    before = d.get("get-single-before", a + single)
    d.sync("settle-a", a, tokens)

    # Q8-Q9: WebDAV MOVE of a single event, same resource name.
    ans = d.move("move-single", a + single, b + single)
    run.note("Q8 dav move answer", {"http": ans.status, "etag": ans.headers.get("ETag"),
                                    "location": ans.headers.get("Location"), "before": before})
    if ans.status in (201, 204):
        run.note("Q9 dav both collections and both addresses after move", d.watch(
            "moved", a, b, tokens, {"get_a": a + single, "get_b": b + single},
            lambda rs: any_row(rs, "a", ends(single)) and any_row(rs, "b", ends(single))))
        # Q10: back again under another name.
        renamed = f"{PREFIX}{tag}-renamed.ics"
        ans = d.move("move-single-back", b + single, a + renamed)
        run.note("Q10 dav move back under a new name", {"http": ans.status})
        if ans.status in (201, 204):
            run.note("Q10 dav both collections after move back", d.watch(
                "back", a, b, tokens, {"get_a": a + renamed},
                lambda rs: any_row(rs, "a", ends(renamed)) and any_row(rs, "b", ends(single))))

    # Q8: a series with one exception in one resource.
    ans = d.move("move-series", a + series, b + series)
    run.note("Q8 dav series move answer", {"http": ans.status})
    if ans.status in (201, 204):
        run.note("Q9 dav both collections after series move", d.watch(
            "series", a, b, tokens, {"get_b": b + series},
            lambda rs: any_row(rs, "a", ends(series)) and any_row(rs, "b", ends(series))))

    # Q11: not a move, but looks like one: DELETE in A, PUT with the same UID in B.
    need(d.call("delete-twin", "DELETE", a + twin), 200, 204)
    other = f"{PREFIX}{tag}-twin2.ics"
    d.put("put-twin-b", b + other, ics(f"{tag}-twin", f"{PREFIX}twin", 2, tag, False))
    run.note("Q11 dav both collections after delete and put", d.watch(
        "twin", a, b, tokens, {}, lambda rs: any_row(rs, "a", ends(twin)) and any_row(rs, "b", ends(other))))

    # Q12: the same move made in the provider's own client, read while it happens.
    if by_hand(args, f"in the provider's calendar client, move the event `{PREFIX}ui` from calendar "
                     f"`{run.state['names'][0]}` to `{run.state['names'][1]}`."):
        seen = d.watch("ui", a, b, tokens, {"get_a": a + ui},
                       lambda rs: any_row(rs, "a", ends(ui)) and any_row(rs, "b", lambda r: True), UI_READS)
        run.note("Q12 dav both collections during a move by hand", seen)
        arrived = {row["href"] for r in seen["rounds"] for row in r["b"] if "404" not in row["status"]}
        for n, href in enumerate(sorted(arrived)):
            run.note(f"Q12 dav target resource {n} after a move by hand",
                     d.get("get-ui-b", urllib.parse.urljoin(b, href)))


def dav_cleanup(run: Run, d: Dav) -> None:
    """Deletes the journal's two collections, members first (iCloud brings a deleted calendar's
    content back when its address is used again), then reads back that neither is left."""
    urls = [f"{d.home}{name}/" for name in run.state["names"]]
    for url in urls:
        inside = d.members("cleanup-members", url)
        if inside is None:
            continue
        for member in inside:
            if not member.startswith(url):
                raise Abort("a member lies outside its collection; nothing more deleted")
            need(d.call("cleanup-delete-member", "DELETE", member), 200, 204, 404)
        need(d.call("cleanup-delete", "DELETE", url), 200, 204, 404)
    alive = [n for n, url in zip(run.state["names"], urls) if d.members("cleanup-check", url) is not None]
    listed = [m for m in d.members("cleanup-listed", d.home) or []
              if m.rstrip("/").rsplit("/", 1)[-1] in run.state["names"]]
    run.note("cleanup dav", {"alive": alive, "listed": listed})
    if alive or listed:
        raise Abort(f"collections of this run remain: {alive or listed}")


# --- entry ----------------------------------------------------------------------------------


def main(title: str, steps: dict[str, Callable[..., None]]) -> int:
    """Runs `steps`, one function per provider, on a listed test account and cleans up after them."""
    p = argparse.ArgumentParser(description=title)
    p.add_argument("command", choices=["run", "cleanup"])
    p.add_argument("provider", choices=sorted(steps))
    p.add_argument("--account", required=True)
    p.add_argument("--config", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--ui", action="store_true")
    args = p.parse_args()
    account = args.account.strip().lower()

    def refuse(why: str) -> int:
        print(f"refused: {why}")
        return 2

    if not account or digest(account) not in TEST_ACCOUNTS[args.provider]:
        return refuse(f"`{args.account}` is not on the list of {args.provider} test accounts; nothing was sent")
    if stat.S_IMODE(os.stat(args.config).st_mode) & 0o077:
        return refuse(f"{args.config} is readable by others; it must be 0600")
    with open(args.config) as f:
        cfg = json.load(f)[args.provider]
    os.makedirs(args.out, mode=0o700, exist_ok=True)
    if stat.S_IMODE(os.stat(args.out).st_mode) & 0o077:
        return refuse(f"{args.out} is open to others; it must be 0700")
    if args.command == "run" and os.listdir(args.out):
        return refuse(f"{args.out} is not empty; a run needs a new directory (and a new run id)")

    run = Run(args.out, [cfg.get(k, "") for k in ("client_secret", "refresh_token", "password")],
              {account: "owner@example.com", args.account: "owner@example.com",
               cfg.get("username", ""): "owner@example.com"})
    if args.command == "cleanup":
        if not run.state:
            return refuse(f"{args.out} has no state.json: no run started from it, nothing to clean")
        if (run.state["provider"], run.state["account"]) != (args.provider, digest(account)):
            return refuse("state.json belongs to another provider or account; nothing was sent")
    else:
        tag = secrets.token_hex(4)
        run.journal(provider=args.provider, account=digest(account), run=tag,
                    names=[f"{PREFIX}{tag}-a", f"{PREFIX}{tag}-b"], ids={}, verified=False)

    work: Callable[[], None]
    clean: Callable[[], None]
    failed = None
    try:
        if args.provider == "google":
            g = Google(run, cfg)
            who, work, clean = g.identity(), lambda: steps["google"](run, g, args), lambda: google_cleanup(run, g)
        else:
            d = Dav(run, cfg)
            who, work, clean = d.identity(), lambda: steps["dav"](run, d, args), lambda: dav_cleanup(run, d)
        if who.strip().lower() != account:
            run.note("refused", "the credentials belong to another account")
            return refuse("the provider says these credentials belong to another account; nothing was written")
    except Abort as e:
        run.note("refused", str(e))
        return refuse(f"{e}; nothing was written")
    run.journal(verified=True)
    print(f"{args.command} for {args.provider}: account confirmed by the provider, run {run.state['run']}.")

    if args.command == "run":
        try:
            work()
        except BaseException as e:  # Ctrl-C too: the run stops here and what it created is removed below
            failed = f"{type(e).__name__}: {e}"
            run.note("run failed", failed)
    try:
        clean()
    except BaseException as e:
        run.note("cleanup failed", f"{type(e).__name__}: {e}")
        print(f"CLEANUP FAILED: {run.clean(str(e))}\nCalendars {run.state['names']} may remain at the "
              f"provider. Fix the cause and run `cleanup` with the same --out and --account.")
        return 1
    run.journal(cleaned=now())
    print(f"{run.count} requests; nothing of run {run.state['run']} is left at the provider; "
          f"results in {args.out}/summary.json")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main("Live test T2 (docs/plan/phase4.md, chapter 8).", {"google": google_run, "dav": dav_run}))
