#!/usr/bin/env python3
"""Live test T2: how a move between calendars shows in each provider's changes.

Plan: docs/plan/phase4.md, chapter 8 (questions Q1-Q12). The owner starts it; nothing else does:
no CI job, no test and no agent runs this file. It talks to the provider directly, never to a
musubi-syncd node.

Accounts: dedicated TEST accounts only (docs/research/phase0/providers.md, "Plány živých testů").
Never the accounts of Pilot A. Before the first request the script prints the account and waits
for its name to be typed.

What it writes: only two calendars it creates itself, named `musubi-t2-<run>-a` and `-b`, and
events inside them. Events have no organizer and no attendees, and Google calls carry
`sendUpdates=none`, so no provider sends mail. What it created is recorded in `state.json` before
the next request and removed at the end; `cleanup` removes it after a broken run.

Input: one JSON file, mode 0600, never arguments or the environment:
  {"google": {"account": "<address>", "client_id": "...", "client_secret": "...",
              "refresh_token": "..."},
   "dav":    {"account": "<address>", "url": "https://caldav.icloud.com/",
              "username": "...", "password": "<app password>"}}
Google scopes: `calendar.app.created` (writes only to calendars this client created) and
`calendar.readonly` (the leftover scan in `calendarList`).

Output directory (created 0700): one JSON file per request and answer, `state.json`, and
`summary.json` with the observations per question. Tokens and passwords are never written; the
account names and the DAV principal id are replaced. Check the files again before any of them
becomes a fixture in the repository.

Usage:
  t2_moves.py run google|dav --config FILE --out DIR [--ui]
  t2_moves.py cleanup google|dav --config FILE --out DIR
`--ui` adds the steps where the owner moves an event by hand in the provider's own client.
Standard library only. At most one request per second; `429` and `503` wait for `Retry-After`.
"""

import argparse
import base64
import datetime
import json
import os
import secrets
import stat
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from typing import Any, Callable

PREFIX = "musubi-t2-"
GOOGLE_API = "https://www.googleapis.com/calendar/v3"
GOOGLE_TOKEN = "https://oauth2.googleapis.com/token"
PACE = 1.0  # seconds between request starts
MAX_WAIT = 120  # longest Retry-After the run accepts, seconds
READS = 10  # reads spent waiting for a change to show in a listing
D = "{DAV:}"
C = "{urn:ietf:params:xml:ns:caldav}"


class Abort(Exception):
    """The run cannot go on; cleanup still happens."""


class Answer:
    def __init__(self, status: int, headers: dict[str, str], body: bytes):
        self.status, self.headers, self.body = status, headers, body

    def json(self) -> Any:
        return json.loads(self.body) if self.body else None

    def xml(self) -> ET.Element:
        return ET.fromstring(self.body)


