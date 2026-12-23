"""The monitor's resource bounds (G8) and backup check: `python3 -m unittest discover -s scripts/pilot-a`."""

import datetime
import json
import os
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import monitor

MB = 1024 * 1024


def stats(main_mb: float, items: int, wal: int = 1_300_000) -> dict:
    return {"main_bytes": int(main_mb * MB), "wal_bytes": wal, "wal_max_bytes": 256 * MB,
            "items": items, "entities": items, "reset_failures": 0}


def line(at: str, st: dict | None) -> str:
    rec = {"at": at, "disk_used": 0.25, "failed_units": [], "problems": []}
    if st is not None:
        rec["stats"] = st
    return json.dumps(rec) + "\n"


# The pilot's own numbers (docs/research/pilot-a/report.md, section 4): day 1 ended at
# 1.23 MB with 238 items.
DAY1 = stats(1.23, 238)
WATCH = {"tenant": "t", "accounts": [], "day1": "2026-12-14", "backup": "s3"}


class Baseline(unittest.TestCase):
    def test_it_is_the_last_capture_of_the_day_with_stats(self):
        lines = [line("2026-12-14T00:05:00+00:00", stats(0.4, 12)),
                 line("2026-12-14T22:05:00+00:00", DAY1),
                 line("2026-12-14T23:05:00+00:00", None)]  # the node was unreachable
        self.assertEqual(monitor.baseline(lines), DAY1)

    def test_a_day_without_stats_has_none(self):
        self.assertIsNone(monitor.baseline([line("2026-12-14T23:05:00+00:00", None)]))
        self.assertIsNone(monitor.baseline([]))

    def test_a_corrupt_line_is_an_error(self):
        with self.assertRaises(ValueError):
            monitor.baseline([line("2026-12-14T22:05:00+00:00", DAY1), '{"at": "2026-12-1'])


class Bounds(unittest.TestCase):
    def test_under_twice_day_1_is_no_problem(self):
        self.assertEqual(monitor.grown(stats(2.26, 239), DAY1), [])  # 2026-12-16
        self.assertEqual(monitor.grown(stats(2.46, 239), DAY1), [])  # exactly twice

    def test_over_twice_day_1_without_new_items_is_a_problem(self):
        self.assertEqual(monitor.grown(stats(2.80, 240), DAY1),  # 2026-12-17
                         ["main_bytes 2.28 times day 1, items 1.01 times"])

    def test_over_twice_day_1_with_a_fifth_more_items_is_growth_with_the_data(self):
        self.assertEqual(monitor.grown(stats(2.80, 286), DAY1), [])  # 1.2 times the items
        self.assertEqual(len(monitor.grown(stats(2.80, 285), DAY1)), 1)

    def test_a_wal_over_64_mb_is_a_problem(self):
        self.assertEqual(monitor.wal(stats(1.3, 238, wal=64 * MB + 1)),
                         [f"wal_bytes {64 * MB + 1} above {64 * MB}"])
        self.assertEqual(monitor.wal(stats(1.3, 238, wal=64 * MB)), [])


def day(iso: str) -> datetime.date:
    return datetime.date.fromisoformat(iso)


