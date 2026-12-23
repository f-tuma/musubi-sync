#!/usr/bin/env python3
"""Pilot A monitoring (A5), run hourly on the pilot host by `musubi-pilot-monitor.timer`.

Captures the tenant's stats and the accounts' states, checks the stats against the plan's
resource bounds (G8), the disk use of the volume, the pilot's systemd units and, where
`monitor.json` says that this pilot has a backup, that the day's backup is in S3 (as recorded by
`backup.sh verify`), appends the record to
`/var/lib/musubi-pilot/monitor/<UTC day>.jsonl` and checks in to the Rustrak cron monitor
`pilot-a-monitor`: `ok`, or `error` with any problem. An `error` check-in opens a Rustrak issue;
a run that dies before its check-in is a missed check-in, which opens one too.
Nothing is retried. Standard library only (the host's python3).
Inputs (root-only, `docs/ops/pilot-a.md` sections 2, 8 and 12): `config.json` (`sentry.dsn`),
`admin.h`, `tenant.h`, `monitor.json` (`{"tenant": id, "accounts": [id, ...], "day1":
"YYYY-MM-DD", "backup": "s3" | "none"}`; `day1` is the pilot's first day, UTC; `backup` has no
default, so a pilot without a backup is one that says so).
"""

from __future__ import annotations  # the host's python3 may predate `X | None`

import datetime
import json
import shutil
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Iterable
from typing import Any

API = "http://127.0.0.1:18080"
ETC = "/etc/musubi-pilot-a"
OUT = "/var/lib/musubi-pilot/monitor"
VOLUME = "musubi-pilot-data"
# The plan stops the pilot above 80 % (shortcuts.md 2.1); the filesystem is shared
# with the host's other applications.
DISK_MAX = 0.80
# The stop thresholds that show pruning fails (shortcuts.md 2.1; gate G8):
# `main_bytes` above twice its value at the end of day 1 while `items` grew less than 20 %,
# or `wal_bytes` above 64 MB.
MAIN_GROWTH = 2
ITEMS_GROWTH = 1.2
WAL_MAX = 64 * 1024 * 1024
MONITOR = "pilot-a-monitor"
BACKUP_VERIFIED = "/var/lib/musubi-pilot/backup-verified"
# `backup.sh verify` ends before 06:00 UTC: from then on the day's backup must be in S3.
BACKUP_DUE = datetime.timedelta(hours=6)


def read(name: str) -> str:
    with open(f"{ETC}/{name}") as f:
        return f.read()


def header(name: str) -> dict[str, str]:
    key, value = read(name).strip().split(": ", 1)
    return {key: value}


def get(path: str, h: dict[str, str]) -> Any:
    req = urllib.request.Request(API + path, headers=h)
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r)


def node(rec: dict[str, Any], problems: list[str]) -> None:
    watch = json.loads(read("monitor.json"))
    stats = get(f"/v1/admin/tenants/{watch['tenant']}/stats", header("admin.h"))
    rec["stats"] = stats
    if stats.get("reset_failures"):
        problems.append("reset_failures")
    states = {}
    for a in watch["accounts"]:
        states[a] = get(f"/v1/accounts/{a}", header("tenant.h"))["state"]
        if states[a] != "active":
            problems.append(f"account {a} {states[a]}")
    rec["accounts"] = states


def baseline(lines: Iterable[str]) -> dict[str, Any] | None:
    """The stats of the last capture that has any among a day's monitor lines: for day 1, the
    state after the initial sync. A capture taken while the node was unreachable has none."""
    stats = None
    for line in lines:
        rec = json.loads(line)
        if not isinstance(rec, dict):
            raise TypeError("a monitor line is not an object")
        stats = rec.get("stats", stats)
    return stats


def wal(stats: dict[str, Any]) -> list[str]:
    """The WAL bound of G8, if `stats` crosses it."""
    if stats["wal_bytes"] > WAL_MAX:
        return [f"wal_bytes {stats['wal_bytes']} above {WAL_MAX}"]
    return []


def grown(stats: dict[str, Any], base: dict[str, Any]) -> list[str]:
    """The growth bound of G8, if `stats` crosses it against day 1's baseline `base`."""
    main = stats["main_bytes"] / base["main_bytes"]
    items = stats["items"] / base["items"]
    if main > MAIN_GROWTH and items < ITEMS_GROWTH:
        return [f"main_bytes {main:.2f} times day 1, items {items:.2f} times"]
    return []


