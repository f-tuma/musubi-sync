"""Runs the checks in steps.toml against one commit, in a clean checkout of it.

The same file in every Musubi repository; what a repository checks is only in its
steps.toml. Standard library only, Python 3.11 or newer, Linux.

Exit status: 0 every step passed; 1 a step failed; 2 refused, nothing ran; 3 nothing
failed, but a step could not run or its measurement is not valid; 130 interrupted.
"""

import argparse
import ctypes
import dataclasses
import datetime
import fcntl
import glob
import json
import os
import re
import resource
import select
import shutil
import signal
import subprocess
import sys
import time
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
# Set by `heavy` for its command: "run" beside one other heavy run, "measure" alone.
HEAVY_HELD = "HEAVY_HELD"
# Every step inherits the CPU affinity of the run, and nproc, cargo, the Rust test harness
# and tokio size themselves by it. The machine is divided into sets of this many CPUs; each
# run inside `heavy` has one to itself, the timing steps always the first.
MAX_CPUS = 8
# A `timing` step is judged only if processes outside the run used at most this share of
# the run's own CPUs while it ran.
MAX_OTHER_LOAD = 0.10
# A build cache larger than this is dropped before the run: cargo never shrinks it.
MAX_CACHE_GB = 60
TERM_GRACE = 5.0
# A process that outlives SIGKILL (stuck in the kernel) fails the run; it cannot hold it.
KILL_GRACE = 30.0
# For the runner's own commands: cleanup, version queries, git, unmounting.
COMMAND_TIMEOUT = 300.0
SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
PR_SET_PDEATHSIG, PR_SET_CHILD_SUBREAPER = 1, 36
# The only variables a step gets from the caller, so a stray RUSTFLAGS cannot change it.
ENV = ("HOME", "USER", "LOGNAME", "PATH", "LANG", "XDG_RUNTIME_DIR", "RUSTUP_HOME", "CARGO_HOME")
ENV_PREFIXES = ("DOCKER_",)

PASSED, FAILED, NOT_RUN, NOT_VALID = "passed", "failed", "NOT RUN", "NOT VALID"
INTERRUPTED, INCOMPLETE = "interrupted", "incomplete"


class Refused(Exception):
    """Nothing ran."""


class Interrupted(BaseException):
    """SIGINT, SIGTERM or SIGHUP."""


@dataclasses.dataclass
class Step:
    """One [[step]] of steps.toml; an unknown key is an error."""

    name: str
    run: str  # bash, in the checkout
    modes: list[str]  # of fast, full, nightly
    group: str = ""  # one name for several steps, for --only
    always: bool = False  # also part of every --only selection
    timing: bool = False  # runs last and alone; not valid on a loaded machine
    budget_exit: int = 1  # its exit code for a missed budget, the only failure load excuses
    invalid_exit: int = 0  # its exit code for a measurement it found not valid; 0: it has none
    timeout_minutes: float = 15  # then the step fails and its processes are killed
    requires: list[str] = dataclasses.field(default_factory=list)  # commands or /paths
    needs: list[str] = dataclasses.field(default_factory=list)  # steps to pass first, in this run
    env: dict[str, str] = dataclasses.field(default_factory=dict)
    keep: list[str] = dataclasses.field(default_factory=list)  # globs kept with the log on failure
    cleanup: str = ""  # bash, after the step, also when it failed or was interrupted

    def __post_init__(self):
        self.group = self.group or self.name
        if not self.modes or set(self.modes) - {"fast", "full", "nightly"}:
            raise Refused(f"steps.toml: {self.name}: modes {self.modes}")


