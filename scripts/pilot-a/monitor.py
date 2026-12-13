#!/usr/bin/env python3
"""Pilot A monitoring (A5), run hourly on the pilot host by `musubi-pilot-monitor.timer`.

Captures the tenant's stats and the accounts' states, checks the disk use of the volume and the
pilot's systemd units, appends the record to `/var/lib/musubi-pilot/monitor/<UTC day>.jsonl`
and checks in to the Rustrak cron monitor `pilot-a-monitor`: `ok`, or `error` with any problem.
An `error` check-in opens a Rustrak issue; a run that dies before its check-in is a missed
check-in, which opens one too. Nothing is retried. Standard library only (the host's python3).
Inputs (root-only, `docs/ops/pilot-a.md` sections 2, 8 and 12): `config.json` (`sentry.dsn`),
`admin.h`, `tenant.h`, `monitor.json` (`{"tenant": id, "accounts": [id, ...]}`).
"""

import datetime
import json
import shutil
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

API = "http://127.0.0.1:18080"
ETC = "/etc/musubi-pilot-a"
OUT = "/var/lib/musubi-pilot/monitor"
VOLUME = "musubi-pilot-data"
# The plan stops the pilot above 80 % (shortcuts.md, `jobs.rs:126`); the filesystem is shared
# with the host's other applications.
DISK_MAX = 0.80
MONITOR = "pilot-a-monitor"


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


def run(args: list[str]) -> str:
    return subprocess.run(args, check=True, capture_output=True, text=True).stdout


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
    now = datetime.datetime.now(datetime.timezone.utc)
    rec: dict[str, Any] = {"at": now.isoformat(timespec="seconds")}
    problems: list[str] = []
    try:
        node(rec, problems)
    except (OSError, ValueError, KeyError) as e:  # the node unreachable is itself the finding
        problems.append(f"node: {type(e).__name__}")
    mount = run(["docker", "volume", "inspect", VOLUME, "--format", "{{.Mountpoint}}"]).strip()
    du = shutil.disk_usage(mount)
    rec["disk_used"] = round(du.used / du.total, 4)
    if rec["disk_used"] > DISK_MAX:
        problems.append("disk")
    failed = run(["systemctl", "list-units", "--failed", "--plain", "--no-legend", "musubi-pilot*"])
    rec["failed_units"] = [u for u in failed.split() if u.endswith((".service", ".timer"))]
    if rec["failed_units"]:
        problems.append("failed units")
    rec["problems"] = problems
    with open(f"{OUT}/{now:%Y-%m-%d}.jsonl", "a") as f:
        f.write(json.dumps(rec) + "\n")
    check_in("error" if problems else "ok")
    print(json.dumps({"problems": problems, "disk_used": rec["disk_used"]}))
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
