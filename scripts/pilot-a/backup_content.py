"""Prints what a complete backup holds, to compare with the restored node.

`python3 backup_content.py <backup directory>`: one line per account with its id, provider and
state, and one per tenant with the same counts as `GET /v1/admin/tenants/{id}/stats`.
"""

import base64
import sqlite3
import sys
from pathlib import Path


def database(path: Path) -> sqlite3.Connection:
    # `immutable`: a finished backup has no writer, and reading must not add files to it.
    return sqlite3.connect(f"{path.resolve().as_uri()}?mode=ro&immutable=1", uri=True)


def public_id(raw: bytes) -> str:
    """An id as the API and the tenant directories write it."""
    return base64.b32hexencode(raw).decode().rstrip("=").lower()


def content(backup: Path) -> list[str]:
    control = database(backup / "control.db")
    lines = [f"account {public_id(i)} of tenant {public_id(t)}: {provider}, {state}"
             for i, t, provider, state in control.execute(
                 "SELECT id, tenant, provider, state FROM accounts ORDER BY tenant, provider, id")]
    for d in sorted((backup / "tenants").iterdir()):
        main = database(d / "main.db")
        entities, items = (
            main.execute(f"SELECT count(*) FROM {t} WHERE tombstone = 0").fetchone()[0]
            for t in ("entities", "items"))
        lines.append(f"tenant {d.name}: {entities} entities, {items} items")
    return lines


if __name__ == "__main__":
    print("\n".join(content(Path(sys.argv[1]))))