@dataclasses.dataclass
class Config:
    repo: str
    step: list[Step]
    cache: list[str] = dataclasses.field(default_factory=list)  # paths kept in the checkout
    # Globs of the files in the cache that a step may start by path. They are deleted before
    # every run, so what a step starts was put there by a step of the same run.
    outputs: list[str] = dataclasses.field(default_factory=list)
    env: dict[str, str] = dataclasses.field(default_factory=dict)
    versions: dict[str, str] = dataclasses.field(default_factory=dict)

    @classmethod
    def parse(cls, text: str) -> "Config":
        try:
            raw = tomllib.loads(text)
            config = cls(**{**raw, "step": [Step(**s) for s in raw["step"]]})
        except (KeyError, TypeError, ValueError) as e:
            raise Refused(f"steps.toml: {e}") from e
        names = [s.name for s in config.step]
        if len(set(names)) != len(names):
            raise Refused("steps.toml: two steps with one name")
        return config

    def select(self, mode: str, only: list[str]) -> list[Step]:
        steps = sorted((s for s in self.step if mode in s.modes), key=lambda s: s.timing)
        unknown = set(only) - {s.name for s in steps} - {s.group for s in steps}
        if unknown:
            raise Refused(f"no {mode} step {', '.join(sorted(unknown))}")
        by_name = {s.name: s for s in steps}
        if lost := {n for s in steps for n in s.needs} - by_name.keys():
            raise Refused(f"steps.toml: no {mode} step {', '.join(sorted(lost))}, but one needs it")
        if only:
            wanted: set[str] = set()
            queue = [s for s in steps if s.always or s.name in only or s.group in only]
            while queue:
                if (step := queue.pop()).name not in wanted:
                    wanted.add(step.name)
                    queue += [by_name[n] for n in step.needs]
            steps = [s for s in steps if s.name in wanted]
        if not steps:
            raise Refused(f"no {mode} steps")
        return steps


def git(*args: str, cwd: Path) -> str:
    done = subprocess.run(
        ["git", "-c", "core.hooksPath=/dev/null", *args],
        check=False,
        cwd=cwd,
        capture_output=True,
        text=True,
    )
    if done.returncode:
        raise Refused(f"git {args[0]}: {done.stderr.strip()}")
    return done.stdout.strip()


def say(text: str) -> None:
    print(text, file=sys.stderr, flush=True)


def now() -> str:
    return datetime.datetime.now(datetime.UTC).isoformat(timespec="seconds")


def write_atomically(path: Path, text: str) -> None:
    tmp = path.with_name(f".{path.name}.{os.getpid()}")
    with open(tmp, "w") as f:
        f.write(text)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


# --- processes -------------------------------------------------------------------------


def stat_fields(pid: str | int) -> list[str] | None:
    """/proc/<pid>/stat from the state on: [1] is the parent, [11:15] the CPU times."""
    try:
        return Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()
    except (FileNotFoundError, ProcessLookupError):
        return None


def descendants(spare: int = 0) -> list[int]:
    """Every process below this one, without the subtree of `spare`."""
    children: dict[int, list[int]] = {}
    for entry in os.listdir("/proc"):
        if entry.isdigit() and (fields := stat_fields(entry)):
            children.setdefault(int(fields[1]), []).append(int(entry))
    found, queue = [], [os.getpid()]
    while queue:
        kids = [k for k in children.get(queue.pop(), []) if k != spare]
        found += kids
        queue += kids
    return found


def kill_descendants(spare: int = 0) -> list[int]:
    """Ends and reaps every process of the run; returns those that would not end. As the
    subreaper the runner is the parent of the orphans too, also of those that left the
    step's session."""
    for sig, grace in ((signal.SIGTERM, TERM_GRACE), (signal.SIGKILL, KILL_GRACE)):
        deadline = time.monotonic() + grace
        while pids := descendants(spare):
            fds = []
            for pid in pids:
                try:
                    fds.append(os.pidfd_open(pid))
                    os.kill(pid, sig)
                except (ProcessLookupError, PermissionError):
                    pass  # gone, or setuid like fusermount3: that one is only waited for
            try:
                for fd in fds:
                    select.select([fd], [], [], max(0.0, deadline - time.monotonic()))
            finally:
                for fd in fds:
                    os.close(fd)
            try:
                while os.waitpid(-1, os.WNOHANG)[0]:
                    pass
            except ChildProcessError:
                return []
            if time.monotonic() >= deadline:
                break
    return descendants(spare)


def cpu_seconds(cpus: list[int]) -> tuple[float, float]:
    """CPU time used so far on these CPUs by anyone, and by this run's finished processes."""
    ticks, names = 0, {f"cpu{n}" for n in cpus}
    for name, *fields in map(str.split, Path("/proc/stat").read_text().splitlines()):
        if name in names:
            user, nice, system, _idle, _iowait, irq, softirq, steal = map(int, fields[:8])
            ticks += user + nice + system + irq + softirq + steal
    own = resource.getrusage(resource.RUSAGE_CHILDREN)
    return ticks / os.sysconf("SC_CLK_TCK"), own.ru_utime + own.ru_stime