class Growth(unittest.TestCase):
    def setUp(self):
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        self.out = d.name
        self.watch = dict(WATCH)
        for p in (mock.patch.object(monitor, "OUT", d.name),
                  mock.patch.object(monitor, "read", lambda name: json.dumps(self.watch))):
            p.start()
            self.addCleanup(p.stop)

    def day1(self, *lines: str) -> None:
        with open(f"{self.out}/2026-12-14.jsonl", "w") as f:
            f.writelines(lines)

    def test_the_baseline_comes_from_day_1s_file(self):
        self.day1(line("2026-12-14T23:05:00+00:00", DAY1))
        self.assertEqual(monitor.growth(stats(2.26, 239), day("2026-12-16")), [])
        self.assertEqual(monitor.growth(stats(5.27, 242), day("2026-12-22")),
                         ["main_bytes 4.28 times day 1, items 1.02 times"])

    def test_day_1_itself_has_no_baseline_yet(self):
        self.day1(line("2026-12-14T00:05:00+00:00", stats(0.1, 3)))
        self.assertEqual(monitor.growth(stats(1.2, 238), day("2026-12-14")), [])

    def test_no_day1_in_the_config_is_a_problem(self):
        del self.watch["day1"]
        self.assertEqual(monitor.growth(stats(1.2, 238), day("2026-12-16")),
                         ["growth: no day1 in monitor.json"])

    def test_a_day1_after_today_is_a_problem_not_a_day_1_still_running(self):
        self.day1(line("2026-12-14T23:05:00+00:00", DAY1))
        self.watch["day1"] = "2027-12-14"  # a typo in the year
        self.assertEqual(monitor.growth(stats(50.0, 242), day("2026-12-22")),
                         ["growth: day1 2027-12-14 is after today"])

    def test_another_spelling_of_day1_names_the_same_day_and_file(self):
        # `date.fromisoformat` reads these from Python 3.11 on; as strings both sort after
        # today and would have passed as "day 1 still running".
        self.day1(line("2026-12-14T23:05:00+00:00", DAY1))
        for spelled in ("20261214", "2026-W51-1"):
            self.watch["day1"] = spelled
            self.assertEqual(monitor.growth(stats(5.27, 242), day("2026-12-22")),
                             ["main_bytes 4.28 times day 1, items 1.02 times"], spelled)

    def test_a_missing_baseline_after_day_1_is_a_problem(self):
        want = ["growth: no stats captured on day 1 (2026-12-14)"]
        self.assertEqual(monitor.growth(stats(1.2, 238), day("2026-12-16")), want)
        self.day1(line("2026-12-14T23:05:00+00:00", None))
        self.assertEqual(monitor.growth(stats(1.2, 238), day("2026-12-16")), want)

    def test_a_bad_day1_or_baseline_file_raises(self):
        for bad, error in (("not json\n", ValueError), ("[]\n", TypeError)):
            self.day1(bad)
            with self.assertRaises(error):
                monitor.growth(stats(1.2, 238), day("2026-12-16"))
        self.watch["day1"] = "14.12.2026"
        with self.assertRaises(ValueError):
            monitor.growth(stats(1.2, 238), day("2026-12-16"))


class Backup(unittest.TestCase):
    def problems(self, at: str, verified: str | None, watch: str = json.dumps(WATCH),
                 rec: dict | None = None) -> list[str]:
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        path = f"{d.name}/backup-verified"
        if verified is not None:
            with open(path, "w") as f:
                f.write(verified)
        out: list[str] = []
        with (mock.patch.object(monitor, "BACKUP_VERIFIED", path),
              mock.patch.object(monitor, "read", lambda name: watch)):
            monitor.backup(datetime.datetime.fromisoformat(at), {} if rec is None else rec, out)
        return out

    def test_the_days_backup_is_due_from_six(self):
        self.assertEqual(self.problems("2026-12-17T05:59:00+00:00", "2026-12-16\n"), [])
        self.assertEqual(self.problems("2026-12-17T06:05:00+00:00", "2026-12-17\n"), [])
        self.assertEqual(self.problems("2026-12-17T06:05:00+00:00", "2026-12-16\n"),
                         ["backup: none in S3 since 2026-12-16"])

    def test_no_or_an_unreadable_record_is_a_problem(self):
        self.assertEqual(self.problems("2026-12-17T01:05:00+00:00", None),
                         ["backup: FileNotFoundError"])
        self.assertEqual(self.problems("2026-12-17T01:05:00+00:00", ""), ["backup: ValueError"])

    def test_a_pilot_configured_without_a_backup_misses_none(self):
        rec: dict = {}
        self.assertEqual(self.problems("2026-12-17T06:05:00+00:00", None,
                                       json.dumps(dict(WATCH, backup="none")), rec), [])
        self.assertEqual(rec, {"backup": "none"})

    def test_a_missing_or_unknown_setting_is_a_problem_even_with_a_fresh_backup(self):
        unset = {k: v for k, v in WATCH.items() if k != "backup"}
        for watch, want in (
                (unset, "backup: no backup setting in monitor.json"),
                (dict(WATCH, backup=None), "backup: no backup setting in monitor.json"),
                (dict(WATCH, backup=""), "backup: unknown setting '' in monitor.json"),
                (dict(WATCH, backup=False), "backup: unknown setting False in monitor.json"),
                (dict(WATCH, backup="off"), "backup: unknown setting 'off' in monitor.json")):
            self.assertEqual(self.problems("2026-12-17T06:05:00+00:00", "2026-12-17\n",
                                           json.dumps(watch)), [want])

    def test_an_unreadable_config_is_a_problem(self):
        self.assertEqual(self.problems("2026-12-17T06:05:00+00:00", "2026-12-17\n", "{"),
                         ["backup: JSONDecodeError"])