class Run:
    """Paced, recorded HTTP and the state of what this run created."""

    def __init__(self, out: str, secret_values: list[str], names: dict[str, str]):
        self.out = out
        self.secrets = [s for s in secret_values if s]
        self.names = {k: v for k, v in names.items() if k}
        self.last = 0.0
        self.count = len([f for f in os.listdir(out) if f[:4].isdigit()])
        self.state = self.load("state.json") or {"run": secrets.token_hex(4), "created": []}
        # `cleanup` after a broken run adds to that run's observations.
        self.summary: dict[str, Any] = self.load("summary.json") or {}

    def load(self, name: str) -> Any:
        path = os.path.join(self.out, name)
        if not os.path.exists(path):
            return None
        with open(path) as f:
            return json.load(f)

    def save(self, name: str, value: Any) -> None:
        path = os.path.join(self.out, name)
        with open(path + ".tmp", "w") as f:
            json.dump(value, f, indent=1, ensure_ascii=False)
            f.flush()
            os.fsync(f.fileno())
        os.replace(path + ".tmp", path)

    def created(self, ref: str) -> None:
        if ref not in self.state["created"]:
            self.state["created"].append(ref)
            self.save("state.json", self.state)

    def removed(self, ref: str) -> None:
        self.state["created"].remove(ref)
        self.save("state.json", self.state)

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
        return text

    def call(self, label: str, method: str, url: str, headers: dict[str, str], body: bytes | None,
             auth: str) -> Answer:
        """One request, repeated only on 429/503 as `Retry-After` says. Every attempt is recorded."""
        for attempt in range(4):
            time.sleep(max(0.0, self.last + PACE - time.monotonic()))
            self.last = time.monotonic()
            req = urllib.request.Request(url, data=body, method=method,
                                         headers={**headers, "Authorization": auth})
            try:
                with urllib.request.urlopen(req, timeout=60) as r:
                    ans = Answer(r.status, dict(r.headers.items()), r.read())
            except urllib.error.HTTPError as e:
                ans = Answer(e.code, dict(e.headers.items()), e.read())
            self.count += 1
            self.save(f"{self.count:04d}-{label}.json", {
                "label": label, "attempt": attempt, "at": datetime.datetime.now(datetime.UTC).isoformat(),
                "elapsed_ms": round((time.monotonic() - self.last) * 1000),
                "request": {"method": method, "url": self.clean(url),
                            "headers": {k: self.clean(v) for k, v in headers.items()},
                            "body": self.clean(body.decode()) if body else None},
                "status": ans.status,
                "headers": {k: self.clean(v) for k, v in ans.headers.items()},
                "body": self.clean(ans.body.decode("utf-8", "replace")),
            })
            if ans.status not in (429, 503):
                return ans
            wait = ans.headers.get("Retry-After", "")
            self.summary.setdefault("throttled", []).append(
                {"label": label, "status": ans.status, "retry_after": wait})
            if not wait.isdigit() or int(wait) > MAX_WAIT:
                raise Abort(f"{label}: {ans.status} with Retry-After {wait!r}")
            time.sleep(int(wait))
        raise Abort(f"{label}: still throttled after 4 attempts")

    def watch(self, read: Callable[[int], Any], seen: Callable[[Any], bool]) -> dict[str, Any]:
        """Reads until `seen`, at most READS times; how many reads it took is the observation."""
        value = None
        for n in range(1, READS + 1):
            value = read(n)
            if seen(value):
                return {"seen_after_reads": n, "value": value}
        return {"seen_after_reads": None, "value": value}


def need(ans: Answer, *ok: int) -> Answer:
    if ans.status not in ok:
        raise Abort(f"unexpected status {ans.status}: {ans.body[:300]!r}")
    return ans


def when(day: int, hour: int) -> datetime.datetime:
    base = datetime.datetime.now(datetime.UTC).replace(minute=0, second=0, microsecond=0)
    return (base + datetime.timedelta(days=30 + day)).replace(hour=hour)


def ask_ui(args: argparse.Namespace, text: str) -> bool:
    if not args.ui:
        return False
    print(f"\nBY HAND: {text}\nPress Enter when it is done, or type `skip`.")
    return sys.stdin.readline().strip() != "skip"


# --- Google ---------------------------------------------------------------------------------