def prctl(option: int, value: int) -> None:
    if ctypes.CDLL(None, use_errno=True).prctl(option, value, 0, 0, 0):
        raise OSError(ctypes.get_errno(), "prctl")


def held_by_caller() -> str:
    """What the caller holds through `heavy`: "run", "measure" or "". HEAVY_HELD alone is
    believed only on a machine without `heavy`, like a GitHub runner."""
    held = os.environ.get(HEAVY_HELD, "")
    if not shutil.which("heavy"):
        if not held:
            raise Refused("this machine has no `heavy`; without it the run would be unprotected")
        return held
    status = subprocess.run(["heavy", "--status"], check=True, capture_output=True, text=True)
    parents, pid = set(), os.getppid()
    while pid > 1 and (fields := stat_fields(pid)):
        parents.add(str(pid))
        pid = int(fields[1])
    kinds = {
        row[2]
        for row in map(str.split, status.stdout.splitlines())
        if row[:2] == ["gate", "holds"] and row[3] in parents
    }
    if kinds and not held:
        raise Refused("run it without flock: it takes the lock of `heavy` itself")
    if held and not kinds & ({"WRITE"} if held == "measure" else {"READ", "WRITE"}):
        raise Refused(f"{HEAVY_HELD}={held}, but no parent process holds that in `heavy`")
    return held


def unmount_under(path: Path) -> None:
    for line in Path("/proc/self/mountinfo").read_text().splitlines():
        point = line.split()[4].encode().decode("unicode_escape")
        if point.startswith(f"{path}/"):
            subprocess.run(["fusermount3", "-uz", point], check=True, timeout=COMMAND_TIMEOUT)


# --- the run ---------------------------------------------------------------------------


