# musubi-syncd container image

The `Dockerfile` at the repository root builds `musubi-syncd` in release mode
with the Rust of `rust-toolchain.toml` and copies it into a Debian slim image.
CI (step `image` of `scripts/ci.sh`) builds it for amd64 and arm64 for every
commit it checks; it does not push it anywhere.

## Build

```sh
docker build --build-arg REVISION="$(git rev-parse HEAD)" -t musubi-syncd .
```

`REVISION` is required: it becomes the `org.opencontainers.image.revision`
label, and the build fails without it. For the other architecture add
`--platform linux/arm64` (or `linux/amd64`): it is cross-compiled, so the
building machine needs no emulation.

## Published image

No image is published yet; build it yourself. The workflow that would do it is
`docs/ops/publish-image.yml`. It is not active, because GitHub runs only what is
in `.github/workflows`. To turn it on:

1. Move the file to `.github/workflows/publish-image.yml` on `main`.
2. Run it by hand from the Actions page, on `main`, for a commit whose CI passed.
   It pushes `ghcr.io/<owner>/<repository>/musubi-syncd:<full commit>` for amd64
   and arm64, then starts the [Compose](#compose) example with it on both.
3. A new package is private. Make it public in its settings on GitHub.

There is no `latest` tag: name the commit, or better the digest.

## What the image expects

- **Settings**, from a file or from the environment, never from both:
  - The default command is `serve --config /etc/musubi-syncd/config.json`. The
    file format is in `crates/musubi-syncd/src/config.rs`. It holds every secret
    of the node, so mount it read-only as a file, mode `0600`, owned by the
    image user.
  - With the command `serve` alone the settings come from the
    [environment](#settings-from-the-environment).

  Never pass a secret as an argument. Nothing secret is baked into the image.
- **`data_dir` = `/data`**, a volume. The accept log defaults to
  `/data/accept-log`, so one volume holds the whole node state. Run a single
  container per volume: `musubi.lock` refuses a second node.
  Do not leave it in the container's own layer: besides being lost with the
  container, on overlayfs a commit waits for two disk flushes where on a volume
  on ext4 or XFS it mostly waits for one.
- **`listen` = `0.0.0.0:8080`**, the exposed port. See [Health](#health).
- **User** `musubi`, uid and gid `10001`. A named volume takes the image's
  `/data` ownership; a bind-mounted directory and the config file must be owned
  by `10001:10001`.
- **Environment** (optional), also with a config file: `MUSUBI_LOG` (`error` …
  `trace`, default `info`), `SENTRY_DSN`, `SENTRY_ENVIRONMENT`. The image sets `MALLOC_ARENA_MAX=2`
  and `MALLOC_MMAP_THRESHOLD_=32768`, see [Memory or CPU](#memory-or-cpu).

Minimal config for the container (see `config.rs` for the rest):

```json
{
  "listen": "0.0.0.0:8080",
  "data_dir": "/data",
  "public_url": "https://sync.example.com",
  "admin_key": "<head -c 32 /dev/urandom | base64>",
  "signing_key": "<head -c 32 /dev/urandom | base64>",
  "token_key": "<head -c 32 /dev/urandom | base64>",
  "google": { "client_id": "...", "client_secret": "..." }
}
```

## Retention

Once a day, the first time when it starts, the node removes for each tenant what
is older than `sync.retention_days` (1 to 3650, default 30; the node refuses to
start with another value): deleted items, change journal entries, resolved
conflicts, and writes that ended in a conflict or failed for good. Provider
bodies replaced by newer ones go whatever their age:

```json
"sync": { "retention_days": 30 }
```

- A client whose cursor is older gets `410 cursor_too_old` and reads everything
  again. Set the retention longer than clients stay offline.
- A deleted item with an unfinished write to the provider stays until the write
  is settled. So does a write that failed until the account signs in again.
- A write counts from when it ended at the provider, not from when it was made.
- A conflict nobody resolved is never removed.
- A run is skipped once, with the warning `pruning skipped once`, when the clock
  is behind the newest entry or more than the retention ahead of the last run.
  A node that was off that long prunes at its next run, a day later. A clock
  that is still wrong then is believed: fix it when the warning appears.
- `main.db` does not shrink; the freed space is reused. Each run logs
  `tenant pruned` with the counts at `info`.
- Backups keep what they held when they were made. A node restored from one
  prunes it at the next run.

## Run

```sh
sudo chown 10001:10001 config.json && sudo chmod 600 config.json
docker run -d --name musubi-syncd \
  -p 127.0.0.1:8080:8080 \
  -v "$PWD/config.json:/etc/musubi-syncd/config.json:ro" \
  -v musubi-data:/data \
  musubi-syncd
```

`docker stop` sends SIGTERM; the node stops taking requests, waits up to 5 s
for open ones and up to 5 s more for running work, and exits 0. Before the node
listens it exits 0 at once; the next start goes on from there.

## Settings from the environment

Without `--config` every command (`serve`, `health`, `backup`, `restore`,
`accept-outbox-loss`) reads the environment. With `--config` only the file
counts; a variable of the table that is set anyway is named in a warning at the
start.

The name is `MUSUBI_` and the name in the file in capitals, with `_` for each
dot. What a setting means and its default are in `config.rs`.

| Variable | Value |
| --- | --- |
| `MUSUBI_LISTEN` | required; `0.0.0.0:8080` in the container |
| `MUSUBI_DATA_DIR` | required; `/data` in the container |
| `MUSUBI_PUBLIC_URL` | required; `http` or `https` URL |
| `MUSUBI_ADMIN_KEY` | required, secret; at least 32 characters |
| `MUSUBI_SIGNING_KEY`, `MUSUBI_TOKEN_KEY` | required, secret; base64 of 32 bytes |
| `MUSUBI_GOOGLE_CLIENT_ID` | required |
| `MUSUBI_GOOGLE_CLIENT_SECRET` | required, secret |
| `MUSUBI_ACCEPT_LOG_DIR`, `MUSUBI_OPEN_OUTBOXES` | |
| `MUSUBI_DAV_ALLOW_PRIVATE` | `true` or `false` |
| `MUSUBI_SYNC_ACTIVE_MIN`, `_ACTIVE_MAX`, `_NORMAL_MIN`, `_NORMAL_MAX`, `_SLEEPING_MIN`, `_SLEEPING_MAX` | seconds; the two ends of an interval only together |
| `MUSUBI_SYNC_REDISCOVER_EVERY`, `MUSUBI_SYNC_REREAD_EVERY` | seconds |
| `MUSUBI_SYNC_PAGE_SIZE`, `MUSUBI_SYNC_RETENTION_DAYS` | |
| `MUSUBI_GOOGLE_AUTH_URL`, `_TOKEN_URL`, `_REVOKE_URL`, `_API_BASE`, `_TASKS_API_BASE`, `_PEOPLE_API_BASE`, `_REQUESTS_PER_MINUTE` | only for tests |
| `SENTRY_DSN` | secret; turns on error reporting |
| `SENTRY_ENVIRONMENT`, `SENTRY_RELEASE` | |
| `MUSUBI_LOG` | `off`, `error`, `warn`, `info`, `debug` or `trace` |

- A secret can come from a file instead: `MUSUBI_ADMIN_KEY_FILE` holds the path,
  and so on for the five marked secret. Prefer it: `docker inspect` shows the
  environment to everyone who may use Docker. Setting both is refused, and a file
  that group or others may read is named in a warning at the start.
- An empty variable counts as unset.
- The node refuses to start with a missing or wrong setting, and with a
  `MUSUBI_` variable it does not know. It lists all of them at once, one line
  each, by name; it never prints a value. So do not hand it the environment file
  of another service.

## Health

`GET /v1/health` needs no credential and answers `200 {"status":"ready"}` when
the stores are open, the scheduler and the delivery worker run, the accept log
takes changes, and the last writes to the databases did not fail; otherwise `503`
with the reason in `message`. Before the node listens there is no answer. It does
not say whether a provider or one account works (`GET /v1/accounts`).

The check writes nothing itself, so a full disk or a locked database shows only
once the node met it in its own work. What `message` then says decides what
helps; the cause is in the log:

- `writes to the control database fail`, `writes to the tenants' data fail`: make
  room or end what holds the lock. The node tries its work again, and the next good
  write to the same place ends the state. A tenant that could not be created is not
  tried again: that state ends when one is created, or with a restart.
- `the accept log stopped; restart the node`: a change could not be stored, and no
  more are taken until a restart, also once there is room again. Changes that were
  accepted are kept. An ended scheduler or delivery worker needs a restart too.
  Docker does not restart an unhealthy container by itself:
  `docker restart musubi-syncd`.

`musubi-syncd health` asks the node in the same container and exits 0 or 1. It
takes the settings the same way as `serve`: give it the same `--config`, or none.

The image has no `HEALTHCHECK` of its own, because the command depends on where
the settings are. Docker only marks an unhealthy container; Swarm replaces it, so
give a node with much data a `start_period` longer than its start.

## Compose

`docs/ops/compose.yaml` is a complete service for one small server, with the
settings from the environment and the secrets from files. Make the secrets once,
beside the file, readable by the image user only:

```sh
mkdir -m 0700 secrets
for s in admin_key signing_key token_key; do head -c 32 /dev/urandom | base64 > secrets/$s; done
printf %s '<client secret from Google>' > secrets/google_client_secret
sudo chown -R 10001:10001 secrets && sudo chmod 0400 secrets/*
export MUSUBI_SYNCD_IMAGE=musubi-syncd SYNC_PUBLIC_URL=https://sync.example.com GOOGLE_CLIENT_ID=...
docker compose up --detach --wait
```

Keep a copy of `token_key` with the backups: without it the stored accounts
cannot be opened. An app in the same Compose project reaches the node at
`http://musubi-syncd:8080` and can wait for it with
`depends_on: { musubi-syncd: { condition: service_healthy } }`.

- **One replica.** The node owns its volume; a second one refuses to start. In
  Swarm also set `update_config: { order: stop-first }`.
- **Stop time 30 s.** A clean stop takes up to 10 s, which is also when Docker
  kills by default.
- **Memory limit 512 MB.** The most measured is 217 to 240 MiB, with 256
  accounts (`docs/research/perf-baseline-2026-12.md`); the rest is room for
  the page cache and an import. It is an estimate, not a measured limit.

## Many tenants

The node keeps the outboxes of the last tenants that wrote open, about 6 file descriptors each. How
many follows from the soft limit of open files: 64 with 1024 files, 1024 (the most) from about 7,700.
Start a container for more than 64 tenants with `--ulimit nofile=65536:65536`, or set `open_outboxes`
in `config.json`. Tenants beyond the number work too; their outbox is opened for each write.

With a limit below 1947 the node warns at the start (`the open-files limit has no room for the
outboxes kept open`): it still keeps 64 open, and with many busy tenants it can run out of files.

A closed outbox keeps its `outbox.db-wal`, and a closed tenant its `main.db-wal`. They hold changes the
`.db` file does not have yet: copy, move or put back the two together, also with the node stopped.
Plan disk space for these files:

- A closed tenant keeps at most 256 KB of changes in `main.db-wal`, plus a `main.db-shm` of 32 KB; one
  with more is moved into `main.db` and removed when the tenant is closed. On ext4 and XFS the file
  also holds room for the next changes, so it is up to 512 KB long. The 64 tenants that stay open keep
  up to 8 MB each, more during an import.
- A closed outbox keeps at most 256 KB, plus an `outbox.db-shm` of 32 KB. While the node is busy, up to
  nine more than `open_outboxes` stay open until it has time to shorten their files. When more wait,
  or a reader holds the file at that moment, the file keeps its size (up to about 4 MB) until the next
  time the outbox is closed or the accept log rotates (hourly, sooner after 64 MB).
- An open outbox that is written a lot keeps about 4 MB until the rotation.
- On ext4 and XFS the accept log keeps up to 1 MB of zeros behind its last record while the node runs.
  They are cut off when it stops, after a kill at the next start.

Measured for the outboxes with 512 tenants and 64 open outboxes: at most 148 MB when all write in
turn, and 357 MB when 64 of them write a lot. A higher `open_outboxes` allows about 4 MB for each busy
tenant: about 2 GB with 512 busy ones all open. On a small disk keep it low. Measured for `main.db`
with 512 tenants that write in turn: 135 MB. For small tenants these files are bigger than their
`main.db`. Plan up to about 0.3 MB for each closed tenant and 8 MB for each open one: about 3.3 GB
with 10,000 tenants.

## Backup and restore

`backup` runs next to a running node, so it goes through `docker exec`
(`--to` is a path inside the container, e.g. on a second mounted volume):

```sh
docker exec musubi-syncd musubi-syncd backup --config /etc/musubi-syncd/config.json --to /backup/<name>
```

With the settings from the environment leave `--config` out, here and in the commands below.

The node writes `/backup/<name>.partial`, syncs it, writes `backup-complete.json` as its last file
and renames the directory to `<name>`, so `<name>` is always a complete backup. A failed or killed
backup leaves `<name>.partial`, and the next backup to the same name replaces it. Never delete it
yourself while the node runs: killing `docker exec` does not stop the backup inside the node. While
one runs, a second backup and the deletion of a tenant wait, and the creation of a tenant is
refused (`409 backup_running`).

`restore` needs the node stopped: stop the container, then run a one-off
container on the same volumes with
`restore --config /etc/musubi-syncd/config.json --from /backup/<name>`. It
refuses an incomplete backup before writing anything: one without `backup-complete.json` (also
every backup made before that file existed), with a file missing or not the one written (size and
SHA-256), with a tenant
of `control.db` without data, or with a tenant directory `control.db` does not name.

Restoring into a new volume, copy the old volume's `accept-log` directory into it first. Without it a
retry with the `Idempotency-Key` of a change accepted after the backup is a new change, and a create
that was already delivered is made twice (`docs/ops/pilot-a.md` section 10.1, steps 7 and 10).

A tenant whose `outbox.db` is missing is refused (`500 tenant_damaged`) while the others run on, also
when its `-wal` or `-shm` is still there. A node without `control.db` but with its `-wal` or `-shm` does
not start. Do not delete those files: with the original file put back they belong to it. If the
file cannot be put back, either restore, or give up the tenant's undelivered changes with a one-off
container and the node stopped: `accept-outbox-loss --config /etc/musubi-syncd/config.json --tenant
<id>` (`docs/ops/pilot-a.md` section 9.4).

## Memory or CPU

`MALLOC_ARENA_MAX=2` and `MALLOC_MMAP_THRESHOLD_=32768` give the memory of closed tenants back to the
system. They suit a small server; set both as well when the node runs without the image. A large
server gains CPU by leaving them out. Measured under a full load of changes, without them:

| | CPU | Largest anonymous memory |
| --- | --- | --- |
| 2 cores | 7 % less | 110 MiB instead of 94 |
| 20 cores | 14 % less | 191 MiB instead of 93 |

The p99 latency was the same. Without them the memory also grows as closed tenants are opened again:
on 20 cores 64 accounts went from 50 to 203 MiB in 5 rounds of polls, and were still growing.

To leave them out, name both without a value and do not have them set in the calling shell:
`docker run -e MALLOC_ARENA_MAX -e MALLOC_MMAP_THRESHOLD_ ...`.