class Google:
    def __init__(self, run: Run, cfg: dict[str, str]):
        self.run, self.api = run, cfg.get("api_base", GOOGLE_API)
        form = urllib.parse.urlencode({
            "grant_type": "refresh_token", "client_id": cfg["client_id"],
            "client_secret": cfg["client_secret"], "refresh_token": cfg["refresh_token"]}).encode()
        req = urllib.request.Request(cfg.get("token_uri", GOOGLE_TOKEN), data=form, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                token = json.load(r)["access_token"]
        except urllib.error.HTTPError as e:
            raise Abort(f"token refresh failed: {e.code} {e.read()[:200]!r}") from e
        run.secrets.append(token)
        self.auth = "Bearer " + token

    def call(self, label: str, method: str, path: str, query: dict[str, str] | None = None,
             body: Any = None, headers: dict[str, str] | None = None) -> Answer:
        url = self.api + path + ("?" + urllib.parse.urlencode(query) if query else "")
        h = dict(headers or {})
        data = None
        if body is not None:
            data, h["Content-Type"] = json.dumps(body).encode(), "application/json"
        return self.run.call(label, method, url, h, data, self.auth)

    def events(self, cal: str) -> str:
        return f"/calendars/{urllib.parse.quote(cal, safe='')}/events"

    def sync(self, label: str, cal: str, token: str | None) -> tuple[list[dict[str, Any]], str]:
        """One full pass of `events.list` (all pages); the items and the next sync token."""
        items: list[dict[str, Any]] = []
        query = {"maxResults": "250"} | ({"syncToken": token} if token else {})
        while True:
            page = need(self.call(label, "GET", self.events(cal), query), 200).json()
            items += page.get("items", [])
            if "nextPageToken" not in page:
                return items, page["nextSyncToken"]
            query["pageToken"] = page["nextPageToken"]

    def delta(self, label: str, cal: str, tokens: dict[str, str], wanted: str) -> dict[str, Any]:
        """Incremental reads of `cal` until an item with id `wanted` shows; keeps the newest token.
        The value is every item the reads returned, in order."""
        rows: list[dict[str, Any]] = []

        def read(n: int) -> list[dict[str, Any]]:
            items, tokens[cal] = self.sync(f"{label}-{n}", cal, tokens[cal])
            rows.extend({"read": n, **{k: i.get(k) for k in (
                "id", "status", "iCalUID", "etag", "updated", "sequence", "recurringEventId",
                "extendedProperties")}} for i in items)
            return rows
        return self.run.watch(read, lambda items: any(i["id"] == wanted for i in items))

    def event(self, label: str, cal: str, eid: str) -> dict[str, Any]:
        ans = self.call(label, "GET", f"{self.events(cal)}/{eid}")
        body = ans.json() if ans.status == 200 else {}
        return {"http": ans.status, **{k: body.get(k) for k in ("id", "status", "iCalUID", "etag",
                                                               "extendedProperties")}}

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

    def calendar(self, side: str) -> str:
        name = f"{PREFIX}{self.run.state['run']}-{side}"
        cal = need(self.call(f"calendar-{side}", "POST", "/calendars", body={"summary": name}), 200)
        cid: str = cal.json()["id"]
        self.run.created(cid)
        return cid


def google_run(run: Run, cfg: dict[str, str], args: argparse.Namespace) -> None:
    g = Google(run, cfg)
    tag = run.state["run"]
    a, b = g.calendar("a"), g.calendar("b")
    tokens = {a: g.sync("initial-a", a, None)[1], b: g.sync("initial-b", b, None)[1]}
    single, series, twin = f"musubit2{tag}0", f"musubit2{tag}1", f"musubit2{tag}2"
    g.insert("insert-single", a, single, f"{PREFIX}single", 0, {})
    g.insert("insert-series", a, series, f"{PREFIX}series", 1, {"recurrence": ["RRULE:FREQ=DAILY;COUNT=5"]})
    g.insert("insert-twin", a, twin, f"{PREFIX}twin", 2, {})
    inst = need(g.call("instances", "GET", f"{g.events(a)}/{series}/instances"), 200).json()["items"]
    exception = inst[1]["id"]
    need(g.call("patch-instance", "PATCH", f"{g.events(a)}/{exception}", {"sendUpdates": "none"},
                {"summary": f"{PREFIX}exception"}), 200)
    before = g.event("get-single-before", a, single)
    g.delta("settle-a", a, tokens, exception)

    # Q1-Q3: a single event moved by the API.
    ans = g.move("move-single", a, b, single)
    run.note("Q1 google move answer", {"http": ans.status, "before": before,
             "after": {k: (ans.json() or {}).get(k) for k in ("id", "iCalUID", "etag", "status",
                                                             "extendedProperties")}})
    need(ans, 200)
    run.note("Q2 google source delta after move", g.delta("delta-a-single", a, tokens, single))
    run.note("Q2 google target delta after move", g.delta("delta-b-single", b, tokens, single))
    run.note("Q3 google get by id after move", {"source": g.event("get-single-a", a, single),
                                                 "target": g.event("get-single-b", b, single)})

    # Q4: a series with one exception.
    ans = g.move("move-series", a, b, series)
    run.note("Q4 google series move answer", {"http": ans.status})
    if ans.status == 200:
        run.note("Q4 google source delta after series move", g.delta("delta-a-series", a, tokens, series))
        run.note("Q4 google target delta after series move", g.delta("delta-b-series", b, tokens, series))
        run.note("Q4 google exception after series move", {"source": g.event("get-exc-a", a, exception),
                                                            "target": g.event("get-exc-b", b, exception)})
        ans = g.move("move-instance", b, a, exception)
        run.note("Q4 google move of one instance", {"http": ans.status, "body": ans.json()})

    # Q5: back to the calendar that holds the cancelled entry with the same id.
    ans = g.move("move-single-back", b, a, single)
    run.note("Q5 google move back answer", {"http": ans.status})
    if ans.status == 200:
        run.note("Q5 google first calendar delta after move back", g.delta("delta-a-back", a, tokens, single))
        run.note("Q5 google second calendar delta after move back", g.delta("delta-b-back", b, tokens, single))

    # Q6: not a move, but looks like one: delete in A, import with the same iCalUID into B.
    uid = need(g.call("get-twin", "GET", f"{g.events(a)}/{twin}"), 200).json()["iCalUID"]
    need(g.call("delete-twin", "DELETE", f"{g.events(a)}/{twin}", {"sendUpdates": "none"}), 204)
    zone = "Europe/Prague"
    ans = g.call("import-twin", "POST", f"{g.events(b)}/import", body={
        "iCalUID": uid, "summary": f"{PREFIX}twin",
        "start": {"dateTime": when(2, 9).strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone},
        "end": {"dateTime": when(2, 10).strftime("%Y-%m-%dT%H:%M:%S"), "timeZone": zone}})
    imported = ans.json() or {}
    run.note("Q6 google delete then import", {"http": ans.status, "old_id": twin, "new_id": imported.get("id"),
                                              "same_ical_uid": imported.get("iCalUID") == uid})
    run.note("Q6 google source delta", g.delta("delta-a-twin", a, tokens, twin))
    if ans.status == 200:
        run.note("Q6 google target delta", g.delta("delta-b-twin", b, tokens, imported["id"]))

    # Q7: the same move made in Google Calendar's own interface.
    by_hand = f"musubit2{tag}3"
    g.insert("insert-ui", a, by_hand, f"{PREFIX}ui", 3, {})
    g.delta("settle-a-ui", a, tokens, by_hand)
    if ask_ui(args, f"in Google Calendar, move the event `{PREFIX}ui` from calendar "
                    f"`{PREFIX}{tag}-a` to `{PREFIX}{tag}-b`."):
        run.note("Q7 google source delta after a move by hand", g.delta("delta-a-ui", a, tokens, by_hand))
        run.note("Q7 google target delta after a move by hand", g.delta("delta-b-ui", b, tokens, by_hand))
        run.note("Q7 google get by id after a move by hand", {"source": g.event("get-ui-a", a, by_hand),
                                                               "target": g.event("get-ui-b", b, by_hand)})


def google_cleanup(run: Run, cfg: dict[str, str]) -> None:
    g = Google(run, cfg)
    for cal in list(run.state["created"]):
        path = f"/calendars/{urllib.parse.quote(cal, safe='')}"
        got = g.call("cleanup-get", "GET", path)
        if got.status == 200 and not got.json().get("summary", "").startswith(PREFIX):
            raise Abort(f"state names calendar {cal} which is not ours; nothing deleted")
        if got.status == 200:
            need(g.call("cleanup-delete", "DELETE", path), 204, 404)
        # T13: the delete shows in `get` only after a while.
        gone = run.watch(lambda n: g.call(f"cleanup-check-{n}", "GET", path).status, lambda s: s == 404)
        if gone["seen_after_reads"] is None:
            raise Abort(f"calendar {cal} still answers {gone['value']} after its delete")
        run.removed(cal)
    # A calendar whose create answer was lost is not in the state: look for it by name.
    ours = f"{PREFIX}{run.state['run']}-"

    def scan(n: int) -> list[str]:
        listed = need(g.call(f"cleanup-scan-{n}", "GET", "/users/me/calendarList", {"maxResults": "250"}), 200)
        return [c["id"] for c in listed.json().get("items", []) if c.get("summary", "").startswith(ours)]
    left = run.watch(scan, lambda ids: not ids)
    run.note("cleanup google", {"left": left["value"]})
    if left["seen_after_reads"] is None:
        raise Abort(f"calendars of this run are still listed: {left['value']}")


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
        self.run, self.root = run, cfg["url"]
        # iCloud answers from `pNN-caldav.icloud.com`: hosts beside the configured one, under the
        # same parent domain, are the same site. A parent of one label (`com`) is never a site.
        self.host = urllib.parse.urlsplit(self.root).hostname or ""
        parent = self.host.split(".", 1)[-1]
        self.site = parent if parent.count(".") >= 1 and not self.host.replace(".", "").isdigit() else None
        basic = base64.b64encode(f"{cfg['username']}:{cfg['password']}".encode()).decode()
        run.secrets.append(basic)
        self.auth = "Basic " + basic

    def call(self, label: str, method: str, url: str, headers: dict[str, str] | None = None,
             body: bytes | None = None) -> Answer:
        # The password goes only to the configured site over TLS, whatever a server's answer names.
        parts = urllib.parse.urlsplit(url)
        host = parts.hostname or ""
        local = host in ("127.0.0.1", "localhost")
        same = host == self.host or (self.site is not None and host.endswith("." + self.site))
        if not same or (parts.scheme != "https" and not local):
            raise Abort(f"{label}: refusing to send credentials to {parts.scheme}://{host}")
        return self.run.call(label, method, url, dict(headers or {}), body, self.auth)

    def prop(self, label: str, url: str, prop: str) -> str:
        body = f'<propfind xmlns="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><prop>{prop}</prop></propfind>'
        ans = need(self.call(label, "PROPFIND", url, {"Depth": "0", "Content-Type": "application/xml"},
                             body.encode()), 207)
        tag = (C if prop.startswith("<c:") else D) + prop.strip("</>").split(":")[-1]
        href = ans.xml().find(f".//{tag}/{D}href")
        if href is None or not href.text:
            raise Abort(f"{label}: no {prop} in the answer")
        return urllib.parse.urljoin(url, href.text)

    def home(self) -> str:
        principal = self.prop("principal", self.root, "<current-user-principal/>")
        home = self.prop("home", principal, "<c:calendar-home-set/>")
        segments = [s for s in urllib.parse.urlsplit(home).path.split("/") if s]
        if segments:
            self.run.names[segments[0]] = "DSID"
        return home if home.endswith("/") else home + "/"

    def collection(self, home: str, side: str) -> str:
        name = f"{PREFIX}{self.run.state['run']}-{side}"
        url = f"{home}{name}/"
        self.run.created(url)  # the address is ours to choose, so it is recorded before the request
        body = (f'<c:mkcalendar xmlns="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><set><prop>'
                f'<displayname>{name}</displayname><c:supported-calendar-component-set>'
                f'<c:comp name="VEVENT"/></c:supported-calendar-component-set></prop></set></c:mkcalendar>')
        need(self.call(f"mkcalendar-{side}", "MKCALENDAR", url, {"Content-Type": "application/xml"},
                       body.encode()), 201)
        return url

    def sync(self, label: str, col: str, tokens: dict[str, str]) -> list[dict[str, Any]]:
        body = (f'<sync-collection xmlns="DAV:"><sync-token>{tokens.get(col, "")}</sync-token>'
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

    def delta(self, label: str, col: str, tokens: dict[str, str], name: str) -> dict[str, Any]:
        """Reads of the collection's changes until `name` shows; every row the reads returned."""
        rows: list[dict[str, Any]] = []

        def read(n: int) -> list[dict[str, Any]]:
            rows.extend({"read": n, **r} for r in self.sync(f"{label}-{n}", col, tokens))
            return rows
        return self.run.watch(read, lambda seen: any(r["href"].endswith("/" + name) for r in seen))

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


def dav_run(run: Run, cfg: dict[str, str], args: argparse.Namespace) -> None:
    d = Dav(run, cfg)
    tag = run.state["run"]
    home = d.home()
    a, b = d.collection(home, "a"), d.collection(home, "b")
    tokens: dict[str, str] = {}
    d.sync("initial-a", a, tokens)
    d.sync("initial-b", b, tokens)
    single, series, twin, by_hand = (f"{PREFIX}{tag}-{n}.ics" for n in ("single", "series", "twin", "ui"))
    d.put("put-single", a + single, ics(f"{tag}-single", f"{PREFIX}single", 0, tag, False))
    d.put("put-series", a + series, ics(f"{tag}-series", f"{PREFIX}series", 1, tag, True))
    d.put("put-twin", a + twin, ics(f"{tag}-twin", f"{PREFIX}twin", 2, tag, False))
    d.put("put-ui", a + by_hand, ics(f"{tag}-ui", f"{PREFIX}ui", 3, tag, False))
    before = d.get("get-single-before", a + single)
    d.delta("settle-a", a, tokens, by_hand)

    # Q8-Q9: WebDAV MOVE of a single event, same resource name.
    ans = d.move("move-single", a + single, b + single)
    run.note("Q8 dav move answer", {"http": ans.status, "etag": ans.headers.get("ETag"),
                                    "location": ans.headers.get("Location"), "before": before})
    if ans.status in (201, 204):
        run.note("Q9 dav source delta after move", d.delta("delta-a-single", a, tokens, single))
        run.note("Q9 dav target delta after move", d.delta("delta-b-single", b, tokens, single))
        run.note("Q9 dav get after move", {"source": d.get("get-single-a", a + single),
                                           "target": d.get("get-single-b", b + single)})
        # Q10: back again under another name.
        renamed = f"{PREFIX}{tag}-renamed.ics"
        ans = d.move("move-single-back", b + single, a + renamed)
        run.note("Q10 dav move back under a new name", {"http": ans.status})
        if ans.status in (201, 204):
            run.note("Q10 dav first calendar delta", d.delta("delta-a-back", a, tokens, renamed))
            run.note("Q10 dav second calendar delta", d.delta("delta-b-back", b, tokens, single))
            run.note("Q10 dav get after move back", d.get("get-renamed", a + renamed))

    # Q8: a series with one exception in one resource.
    ans = d.move("move-series", a + series, b + series)
    run.note("Q8 dav series move answer", {"http": ans.status})
    if ans.status in (201, 204):
        run.note("Q9 dav source delta after series move", d.delta("delta-a-series", a, tokens, series))
        run.note("Q9 dav target delta after series move", d.delta("delta-b-series", b, tokens, series))
        run.note("Q9 dav series after move", d.get("get-series-b", b + series))

    # Q11: not a move, but looks like one: DELETE in A, PUT with the same UID in B.
    need(d.call("delete-twin", "DELETE", a + twin), 200, 204)
    other = f"{PREFIX}{tag}-twin2.ics"
    d.put("put-twin-b", b + other, ics(f"{tag}-twin", f"{PREFIX}twin", 2, tag, False))
    run.note("Q11 dav source delta after delete", d.delta("delta-a-twin", a, tokens, twin))
    run.note("Q11 dav target delta after put", d.delta("delta-b-twin", b, tokens, other))

    # Q12: the same move made in the provider's own client.
    if ask_ui(args, f"in the provider's calendar client, move the event `{PREFIX}ui` from calendar "
                    f"`{PREFIX}{tag}-a` to `{PREFIX}{tag}-b`."):
        rows_a: list[dict[str, Any]] = []
        rows_b: list[dict[str, Any]] = []

        def read(n: int) -> list[list[dict[str, Any]]]:
            rows_a.extend(d.sync(f"delta-a-ui-{n}", a, tokens))
            rows_b.extend(d.sync(f"delta-b-ui-{n}", b, tokens))
            return [rows_a, rows_b]
        run.note("Q12 dav both deltas after a move by hand", run.watch(read, lambda both: all(both)))
        for n, row in enumerate(r for r in rows_b if "404" not in r["status"]):
            run.note(f"Q12 dav target resource {n} after a move by hand",
                     d.get("get-ui-b", urllib.parse.urljoin(b, row["href"])))


def dav_cleanup(run: Run, cfg: dict[str, str]) -> None:
    d = Dav(run, cfg)
    for url in list(run.state["created"]):
        name = url.rstrip("/").rsplit("/", 1)[-1]
        if not name.startswith(PREFIX):
            raise Abort(f"state names {name} which is not ours; nothing deleted")
        need(d.call("cleanup-delete", "DELETE", url), 200, 204, 404)
        check = d.call("cleanup-check", "PROPFIND", url, {"Depth": "0"})
        if check.status != 404:
            raise Abort(f"collection {name} still answers {check.status} after its delete")
        run.removed(url)
    run.note("cleanup dav", {"left": run.state["created"]})


# --- entry ----------------------------------------------------------------------------------


def main() -> int:
    p = argparse.ArgumentParser(description="Live test T2 (docs/plan/phase4.md, chapter 8).")
    p.add_argument("command", choices=["run", "cleanup"])
    p.add_argument("provider", choices=["google", "dav"])
    p.add_argument("--config", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--ui", action="store_true")
    args = p.parse_args()

    mode = os.stat(args.config).st_mode
    if stat.S_IMODE(mode) & 0o077:
        print(f"{args.config} is readable by others (mode {stat.S_IMODE(mode):o}); it must be 0600")
        return 2
    with open(args.config) as f:
        cfg = json.load(f)[args.provider]
    os.makedirs(args.out, mode=0o700, exist_ok=True)
    secret_values = [cfg.get(k, "") for k in ("client_secret", "refresh_token", "password")]
    names = {cfg["account"]: "owner@example.com", cfg.get("username", ""): "owner@example.com"}
    run = Run(args.out, secret_values, names)
    if args.command == "run" and run.state["created"]:
        print(f"{args.out} holds an unfinished run; run `cleanup` first or use a new directory")
        return 2

    print(f"T2 {args.command} for {args.provider}, account {cfg['account']}.\n"
          "This must be a dedicated TEST account, never an account of Pilot A.\n"
          "Type the account name to go on:")
    if sys.stdin.readline().strip() != cfg["account"]:
        print("not confirmed; nothing was sent")
        return 2

    work, clean = (google_run, google_cleanup) if args.provider == "google" else (dav_run, dav_cleanup)
    failed = None
    if args.command == "run":
        try:
            work(run, cfg, args)
        except Exception as e:  # the run stops here; what it created is still removed below
            failed = f"{type(e).__name__}: {e}"
            run.note("run failed", failed)
    try:
        clean(run, cfg)
    except Exception as e:
        run.note("cleanup failed", f"{type(e).__name__}: {e}")
        print(f"CLEANUP FAILED. Left at the provider: {run.state['created']}. "
              f"Fix the cause and run `cleanup` with the same --out.")
        return 1
    print(f"{run.count} requests; results in {args.out}/summary.json")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
