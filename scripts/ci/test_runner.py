"""Tests of runner.py: each one runs it on a throwaway repository with its own HOME."""

import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
# The runner with the machine-wide parts replaced: its own heavy lock, and a fixed
# answer to whether the machine is loaded.
DRIVER = """
import sys, pathlib
sys.path.insert(0, sys.argv[1])
import runner
runner.HEAVY_LOCK = pathlib.Path(sys.argv[2])
runner.MAX_OTHER_LOAD = float(sys.argv[3])
sys.argv = ["ci.sh", *sys.argv[4:]]
sys.exit(runner.cli())
"""


# `heavy` for the tests: one shared or exclusive lock, and a line per call.
HEAVY = """#!/bin/sh
kind=-s held=run
if [ "$1" = --measure ]; then kind=-x held=measure; shift; fi
for name; do :; done
echo "$held ${name#*: }" >> "$HOME/heavy.calls"
exec flock $kind "$HOME/heavy.lock" env HEAVY_HELD=$held "$@"
"""


def step(name: str, run: str, **more) -> str:
    fields = {"name": name, "run": run, "modes": ["full"]} | more
    lines = [f"{k} = {json.dumps(v)}" for k, v in fields.items()]
    return "\n".join(["[[step]]", *lines, ""])


class RunnerTest(unittest.TestCase):
    def setUp(self):
        root = Path(tempfile.mkdtemp(prefix="musubi-ci-test."))
        self.addCleanup(shutil.rmtree, root)
        self.home, self.repo = root / "home", root / "repo"
        self.lock, self.calls = self.home / "heavy.lock", self.home / "heavy.calls"
        self.heavy = root / "bin/heavy"
        self.out = root / "out"
        self.driver = DRIVER
        for d in (self.home, self.out, root / "bin", self.repo / "scripts/ci"):
            d.mkdir(parents=True)
        shutil.copy(HERE / "runner.py", self.repo / "scripts/ci")
        (self.repo / ".gitignore").write_text("__pycache__/\n")
        self.heavy.write_text(HEAVY)
        self.heavy.chmod(0o755)
        self.env = {
            "HOME": str(self.home),
            "PATH": f"{root}/bin:{os.environ['PATH']}",
            "GIT_AUTHOR_NAME": "t",
            "GIT_AUTHOR_EMAIL": "t@example.invalid",
            "GIT_COMMITTER_NAME": "t",
            "GIT_COMMITTER_EMAIL": "t@example.invalid",
            "GIT_CONFIG_NOSYSTEM": "1",
        }
        self.git("init", "-q", "-b", "main")

    def git(self, *args: str) -> str:
        return subprocess.run(
            ["git", *args], cwd=self.repo, env=self.env, check=True, capture_output=True, text=True
        ).stdout.strip()

    def commit(self, *steps: str, head: str = "") -> str:
        text = f'repo = "t"\n{head}\n' + "\n".join(steps)
        (self.repo / "scripts/ci/steps.toml").write_text(text)
        self.git("add", "-A")
        self.git("commit", "-qm", "c")
        return self.git("rev-parse", "HEAD")

    def start(self, *args: str, limit: float = 99.0) -> subprocess.Popen:
        ci = str(self.repo / "scripts/ci")
        return subprocess.Popen(
            [sys.executable, "-c", self.driver, ci, str(self.lock), str(limit), *args],
            cwd=self.repo,
            env=self.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    def ci(self, *args: str, limit: float = 99.0) -> tuple[int, str, str]:
        process = self.start(*args, limit=limit)
        out, err = process.communicate()
        return process.returncode, out, err

    def result(self, sha: str, suffix: str = "") -> dict:
        path = self.home / f".local/state/musubi-ci/t/{sha}{suffix}.json"
        return json.loads(path.read_text())

    def results(self, sha: str, suffix: str = "") -> dict[str, str]:
        return {s["name"]: s["result"] for s in self.result(sha, suffix)["steps"]}

    def assert_nothing_left(self):
        self.assertEqual(list(self.home.glob(".cache/musubi-ci/t/*/tmp")), [])

    def test_every_step_passes(self):
        sha = self.commit(
            step("a", 'test "$(git rev-parse HEAD)" = "$CI_SHA"; echo x > "$TMPDIR/x"'),
            step("b", "test ! -e untracked; touch untracked"),
        )
        for _ in range(2):  # the second run starts from a clean checkout again
            code, out, err = self.ci()
            self.assertEqual(code, 0, err)
            self.assertIn(f"PASSED** for `{sha}`", out)
            self.assertEqual(self.result(sha)["result"], "passed")
            self.assert_nothing_left()

    def test_a_failing_step_fails_the_run_and_the_rest_still_runs(self):
        sha = self.commit(
            step("bad", 'echo why > "$TMPDIR/node"; false | cat', keep=["$TMPDIR/node"]),
            step("built_on_bad", "true", needs=["bad"]),
            step("good", "true"),
        )
        code, out, _ = self.ci()
        self.assertEqual(code, 1)
        self.assertIn("FAILED**", out)
        self.assertEqual(
            self.results(sha), {"bad": "failed", "built_on_bad": "NOT RUN", "good": "passed"}
        )
        kept = Path(self.result(sha)["log"]) / "bad.kept/tmp/node"
        self.assertEqual(kept.read_text(), "why\n")

    def test_a_step_that_hangs_fails_at_its_limit_and_the_machine_is_let_go(self):
        # Like a test runner whose child left its session and ignores SIGTERM.
        hang = f"setsid bash -c 'trap \"\" TERM; echo $$ > {self.out}/pid; sleep 1000' & wait"
        sha = self.commit(
            step("hangs", hang, timeout_minutes=0.02, cleanup=f"touch {self.out}/clean"),
            step("after", "true"),
        )
        code, out, _ = self.ci()
        self.assertEqual(code, 1)
        self.assertIn("no end after 0.02 min", out)
        self.assertEqual(self.results(sha), {"hangs": "failed", "after": "passed"})
        self.assertFalse(Path("/proc", (self.out / "pid").read_text().strip()).exists())
        self.assertTrue((self.out / "clean").exists())
        free = ["flock", "-n", "-x", str(self.lock), "true"]
        self.assertEqual(subprocess.run(free, check=False).returncode, 0)
        self.assert_nothing_left()

    def test_a_process_that_survives_sigkill_does_not_hold_the_run(self):
        # No test can make such a process, so the signals are not sent.
        script = """if True:
            import os, subprocess, sys
            sys.path.insert(0, sys.argv[1])
            import runner
            runner.TERM_GRACE = runner.KILL_GRACE = 0.1
            child, kill = subprocess.Popen(["sleep", "1000"]), os.kill
            os.kill = lambda *_: None
            left = runner.kill_descendants()
            os.kill = kill
            child.kill()
            assert left == [child.pid], left
        """
        done = subprocess.run([sys.executable, "-Bc", script, str(HERE)], check=False, timeout=60)
        self.assertEqual(done.returncode, 0)

    def test_a_version_query_that_leaves_a_process_does_not_hold_the_run(self):
        sha = self.commit(
            step("a", "true"),
            head='[versions]\nv = "sleep 1000 & echo note >&2; echo 1.2"\nbad = "exit 3"',
        )
        self.assertEqual(self.ci()[0], 0)
        self.assertEqual(self.result(sha)["versions"], {"v": "1.2", "bad": "exit 3"})

    def test_a_dirty_tree_is_refused(self):
        sha = self.commit(step("a", "true"))
        (self.repo / "new").touch()
        code, _, err = self.ci()
        self.assertEqual(code, 2)
        self.assertIn("dirty", err)
        self.assertFalse((self.home / f".local/state/musubi-ci/t/{sha}.json").exists())

    def test_an_interrupted_run_writes_no_passing_result_and_leaves_nothing(self):
        fifo = self.out / "started"
        os.mkfifo(fifo)
        slow = f'setsid sleep 1000 & echo "$!" > {fifo}; wait'
        sha = self.commit(
            step("before", "true"),
            step("slow", f"if [ -p {fifo} ]; then {slow}; fi", cleanup=f"touch {self.out}/clean"),
            step("after", "true"),
        )
        for sig in (signal.SIGINT, signal.SIGTERM):
            with self.subTest(sig):
                process = self.start()
                pid = int(fifo.read_text())
                process.send_signal(sig)
                out, err = process.communicate()
                self.assertEqual(process.returncode, 130, err)
                self.assertIn("INTERRUPTED**", out)
                self.assertEqual(self.result(sha)["result"], "interrupted")
                self.assertEqual(
                    self.results(sha), {"before": "passed", "slow": "NOT RUN", "after": "NOT RUN"}
                )
                self.assertFalse(Path(f"/proc/{pid}").exists())
                self.assertTrue((self.out / "clean").exists())
                (self.out / "clean").unlink()
                self.assert_nothing_left()

    def test_a_killed_run_leaves_no_result_of_an_earlier_one(self):
        fifo = self.out / "started"
        sha = self.commit(
            step("a", f"if [ -p {fifo} ]; then echo $$ > {fifo}; exec sleep 1000; fi")
        )
        self.assertEqual(self.ci()[0], 0)
        os.mkfifo(fifo)
        process = self.start()
        orphan = int(fifo.read_text())
        process.kill()
        process.communicate()
        os.kill(orphan, signal.SIGKILL)
        self.assertFalse((self.home / f".local/state/musubi-ci/t/{sha}.json").exists())

    def test_a_step_this_machine_cannot_run_is_not_a_pass(self):
        sha = self.commit(
            step("a", "true"),
            step("b", "true", requires=["no-such-command", "/no/such/device"]),
            step("c", "true", exists="tests_of_another_branch/*.py"),
        )
        code, out, _ = self.ci()
        self.assertEqual(code, 3)
        self.assertIn("this machine has no no-such-command, /no/such/device", out)
        self.assertEqual(
            self.results(sha), {"a": "passed", "b": "NOT RUN", "c": "not in this commit"}
        )

    def test_a_timing_step_on_a_loaded_machine_is_neither_passed_nor_failed(self):
        sha = self.commit(
            step("fast_enough", "true", timing=True), step("slow", "false", timing=True)
        )
        code, out, _ = self.ci(limit=-1.0)
        self.assertEqual(code, 3)
        self.assertEqual(self.results(sha), {"fast_enough": "NOT VALID", "slow": "NOT VALID"})
        self.assertIn("it had failed: exit 1", out)
        self.assertEqual(self.ci()[0], 1)
        self.assertEqual(self.results(sha), {"fast_enough": "passed", "slow": "failed"})

    def test_a_failing_cleanup_fails_the_run(self):
        self.commit(step("a", "true", cleanup="exit 4"))
        code, out, _ = self.ci()
        self.assertEqual(code, 1)
        self.assertIn("cleanup: exit 4", out)

    def test_part_of_the_steps_never_writes_the_full_result(self):
        sha = self.commit(
            step("a", "true"),
            step("b", "true", modes=["fast", "full"], group="g"),
            step("c", "true", modes=["nightly"]),
        )
        self.assertEqual(self.ci("--only", "g")[0], 0)
        self.assertEqual(self.results(sha, ".partial"), {"b": "passed"})
        self.assertEqual(self.ci("--fast")[0], 0)
        self.assertEqual(self.results(sha, ".fast"), {"b": "passed"})
        self.assertFalse(self.calls.exists())
        self.assertEqual(self.ci("--nightly")[0], 0)
        self.assertEqual(self.results(sha, ".nightly"), {"c": "passed"})
        self.assertFalse((self.home / f".local/state/musubi-ci/t/{sha}.json").exists())
        self.assertEqual(json.loads(self.ci("--list")[1]), ["a", "g"])
        self.assertEqual(self.ci("--only", "nothing")[0], 2)

    def test_it_tests_the_commit_with_its_own_steps(self):
        first = self.commit(step("old", "true"))
        self.commit(step("new", "false"))
        self.assertEqual(self.ci(first)[0], 0)
        self.assertEqual(self.results(first), {"old": "passed"})

    def test_the_build_cache_survives_and_nothing_else(self):
        self.commit(
            step("a", "ls; mkdir -p target other; echo x >> target/n; touch other/f"),
            step("b", 'echo "runs=$(wc -l < target/n)"'),
            head='cache = ["/target"]',
        )
        for n in (1, 2):
            self.assertEqual(self.ci()[0], 0)
            logs = max(
                (self.home / ".local/state/musubi-ci/t/logs").iterdir(), key=os.path.getmtime
            )
            self.assertIn(f"runs={n}", (logs / "b.log").read_text())
            self.assertNotIn("other", (logs / "a.log").read_text())

    def hold_heavy(self, kind: str) -> subprocess.Popen:
        holder = subprocess.Popen(
            ["flock", kind, str(self.lock), "sh", "-c", "echo; read _"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )  # fmt: skip
        holder.stdout.readline()
        return holder

    def test_the_steps_share_the_machine_and_the_timing_steps_have_it_alone(self):
        free = f"flock -n -x {self.lock} true"
        shared = f"flock -n -s {self.lock} true"
        sha = self.commit(
            step("timed", f'test "$HEAVY_HELD" = measure; ! {shared}', timing=True),
            step("built", f'test "$HEAVY_HELD" = run; ! {free}; {shared}'),
            step("no_lock_inherited", f"! ls -l /proc/$$/fd | grep -F {self.lock}"),
        )
        code, out, err = self.ci()
        self.assertEqual(code, 0, out + err)
        self.assertEqual([*self.results(sha)], ["built", "no_lock_inherited", "timed"])
        self.assertEqual(
            self.calls.read_text(), "run builds and tests\nmeasure only the timing steps\n"
        )
        self.assertEqual(subprocess.run(free.split(), check=False).returncode, 0)

    def test_it_waits_for_heavy_and_an_interrupt_ends_the_wait(self):
        sha = self.commit(step("a", "true"), step("timed", "true", timing=True))
        for kind, steps in (("-x", None), ("-s", {"a": "passed", "timed": "NOT RUN"})):
            with self.subTest(kind):
                holder = self.hold_heavy(kind)
                process = self.start()
                lines = iter(process.stderr.readline, "")
                wanted = "waiting for heavy --measure" if steps else "waiting for heavy "
                self.assertTrue(any(line.startswith(wanted) for line in lines))
                process.send_signal(signal.SIGINT)
                process.communicate()
                self.assertEqual(process.returncode, 130)
                if steps:
                    self.assertEqual(self.results(sha), steps)
                holder.communicate("\n")
                self.assert_nothing_left()

    def test_an_interrupt_while_heavy_starts_leaves_nothing_in_the_queue(self):
        self.commit(step("a", "true"))
        self.driver = DRIVER.replace(
            "sys.argv = [",
            """
class Popen(runner.subprocess.Popen):
    def __init__(self, args, **more):
        super().__init__(args, **more)
        if args[0] == "heavy":
            runner.signal.raise_signal(runner.signal.SIGINT)
runner.subprocess.Popen = Popen
sys.argv = [""",
        )
        holder = self.hold_heavy("-x")
        process = self.start()
        # The pipes end only when no process of the run is left.
        process.communicate(timeout=60)
        self.assertEqual(process.returncode, 130)
        holder.communicate("\n")

    def test_inside_heavy_it_runs_all_but_the_timing_steps(self):
        sha = self.commit(step("a", "true"), step("timed", "true", timing=True))
        self.env["HEAVY_HELD"] = "run"
        code, out, _ = self.ci()
        self.assertEqual(code, 3)
        self.assertEqual(self.results(sha), {"a": "passed", "timed": "NOT RUN"})
        self.assertIn("start scripts/ci.sh without heavy", out)
        self.env["HEAVY_HELD"] = "measure"
        self.assertEqual(self.ci()[0], 0)
        self.assertFalse(self.calls.exists())

    def test_inside_heavy_it_never_waits_for_a_run_that_may_wait_for_heavy(self):
        self.commit(step("a", "true"))
        self.assertEqual(self.ci()[0], 0)
        self.env["HEAVY_HELD"] = "run"
        lock = self.home / ".cache/musubi-ci/t/heavy/lock"
        with subprocess.Popen(
            ["flock", str(lock), "sh", "-c", "echo; read _"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        ) as holder:  # fmt: skip
            holder.stdout.readline()
            self.assertEqual(self.ci()[0], 2)
            holder.communicate("\n")

    def test_without_heavy_it_refuses(self):
        self.commit(step("a", "true"), step("b", "true", modes=["fast"]))
        self.heavy.unlink()
        path = self.env["PATH"].split(":")
        links = self.heavy.parent
        for name in ("git", "python3", "bash", "du"):
            (links / name).symlink_to(shutil.which(name, path=":".join(path[1:])))
        self.env["PATH"] = str(links)
        code, _, err = self.ci()
        self.assertEqual(code, 2)
        self.assertIn("no `heavy`", err)
        self.assertEqual(self.ci("--fast")[0], 0)

    def test_losing_heavy_during_the_run_fails_it(self):
        self.commit(step("a", f"fuser -k -TERM {self.lock} >/dev/null 2>&1 || true"))
        code, out, _ = self.ci()
        self.assertEqual(code, 1, out)
        self.assertIn("heavy ended early", out)

    def test_it_refuses_to_wait_for_a_lock_its_own_parent_holds(self):
        self.commit(step("a", "true"))
        ci = str(self.repo / "scripts/ci")
        done = subprocess.run(
            ["flock", str(self.lock), sys.executable, "-c", DRIVER, ci, str(self.lock), "99"],
            check=False, cwd=self.repo, env=self.env, capture_output=True, text=True,
        )  # fmt: skip
        self.assertEqual(done.returncode, 2, done.stderr)

    def test_a_typo_in_the_steps_is_refused(self):
        self.commit(step("a", "true", timming=True))
        self.assertEqual(self.ci()[0], 2)


if __name__ == "__main__":
    unittest.main()