class Run:
    def __init__(self, sha: str, mode: str, config: Config, steps: list[Step]):
        self.sha, self.mode, self.config, self.steps = sha, mode, config, steps
        self.cache = Path.home() / ".cache/musubi-ci" / config.repo
        self.state = Path.home() / ".local/state/musubi-ci" / config.repo
        # Seconds-long steps do not queue behind the heavy runs.
        self.heavy = any("fast" not in s.modes or s.timing for s in steps)
        self.work = self.cache / ("heavy" if self.heavy else "light")
        self.src, self.tmp = self.work / "src", self.work / "tmp"
        self.locks = []
        self.holder: subprocess.Popen | None = None  # `heavy`, while this run holds it
        self.held = held_by_caller() if self.heavy else ""
        self.all_cpus = self.cpus = sorted(os.sched_getaffinity(0))
        self.cpu_lock = None
        self.waited = 0.0
        self.cleanup = ""
        self.results: list[dict] = []
        self.env = {
            k: v for k, v in os.environ.items() if k in ENV or k.startswith(ENV_PREFIXES)
        } | {
            "CI": "true",
            "AGENT_TEST_WINDOW": "1",  # a window, if a test opens one, never takes the focus
            "TMPDIR": str(self.tmp),
            "CI_SHA": sha,
            "CI_CACHE": str(self.cache),
        }

    def lock(self, path: Path) -> None:
        # Python opens files close-on-exec: no step inherits the lock (`flock -o`).
        f = path.open("a")
        self.locks.append(f)
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            # The run in this checkout may itself wait for `heavy`, which the caller holds.
            if self.heavy and self.held:
                raise Refused(
                    "another run uses the checkout; start it without heavy to wait"
                ) from None
            say(f"waiting for {path}")
            fcntl.flock(f, fcntl.LOCK_EX)

    def use_cpus(self, cpus: list[int]) -> None:
        os.sched_setaffinity(0, cpus)
        self.cpus = cpus
        self.env["CI_CPUS"] = ",".join(map(str, cpus))

    def take_cpus(self, first: bool) -> None:
        """Takes a set of CPUs that no other run inside `heavy` uses, until leave_heavy."""
        starts = range(0, max(1, len(self.all_cpus) - MAX_CPUS + 1), MAX_CPUS)
        sets = [self.all_cpus[n : n + MAX_CPUS] for n in starts][: 1 if first else None]
        for wait in (fcntl.LOCK_NB, 0):
            for cpus in sets:
                f = (self.cache.parent / f"cpus-{cpus[0]}.lock").open("a")
                try:
                    fcntl.flock(f, fcntl.LOCK_EX | wait)
                except BlockingIOError:
                    f.close()
                    continue
                self.cpu_lock = f
                self.use_cpus(cpus)
                return

    def take_spare_cpus(self) -> None:
        """For a run outside `heavy`: the CPUs that are in no set, if there are any."""
        self.use_cpus(self.all_cpus[len(self.all_cpus) // MAX_CPUS * MAX_CPUS :] or self.all_cpus)

    def enter_heavy(self, measure: bool) -> str:
        """Holds the machine through `heavy`, and a set of its CPUs, until leave_heavy;
        returns what went wrong."""
        self.env[HEAVY_HELD] = self.held or ("measure" if measure else "run")
        if not self.held and (problem := self.start_heavy(measure)):
            return problem
        self.take_cpus(first=measure)
        return ""

    def start_heavy(self, measure: bool) -> str:
        """The holder ends with its stdin, so also when this process is killed."""
        begin = time.monotonic()
        # What `heavy --status` shows to the others in the queue.
        part = "only the timing steps" if measure else "builds and tests"
        name = f"{self.config.repo} scripts/ci.sh {self.sha[:12]}: {part}"
        say(f"waiting for heavy{' --measure' if measure else ''} (queue: heavy --status)")
        self.holder = subprocess.Popen(
            ["heavy", *(["--measure"] if measure else []), "sh", "-c", "echo in; exec cat", name],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            start_new_session=True,
        )
        entered = self.holder.stdout.readline() == b"in\n"
        self.waited += time.monotonic() - begin
        return "" if entered else self.leave_heavy() or "heavy did not start"

    def leave_heavy(self) -> str:
        """Lets the machine go; an error if `heavy` had ended before."""
        # The CPUs first: the next run inside `heavy` must find them free.
        if self.cpu_lock:
            self.cpu_lock.close()
            self.cpu_lock = None
        holder, self.holder = self.holder, None
        if not holder:
            return ""
        lost = holder.poll() is not None
        holder.stdin.close()
        if holder.wait() or lost:
            return f"heavy ended early: exit {holder.returncode}"
        return ""

    def enter_alone(self) -> str:
        """Changes the shared hold for one of the whole machine; returns why it cannot."""
        if self.held == "run":
            return "needs the machine alone: start scripts/ci.sh without heavy"
        return self.leave_heavy() or self.enter_heavy(measure=True)

    def stop_waiting(self) -> None:
        """Ends `heavy` at once, also while it waits in the queue."""
        if self.holder:
            self.holder.terminate()
            self.leave_heavy()

    def kill_steps(self) -> str:
        """Ends every process of the steps; returns what went wrong."""
        left = kill_descendants(self.holder.pid if self.holder else 0)
        return f"processes that cannot be killed: {left}" if left else ""

    def checkout(self, repo: Path) -> None:
        self.src.mkdir(parents=True, exist_ok=True)
        if not (self.src / ".git").exists():
            git("init", "-q", cwd=self.src)
        # Only a killed run leaves one, and this run holds the workspace lock.
        (self.src / ".git/index.lock").unlink(missing_ok=True)
        git("fetch", "-q", "--no-tags", "--update-shallow", str(repo), self.sha, cwd=self.src)
        git("checkout", "-q", "--force", "--detach", self.sha, cwd=self.src)
        # The checkout keeps its path and the mtimes of unchanged files, so the build
        # cache in it stays usable; everything else that is not in the commit goes.
        keep = [f"--exclude={p}" for p in self.config.cache]
        git("clean", "-ffdxq", *keep, cwd=self.src)
        for pattern in self.config.outputs:
            for found in map(Path, glob.glob(str(self.src / pattern))):
                if not found.is_dir():
                    found.unlink()
        for path in (self.src / p.strip("/") for p in self.config.cache):
            if path.exists():
                du = subprocess.run(
                    ["du", "-s", "-BG", path], check=True, capture_output=True, text=True
                )
                if int(du.stdout.split("G")[0]) > MAX_CACHE_GB:
                    say(f"dropping {path}: over {MAX_CACHE_GB} GB")
                    shutil.rmtree(path)

    def clear_tmp(self) -> None:
        unmount_under(self.tmp)
        if self.tmp.exists():
            shutil.rmtree(self.tmp)

    def bash(self, script: str, env: dict[str, str], log, timeout: float | None) -> int:
        return subprocess.Popen(
            ["bash", "-euo", "pipefail", "-c", script],
            cwd=self.src,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        ).wait(timeout)

    def blocked(self, step: Step) -> str:
        missing = [
            r
            for r in step.requires
            if not (Path(r).exists() if r.startswith("/") else shutil.which(r))
        ]
        if missing:
            return f"this machine has no {', '.join(missing)}"
        passed = {r["name"] for r in self.results if r["result"] == PASSED}
        broken = [n for n in step.needs if n not in passed]
        return f"{', '.join(broken)} did not pass" if broken else ""

    def step(self, step: Step, blocked: str | None) -> dict:
        out = {"name": step.name, "result": NOT_RUN, "seconds": 0.0, "reason": ""}
        if reason := blocked or self.blocked(step):
            return out | {"reason": reason}
        path = self.logs / f"{step.name}.log"
        env = self.env | self.config.env | step.env
        started, load, before = time.monotonic(), os.getloadavg()[0], cpu_seconds(self.cpus)
        self.cleanup, missed, invalid = step.cleanup, False, False
        with open(path, "w") as log:
            try:
                code = self.bash(step.run, env, log, step.timeout_minutes * 60)
                reason = f"exit {code}" if code else ""
                missed = code == step.budget_exit
                invalid = code != 0 and code == step.invalid_exit
            except subprocess.TimeoutExpired:
                reason = f"no end after {step.timeout_minutes} min"
            if left := self.kill_steps():
                reason, missed, invalid = f"{reason}; {left}".lstrip("; "), False, False
            seconds = time.monotonic() - started
            busy, own = (b - a for a, b in zip(before, cpu_seconds(self.cpus), strict=True))
            if reason:
                try:
                    self.keep(step, env)
                except OSError as e:
                    reason += f"; files not kept: {e}"
            if problem := self.clean_up(env, log):
                reason, missed, invalid = f"{reason}; {problem}".lstrip("; "), False, False
        other = max(0.0, busy - own) / seconds
        out |= {
            "result": FAILED if reason else PASSED,
            "seconds": round(seconds, 1),
            "reason": reason,
            "log": str(path),
            "load_average": [round(load, 1), round(os.getloadavg()[0], 1)],
            "cpus": self.env["CI_CPUS"],
            "other_cpus": round(other, 2),
        }
        limit = MAX_OTHER_LOAD * len(self.cpus)
        if step.timing and other > limit and (missed or invalid or not reason):
            was = f"it had failed: {reason}" if reason else "it had passed"
            out["result"] = NOT_VALID
            out["reason"] = f"others used {other:.2f} of its CPUs, limit {limit:.2f} ({was})"
        elif invalid:
            out["result"] = NOT_VALID
            out["reason"] = f"{reason}: the step could not judge its measurement, see its log"
        return out

    def clean_up(self, env: dict[str, str], log) -> str:
        """Runs the pending cleanup command; returns what went wrong. It stays pending until
        it has ended: after an interrupt `tidy` runs it again from the start."""
        if not self.cleanup:
            return ""
        try:
            code = self.bash(self.cleanup, env, log, COMMAND_TIMEOUT)
        except subprocess.TimeoutExpired:
            code = "timeout"
        self.cleanup = ""
        problem = f"cleanup: exit {code}" if code else ""
        return "; ".join(filter(None, (problem, self.kill_steps())))

    def keep(self, step: Step, env: dict[str, str]) -> None:
        for pattern in step.keep:
            full = self.src / re.sub(r"^\$TMPDIR\b", env["TMPDIR"], pattern)
            for found in map(Path, glob.glob(str(full))):
                target = self.logs / f"{step.name}.kept" / found.relative_to(self.work)
                target.parent.mkdir(parents=True, exist_ok=True)
                if found.is_dir():
                    shutil.copytree(found, target, symlinks=True)
                else:
                    shutil.copy2(found, target)

    def version(self, command: str) -> str:
        # Into a file: a pipe would stay open as long as any process the command left.
        path = self.logs / "version.out"
        with open(path, "w") as out:
            try:
                code = self.bash(f"exec 2>/dev/null\n{command}", self.env, out, COMMAND_TIMEOUT)
            except subprocess.TimeoutExpired:
                code = "timeout"
        self.kill_steps()
        return f"exit {code}" if code else path.read_text().strip()

    def tidy(self) -> str:
        """Leaves no process, container, mount or temporary file; returns what went wrong."""
        problems = [problem] if (problem := self.kill_steps()) else []
        try:
            if self.cleanup:
                with open(self.logs / "cleanup.log", "w") as log:
                    if problem := self.clean_up(self.env | self.config.env, log):
                        problems.append(problem)
            self.clear_tmp()
        except (OSError, subprocess.SubprocessError) as e:
            problems.append(f"cleanup: {e}")
        return "; ".join(problems)

    def execute(self, name: str) -> dict:
        """Runs the steps and writes the result file; an earlier one for the commit goes
        first, so a run that dies leaves none."""
        path = self.state / f"{self.sha}{name}.json"
        stamp = datetime.datetime.now(datetime.UTC).strftime("%Y%m%dT%H%M%SZ")
        self.logs = self.state / "logs" / f"{self.sha[:12]}-{stamp}-{os.getpid()}"
        self.logs.mkdir(parents=True)
        path.unlink(missing_ok=True)
        start, started, result, current = now(), time.monotonic(), "", ""
        versions: dict[str, str] = {}
        waited = self.waited
        alone: str | None = None  # why the timing steps cannot run, once known
        try:
            self.clear_tmp()
            self.tmp.mkdir()
            for step in self.steps:
                current = step.name
                if step.timing and alone is None:
                    alone = self.enter_alone()
                say(f"{step.name} …")
                self.results.append(done := self.step(step, step.timing and alone))
                say(f"{step.name}: {done['result']} {done['seconds']:.0f} s {done['reason']}")
                if done["result"] == FAILED:
                    say(
                        "".join(
                            Path(done["log"]).read_text(errors="replace").splitlines(True)[-40:]
                        )
                    )
            versions = {k: self.version(v) for k, v in self.config.versions.items()}
        except Interrupted:
            result = INTERRUPTED
            seen = {r["name"] for r in self.results}
            for step in self.steps:
                if step.name not in seen:
                    reason = "interrupted" if step.name == current else "interrupted before it"
                    self.results.append(
                        {"name": step.name, "result": NOT_RUN, "seconds": 0.0, "reason": reason}
                    )
        finally:
            ignore_signals()
            problem = self.tidy()
            if not result:  # else main ends it: an interrupted run may still be queued
                problem = "; ".join(filter(None, (problem, self.leave_heavy())))
        kinds = {r["result"] for r in self.results}
        if not result:
            if FAILED in kinds or problem:
                result = FAILED
            else:
                result = PASSED if kinds == {PASSED} else INCOMPLETE
        out = {
            "repo": self.config.repo,
            "sha": self.sha,
            "mode": self.mode,
            "result": result,
            "problem": problem,
            "start": start,
            "end": now(),
            "seconds": round(time.monotonic() - started - (self.waited - waited), 1),
            "waited_seconds": round(self.waited, 1),
            "steps": self.results,
            "steps_file": str(self.steps_dir / "steps.toml"),
            "versions": versions,
            "log": str(self.logs),
        }
        write_atomically(path, json.dumps(out, indent=2) + "\n")
        return out | {"file": str(path)}


def summary(r: dict) -> str:
    lines = [
        f"**{r['repo']} local CI ({r['mode']}): {r['result'].upper()}** for `{r['sha']}`",
        f"{r['start']}, {r['seconds']:.0f} s, waited {r['waited_seconds']:.0f} s"
        + f" for the lock. Result: `{r['file']}`",
        "",
        "| Step | Result | s | Load | Others on its CPUs | |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for s in r["steps"]:
        load = "–".join(map(str, s["load_average"])) if "load_average" in s else ""
        lines.append(
            f"| {s['name']} | {s['result']} | {s['seconds']:.0f} | {load}"
            f" | {s.get('other_cpus', '')} | {s['reason']} |"
        )
    lines += ["", ", ".join(f"{k} `{v}`" for k, v in r["versions"].items())]
    unjudged = [s for s in r["steps"] if s["result"] in (NOT_VALID, NOT_RUN)]
    if unjudged:
        names = ", ".join(f"{s['name']} ({s['result']})" for s in unjudged)
        lines.insert(1, f"**Not a pass, never judged: {names}**")
    if r["problem"]:
        lines.append(f"Problem: {r['problem']}")
    return "\n".join(lines)


def ignore_signals() -> None:
    for sig in SIGNALS:
        signal.signal(sig, lambda *_: None)


def interrupt(*_) -> None:
    ignore_signals()
    raise Interrupted


def main() -> int:
    parser = argparse.ArgumentParser(
        prog="scripts/ci.sh", description="Run the checks of one commit in a clean checkout."
    )
    parser.add_argument("commit", nargs="?", default="HEAD")
    which = parser.add_mutually_exclusive_group()
    which.add_argument("--fast", action="store_true", help="only the seconds-long steps, no lock")
    which.add_argument("--nightly", action="store_true", help="the long scheduled steps")
    parser.add_argument("--only", metavar="STEP,…", default="", help="only these steps or groups")
    parser.add_argument("--list", action="store_true", help="print the groups as JSON and exit")
    args = parser.parse_args()
    mode = "fast" if args.fast else "nightly" if args.nightly else "full"
    only = [s for s in args.only.split(",") if s]

    repo = Path(git("rev-parse", "--show-toplevel", cwd=HERE))
    if args.list:
        steps = Config.parse((HERE / "steps.toml").read_text()).select(mode, [])
        print(json.dumps(list(dict.fromkeys(s.group for s in steps if not s.always))))
        return 0
    if dirty := git("status", "--porcelain", cwd=repo):
        raise Refused(f"the working tree is dirty; commit first:\n{dirty}")
    sha = git("rev-parse", "--verify", f"{args.commit}^{{commit}}", cwd=repo)

    # The commit's own steps; a commit from before steps.toml gets the caller's.
    own = subprocess.run(
        ["git", "cat-file", "-e", f"{sha}:scripts/ci/steps.toml"],
        check=False,
        cwd=repo,
        capture_output=True,
    )
    if own.returncode == 0:
        text = git("show", f"{sha}:scripts/ci/steps.toml", cwd=repo)
    else:
        text = (HERE / "steps.toml").read_text()
    config = Config.parse(text)
    steps = config.select(mode, only)
    run = Run(sha, f"partial: {', '.join(only)}" if only else mode, config, steps)
    run.steps_dir = run.src / "scripts/ci" if own.returncode == 0 else HERE
    run.env["CI_DIR"] = str(run.steps_dir)

    # Orphans of the steps become children of this process.
    prctl(PR_SET_CHILD_SUBREAPER, 1)
    for sig in SIGNALS:
        signal.signal(sig, interrupt)
    if run.held == "run" and any(s.timing for s in run.steps):
        say("the timing steps will not run inside heavy; start scripts/ci.sh without it")
    # The checkout first: a run that waits for it must not hold the machine.
    begin = time.monotonic()
    run.work.mkdir(parents=True, exist_ok=True)
    run.lock(run.work / "lock")
    run.waited = time.monotonic() - begin
    try:
        run.checkout(repo)
        if not run.heavy:
            run.take_spare_cpus()
        elif problem := run.enter_heavy(measure=False):
            raise Refused(problem)
        result = run.execute(".partial" if only else "" if mode == "full" else f".{mode}")
    finally:
        run.stop_waiting()
        # Also a `heavy` whose start the interrupt cut short, before run.holder was set.
        run.kill_steps()
    print(summary(result))
    return {PASSED: 0, FAILED: 1, INCOMPLETE: 3, INTERRUPTED: 130}[result["result"]]


def guarded() -> int:
    try:
        return main()
    except Refused as e:
        say(f"ci: {e}")
        return 2
    except Interrupted:
        say("ci: interrupted")
        return 130


def cli() -> int:
    """The run in a child, so that SIGKILL on either process leaves nothing running: this
    one ends what a killed run started, and a run whose parent dies is interrupted."""
    prctl(PR_SET_CHILD_SUBREAPER, 1)
    parent = os.getpid()
    signal.pthread_sigmask(signal.SIG_BLOCK, SIGNALS)
    child = os.fork()
    if not child:
        prctl(PR_SET_PDEATHSIG, signal.SIGTERM)
        signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGNALS)
        return guarded() if os.getppid() == parent else 130
    for sig in SIGNALS:
        signal.signal(sig, lambda number, _: os.kill(child, number))
    signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGNALS)
    # The child stays a zombie, so its pid stays its own, until the signals are ignored.
    os.waitid(os.P_PID, child, os.WEXITED | os.WNOWAIT)
    ignore_signals()
    code = os.waitstatus_to_exitcode(os.waitpid(child, 0)[1])
    if code >= 0:
        return code
    say(f"ci: the run was killed by signal {-code}")
    if left := kill_descendants():
        say(f"ci: processes that cannot be killed: {left}")
    return 128 - code


if __name__ == "__main__":
    sys.exit(cli())