class Main(unittest.TestCase):
    """The whole run with the node, docker, the disk, systemctl and Rustrak replaced."""

    def run_main(self, now_stats: dict | None, watch: dict,
                 day1_line: str = line("2026-12-14T23:05:00+00:00", DAY1),
                 verified: str = "2026-12-17", disk_used: int = 50
                 ) -> tuple[int, dict, str]:
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        with open(f"{d.name}/2026-12-14.jsonl", "w") as f:
            f.write(day1_line)
        with open(f"{d.name}/backup-verified", "w") as f:
            f.write(verified)

        def node(rec, problems):
            if now_stats is None:
                raise OSError("unreachable")
            rec["stats"] = now_stats

        class Clock(monitor.datetime.datetime):
            @classmethod
            def now(cls, tz=None):
                return cls(2026, 12, 17, 23, 5, tzinfo=tz)

        status = []
        with (mock.patch.object(monitor, "OUT", d.name),
              mock.patch.object(monitor, "BACKUP_VERIFIED", f"{d.name}/backup-verified"),
              mock.patch.object(monitor, "read", lambda name: json.dumps(watch)),
              mock.patch.object(monitor, "node", node),
              mock.patch.object(monitor, "run", lambda args: d.name if args[0] == "docker" else ""),
              mock.patch.object(monitor.shutil, "disk_usage",
                                lambda _: mock.Mock(used=disk_used, total=100)),
              mock.patch.object(monitor, "check_in", status.append),
              mock.patch.object(monitor.datetime, "datetime", Clock),
              mock.patch("builtins.print")):
            code = monitor.main()
        with open(f"{d.name}/2026-12-17.jsonl") as f:
            (rec,) = (json.loads(x) for x in f)
        return code, rec, status[0]

    def test_growth_over_the_threshold_is_an_error_check_in(self):
        code, rec, status = self.run_main(stats(2.80, 240), WATCH)
        self.assertEqual((code, status), (1, "error"))
        self.assertEqual(rec["problems"], ["main_bytes 2.28 times day 1, items 1.01 times"])

    def test_growth_under_the_threshold_checks_in_ok(self):
        code, rec, status = self.run_main(stats(2.26, 239), WATCH)
        self.assertEqual((code, status, rec["problems"]), (0, "ok", []))

    def test_a_disk_over_the_threshold_is_an_error_check_in(self):
        _, rec, _ = self.run_main(stats(2.26, 239), WATCH, disk_used=80)
        self.assertEqual(rec["problems"], [])
        code, rec, status = self.run_main(stats(2.26, 239), WATCH, disk_used=81)
        self.assertEqual((code, status, rec["problems"]), (1, "error", ["disk"]))

    def test_stats_without_a_field_do_not_pass_as_no_growth(self):
        broken = stats(2.26, 239)
        del broken["main_bytes"]
        code, rec, status = self.run_main(broken, WATCH)
        self.assertEqual((code, status, rec["problems"]), (1, "error", ["growth: KeyError"]))

    def test_a_baseline_that_cannot_be_read_keeps_the_wal_problem(self):
        big = stats(2.26, 239, wal=65 * MB)
        for bad, error in (("not json\n", "JSONDecodeError"), ("[]\n", "TypeError")):
            code, rec, status = self.run_main(big, WATCH, bad)
            self.assertEqual((code, status), (1, "error"))
            self.assertEqual(rec["problems"],
                             [f"wal_bytes {65 * MB} above {64 * MB}", f"growth: {error}"])

    def test_a_day1_after_today_is_an_error_check_in(self):
        code, rec, status = self.run_main(stats(50.0, 242), dict(WATCH, day1="2027-12-14"))
        self.assertEqual((code, status), (1, "error"))
        self.assertEqual(rec["problems"], ["growth: day1 2027-12-14 is after today"])

    def test_a_day_without_a_backup_is_an_error_check_in(self):
        code, rec, status = self.run_main(stats(2.26, 239), WATCH, verified="2026-12-16")
        self.assertEqual((code, status, rec["problems"]),
                         (1, "error", ["backup: none in S3 since 2026-12-16"]))

    def test_no_backup_is_ok_only_where_the_config_says_none(self):
        old = "2026-12-01"
        code, rec, status = self.run_main(stats(2.26, 239), dict(WATCH, backup="none"),
                                          verified=old)
        self.assertEqual((code, status, rec["problems"], rec["backup"]), (0, "ok", [], "none"))
        unset = {k: v for k, v in WATCH.items() if k != "backup"}
        code, rec, status = self.run_main(stats(2.26, 239), unset, verified=old)
        self.assertEqual((code, status, rec["problems"]),
                         (1, "error", ["backup: no backup setting in monitor.json"]))

    def test_an_unreachable_node_is_reported_once(self):
        code, rec, status = self.run_main(None, WATCH)
        self.assertEqual((code, status, rec["problems"]), (1, "error", ["node: OSError"]))


if __name__ == "__main__":
    unittest.main()
