"""`backup.sh make` and `backup_content.py` on a finished backup: `python3 -m unittest discover -s scripts/pilot-a`."""

import hashlib
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import backup_content

SCRIPT = Path(__file__).with_name("backup.sh")
TENANT = "01234567-89ab-cdef-0123-456789abcdef"
FILES = {"control.db": b"control", f"tenants/{TENANT}/main.db": b"main",
         f"tenants/{TENANT}/outbox.db": b"outbox"}


class Make(unittest.TestCase):
    """The script with its two directories moved into a temporary one, `docker` answering only
    where a volume is, and `age` as a copy."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for d in ("etc", "state", "bin", "musubi-pilot-backup", "musubi-pilot-offsite"):
            (self.root / d).mkdir()
        (self.root / "etc/backup.env").write_text("APP=app\nRECIPIENT=age1test\nS3=pilot:b\n")
        text = SCRIPT.read_text()
        for path, to in (("/etc/musubi-pilot-a", "etc"), ("/var/lib/musubi-pilot", "state")):
            self.assertIn(path, text)
            text = text.replace(path, str(self.root / to))
        (self.root / "backup.sh").write_text(text)
        for name, body in (("docker", f'[ "$1 $2" = "volume inspect" ] && echo "{self.root}/$3"'),
                           ("age", "exec cat")):
            (self.root / "bin" / name).write_text(f"#!/bin/sh\n{body}\n")
            (self.root / "bin" / name).chmod(0o700)
        self.offsite = self.root / "musubi-pilot-offsite"
        (self.offsite / "2026-01-01.tar.age").write_text("yesterday")

        self.day = datetime.now(timezone.utc).strftime("%Y-%m-%d")
        self.backup = self.root / "musubi-pilot-backup" / self.day
        (self.backup / "tenants" / TENANT).mkdir(parents=True)
        rec = {}
        for name, content in FILES.items():
            (self.backup / name).write_bytes(content)
            rec[name] = {"bytes": len(content), "sha256": hashlib.sha256(content).hexdigest()}
        of = {n: rec[f"tenants/{TENANT}/{n}"] for n in ("main.db", "outbox.db")}
        (self.backup / "backup-complete.json").write_text(json.dumps(
            {"version": 1, "backup_log_head": 7,
             "files": {"control.db": rec["control.db"], "tenants": {TENANT: of}}}))

    def make(self) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["bash", self.root / "backup.sh", "make"], capture_output=True, text=True,
            env={**os.environ, "PATH": f"{self.root}/bin:{os.environ['PATH']}"})

    def test_the_backup_the_node_wrote_replaces_the_last_archive(self):
        r = self.make()
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(os.listdir(self.offsite), [f"{self.day}.tar.age"])

    def refused(self):
        r = self.make()
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("is not what the node wrote", r.stderr)
        self.assertEqual(os.listdir(self.offsite), ["2026-01-01.tar.age"])

    def test_a_file_changed_since_is_refused(self):
        for name in FILES:
            with self.subTest(name):
                (self.backup / name).write_bytes(b"damaged")
                self.refused()
                (self.backup / name).write_bytes(FILES[name])

    def test_a_file_lost_since_is_refused(self):
        (self.backup / f"tenants/{TENANT}/outbox.db").unlink()
        self.refused()

    def test_an_unreadable_record_is_refused(self):
        (self.backup / "backup-complete.json").write_text("{")
        self.refused()


class Content(unittest.TestCase):
    def test_it_counts_what_the_node_counts_and_leaves_the_backup_alone(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        b = Path(tmp.name)
        tenant = "0" * 25 + "4"  # the text form of the id 0…01
        (b / "tenants" / tenant).mkdir(parents=True)
        for path, sql in (
            ("control.db", """CREATE TABLE accounts(id BLOB, tenant BLOB, provider TEXT, state TEXT);
                INSERT INTO accounts VALUES (zeroblob(16), x'00000000000000000000000000000001',
                                             'icloud', 'active');"""),
            (f"tenants/{tenant}/main.db", """CREATE TABLE entities(tombstone);
                CREATE TABLE items(tombstone);
                INSERT INTO entities VALUES (0), (0), (1);
                INSERT INTO items VALUES (0), (1), (1);""")):
            c = sqlite3.connect(b / path)
            c.executescript(sql)
            c.close()
        before = sorted(b.rglob("*"))
        self.assertEqual(backup_content.content(b), [
            f"account {'0' * 26} of tenant {tenant}: icloud, active",
            f"tenant {tenant}: 2 entities, 1 items"])
        self.assertEqual(sorted(b.rglob("*")), before)


if __name__ == "__main__":
    unittest.main()
