# musubi-syncd container image

The `Dockerfile` at the repository root builds `musubi-syncd` in release mode
with the Rust of `rust-toolchain.toml` and copies it into a Debian slim image.
CI (step `image` of `scripts/ci.sh`) builds it for every commit it checks; it
does not push it anywhere.

## Build

```sh
docker build --build-arg REVISION="$(git rev-parse HEAD)" -t musubi-syncd .
```

`REVISION` is required: it becomes the `org.opencontainers.image.revision`
label, and the build fails without it.

## What the image expects

- **Config file** at `/etc/musubi-syncd/config.json` (the default command is
  `serve --config /etc/musubi-syncd/config.json`). The file format is in
  `crates/musubi-syncd/src/config.rs`. It holds every secret of the node, so
  mount it read-only as a file, mode `0600`, owned by the image user; never
  pass its values as environment variables or arguments. Nothing secret is
  baked into the image.
- **`data_dir` = `/data`**, a volume. The accept log defaults to
  `/data/accept-log`, so one volume holds the whole node state. Run a single
  container per volume: `musubi.lock` refuses a second node.
  Do not leave it in the container's own layer: besides being lost with the
  container, on overlayfs a commit waits for two disk flushes where on a volume
  on ext4 or XFS it mostly waits for one.
- **`listen` = `0.0.0.0:8080`**, the exposed port. There is no health route;
  any HTTP answer (e.g. `401` from `GET /v1/collections`) shows the node is up.
- **User** `musubi`, uid and gid `10001`. A named volume takes the image's
  `/data` ownership; a bind-mounted directory and the config file must be owned
  by `10001:10001`.
- **Environment** (optional): `MUSUBI_LOG` (`error` … `trace`, default `info`),
  `SENTRY_DSN`, `SENTRY_ENVIRONMENT`. The image sets `MALLOC_ARENA_MAX=2`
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

## Google permissions

A sign-in asks Google for the permissions in `google.scopes`. Set it when the Google Cloud project
behind the client id allows fewer or other ones than the default. The names are Google's full ones;
the node refuses to start with one it does not know, with an empty list, and with a list whose
calendar permissions allow only half of what the node does:

```json
"google": {
  "client_id": "...",
  "client_secret": "...",
  "scopes": [
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/calendar.calendarlist",
    "https://www.googleapis.com/auth/tasks"
  ]
}
```

| Kind | Permissions under `https://www.googleapis.com/auth/` | Default |
| --- | --- | --- |
| Calendars | `calendar.events`, and one of `calendar.readonly`, `calendar.calendarlist`, `calendar.calendarlist.readonly` to list them | `calendar.events`, `calendar.readonly` |
| Tasks | `tasks` | `tasks` |
| Contacts | `contacts` | `contacts` |

- `openid` is always asked too and is not listed: it tells which Google account signed in.
- `calendar.calendars` is accepted, but the node uses nothing it allows.
- A kind without its permission, left out here or unticked by the user, is not an error: the account
  works and names the kind in `missing` (`GET /v1/accounts/{id}`).
- A change needs a restart and reaches an account at its next consent. To add a permission to a
  connected account, send the request its `reconsent` names and let the user consent; the account,
  its collections and its items keep their ids. Until then it works as before.
- A permission removed from the list is no longer asked for, but Google keeps what a user granted
  the same client before (`include_granted_scopes`). Only removing the access takes it back.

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
for open ones and exits 0.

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