def growth(stats: dict[str, Any], today: datetime.date) -> list[str]:
    """`grown` against the baseline in day 1's monitor file. Only on day 1 itself there is
    nothing to judge yet. A `day1` that is missing or after today, and a day 1 without
    captured stats, are problems of their own: the growth must not go unjudged."""
    raw = json.loads(read("monitor.json")).get("day1")
    if raw is None:
        return ["growth: no day1 in monitor.json"]
    # Dates, not strings: any other spelling that parses names the same day and file.
    day1 = datetime.date.fromisoformat(raw)
    if today < day1:
        return [f"growth: day1 {day1} is after today"]
    if today == day1:
        return []
    try:
        with open(f"{OUT}/{day1}.jsonl") as f:
            base = baseline(f)
    except FileNotFoundError:
        base = None
    if base is None:
        return [f"growth: no stats captured on day 1 ({day1})"]
    return grown(stats, base)


def run(args: list[str]) -> str:
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


def backup(now: datetime.datetime, rec: dict[str, Any], problems: list[str]) -> None:
    """With `"backup": "s3"` in monitor.json the day's backup must be in S3; with `"none"` the
    record says that there is none. A missing or any other setting is a problem of its own: a
    backup must not go unwatched because nobody configured it."""
    try:
        setting = json.loads(read("monitor.json")).get("backup")
    except (OSError, ValueError) as e:
        problems.append(f"backup: {type(e).__name__}")
        return
    if setting == "none":
        rec["backup"] = "none"
        return
    if setting is None:
        problems.append("backup: no backup setting in monitor.json")
        return
    if setting != "s3":
        problems.append(f"backup: unknown setting {setting!r} in monitor.json")
        return
    due = (now - BACKUP_DUE).date()
    try:
        with open(BACKUP_VERIFIED) as f:
            day = datetime.date.fromisoformat(f.read().strip())
    except (OSError, ValueError) as e:  # no backup ever reached S3, or the record is unreadable
        problems.append(f"backup: {type(e).__name__}")
        return
    rec["backup"] = day.isoformat()
    if day < due:
        problems.append(f"backup: none in S3 since {day}")


def check_in(status: str) -> None:
    dsn = urllib.parse.urlsplit(json.loads(read("config.json"))["sentry"]["dsn"])
    if dsn.scheme != "https":
        sys.exit("sentry.dsn is not an https URL")
    project = dsn.path.strip("/")
    query = urllib.parse.urlencode({"status": status, "environment": "pilot-a"})
    url = f"{dsn.scheme}://{dsn.hostname}/api/{project}/cron/{MONITOR}/{dsn.username}/?{query}"
    # Rustrak refuses Python's default User-Agent with 403.
    req = urllib.request.Request(url, headers={"User-Agent": "musubi-pilot-monitor/1"})
    try:
        urllib.request.urlopen(req, timeout=30).read()
    except urllib.error.HTTPError as e:
        # The URL holds the DSN key: report only the status.
        sys.exit(f"check-in refused: HTTP {e.code}")


def main() -> int:
    # Not `datetime.UTC`: the host's python3 may predate it (3.11).
    now = datetime.datetime.now(datetime.timezone.utc)  # noqa: UP017
    rec: dict[str, Any] = {"at": now.isoformat(timespec="seconds")}
    problems: list[str] = []
    try:
        node(rec, problems)
    except (OSError, ValueError, KeyError) as e:  # the node unreachable is itself the finding
        problems.append(f"node: {type(e).__name__}")
    if "stats" in rec:
        # The WAL first, so a baseline that cannot be read does not hide it. An unreadable
        # baseline or stats without a field must not pass as "no growth".
        try:
            problems += wal(rec["stats"])
            problems += growth(rec["stats"], now.date())
        except (OSError, ValueError, KeyError, TypeError, ZeroDivisionError) as e:
            problems.append(f"growth: {type(e).__name__}")
    mount = run(["docker", "volume", "inspect", VOLUME, "--format", "{{.Mountpoint}}"]).strip()
    du = shutil.disk_usage(mount)
    rec["disk_used"] = round(du.used / du.total, 4)
    if rec["disk_used"] > DISK_MAX:
        problems.append("disk")
    failed = run(["systemctl", "list-units", "--failed", "--plain", "--no-legend", "musubi-pilot*"])
    rec["failed_units"] = [u for u in failed.split() if u.endswith((".service", ".timer"))]
    if rec["failed_units"]:
        problems.append("failed units")
    backup(now, rec, problems)
    rec["problems"] = problems
    with open(f"{OUT}/{now:%Y-%m-%d}.jsonl", "a") as f:
        f.write(json.dumps(rec) + "\n")
    check_in("error" if problems else "ok")
    print(json.dumps({"problems": problems, "disk_used": rec["disk_used"]}))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
