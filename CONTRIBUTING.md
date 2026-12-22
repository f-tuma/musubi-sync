# Contributing

## Checks

GitHub Actions is switched off for now; the checks run on the development machine:

```sh
scripts/ci.sh --fast        # fmt, cargo-deny, script tests: seconds, no queue
scripts/ci.sh               # everything a pull request needs; paste the summary into it
scripts/ci.sh --nightly     # long crash tests, full benchmarks, fuzzing
scripts/ci.sh --only test   # one step or group and what it needs; a .partial.json result
```

- It tests a commit (default `HEAD`; `scripts/ci.sh <commit>` for another) in its own clean
  checkout and refuses a dirty tree. The checks are listed once, in
  [scripts/ci/steps.toml](scripts/ci/steps.toml); `.github/workflows/ci.yml` calls the script.
- It takes the machine itself through `heavy`: builds and tests share the machine with one other
  heavy run, then the benchmarks wait to have it alone. So start it without `heavy`: inside it
  the benchmarks are `NOT RUN`. Without `heavy` installed it refuses. Each run has 8 CPUs that
  no other `scripts/ci.sh` uses, the benchmarks always the first 8; `--fast` takes the CPUs left.
- A step that does not end within its `timeout_minutes` is killed with everything it started and
  has failed; the rest still runs.
- Exit status: 0 passed, 1 failed, 2 refused, 3 incomplete, 130 interrupted. Incomplete means
  that nothing failed, but a step was `NOT RUN` (the machine lacks something) or a benchmark is
  `NOT VALID`: other processes used more than 10 % of its CPUs while it ran.
- Results are in `~/.local/state/musubi-ci/musubi-sync/<sha>.json`, logs next to them, the
  checkout, build cache and pinned tools in `~/.cache/musubi-ci/musubi-sync` (safe to delete).

The toolchain is pinned in `rust-toolchain.toml`. `.cargo/config.toml` sets
`LIBSQLITE3_FLAGS`, so the bundled SQLite gets the same build flags locally and in CI.

## Dependency direction

Each crate has one job. Internal dependencies only point down
([docs/plan/phase1.md](docs/plan/phase1.md) and
[docs/plan/phase2.md](docs/plan/phase2.md), chapter 2):

| Crate | May depend on (`[dependencies]`, `[build-dependencies]`) |
| --- | --- |
| `musubi-model` | nothing internal; no I/O |
| `musubi-recurrence` | nothing internal |
| `musubi-store-sqlite` | `musubi-model` |
| `musubi-google` | `musubi-model` |
| `musubi-ical` | `musubi-model`; iCalendar and vCard codecs, pure functions |
| `musubi-dav` | `musubi-model`, `musubi-ical` |
| `musubi-engine` | `musubi-model`, `musubi-recurrence` |
| `musubi-syncd` | all of the above |
| `musubi-testkit` | `musubi-model` (`publish = false`, used only as a dev-dependency and for its own binaries) |

Rules:

- The engine knows neither SQLite nor any provider. It works against the traits
  and canonical types in `musubi-model` and gets codecs from a registry. Its tests
  may use `musubi-store-sqlite` and `musubi-testkit` as dev-dependencies, but
  never `musubi-google`, `musubi-dav` or `musubi-ical`: the path engine + adapter
  + fake server is tested in `musubi-syncd`.
- Adapters know neither the engine nor the store. `musubi-dav` uses the codecs
  of `musubi-ical`; `musubi-ical` uses only `musubi-model`.
- Only `musubi-syncd` uses `musubi-store-sqlite` and the adapters directly.
- Any other dev-dependency between workspace crates is allowed.

### How it is checked

`crates/musubi-testkit/tests/dependency_direction.rs` reads `cargo metadata` and
compares every workspace crate's internal dependencies with its `ALLOWED` and
`DEV_FORBIDDEN` tables. It runs in `cargo test --workspace`, so a violation fails
the CI `test` step, for example:

```
dependency direction violated (see CONTRIBUTING.md):
musubi-engine -> musubi-store-sqlite (normal): not allowed
```

A new crate under `crates/` fails the same test until it is added to `ALLOWED`.

The test checks direct edges only: each crate's own `[dependencies]`,
`[build-dependencies]` and `[dev-dependencies]` entries. A path through another
crate is not followed. For normal dependencies that is enough, because the
`ALLOWED` table is closed (every crate a crate may use only uses crates it may use
too); keep it closed when adding an edge. For dev-dependencies it is not: a dev
dependency of `musubi-engine` on `musubi-syncd` would pull `musubi-google` into
the engine's tests without failing the test, so review dev-dependency edges by hand.

cargo-deny does not do this check: its `bans.deny` `wrappers` cannot tell
dev-dependencies apart, and `graph.exclude-dev` would also hide the forbidden
engine → google dev-dependency and drop dev-dependencies from the licence and
advisory checks.

### Changing the rules

Change the table above, chapter 2 of the plan and the `ALLOWED` or
`DEV_FORBIDDEN` table in the test in the same pull request, and say why in its
description.

## External dependencies

- Add a dependency only with a reason in the pull request. Declare its version
  once in `[workspace.dependencies]` of the root `Cargo.toml`; crates use
  `name.workspace = true`.
- Internal path dependencies carry `version = "0.0.0"` next to `path`, because
  `deny.toml` forbids wildcard versions.
- `cargo deny check` must pass. A new licence, advisory exception or duplicate
  version (`bans.skip`) goes into `deny.toml` with a reason; an advisory
  exception also needs a review date.

## Commits and pull requests

- One topic per pull request. Conventional commit subjects (`feat(model): …`,
  `ci: …`, `docs(plan): …`).
- If an interface in `docs/plan/` turns out wrong while you implement it, fix the
  plan text in the same pull request and list the change in its description.
- No `unsafe` (the workspace forbids it), no `todo!()` or `unimplemented!()` in
  merged code.
