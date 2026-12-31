# Pilot A runbook

How to run `musubi-syncd` for musubi-sync Pilot A: the Dokploy application, its secrets, the public
and private routes, the Google and Apple credentials, deploys, backups, and how to stop. The plan
is `docs/plan/pilot-a.md` (task A2, entry gates E3, E4 and E9); the image is described in
`docs/ops/container.md`; the accepted limits are in `docs/research/pilot-a/shortcuts.md`.

**Pilot A runs without backups** since the owner's decision of 2026-12-23 (plan 2.3). What is marked "not used by
Pilot A" below stays for the first user other than the owner, before whom backups are a gate.

## 0. Names used below

| Placeholder | Meaning |
| --- | --- |
| `sync.example.com` | the dedicated public subdomain of the node (not the Musubi API host) |
| `$APP` | the Dokploy **App Name** of the application (Dokploy generates it, e.g. `musubi-pilot-a-xxxxxx`); it is the Swarm service name and the node's DNS name on `dokploy-network` |
| `$HOST` | the pilot host (the Dokploy server) as reached over SSH |
| "Musubi" | the S3 destination in Dokploy (Hetzner Object Storage, bucket `musubi`) that receives the backups; not used by Pilot A |
| `/etc/musubi-pilot-a/` | directory on `$HOST` holding the node's config file, root-owned `0700` |

Every command marked *on `$HOST`* runs as root on the pilot host. No secret is ever passed as a
command argument: credentials go through `0600` files (`curl --header @file`, `--data @file`).

## 1. Host prerequisites

1. The filesystem of Docker's volume directory is ext4, XFS, or btrfs with `nodatacow`
   (`docs/research/phase3/powerloss.md` section 6). On `$HOST`:
   ```sh
   findmnt -no FSTYPE,OPTIONS -T /var/lib/docker/volumes
   ```
2. Tailscale runs on `$HOST` (for the private API, section 6.2).
3. DNS: an `A`/`AAAA` record for `sync.example.com` points at `$HOST`'s public address.

## 2. Secrets and the config file

The node reads one JSON file (`crates/musubi-syncd/src/config.rs`, `deny_unknown_fields`). It
holds every secret of the node. It is a host file bind-mounted into the container, owned by the
image user `10001:10001`, mode `0600`.

Not a Dokploy **File Mount**: Dokploy keeps a file mount's content in its own database and writes
it to `/etc/dokploy/applications/$APP/files/` with default ownership and mode (verified in
Dokploy's `packages/server/src/utils/docker/utils.ts`, `generateFileMounts` and `createFile`, at
commit `740b8c1`), so the secrets would sit in a second place and the file would be root-owned and
unreadable to uid `10001` under `0600`.

On `$HOST`:

```sh
install -d -m 0700 /etc/musubi-pilot-a
umask 077
for k in admin_key signing_key token_key; do head -c 32 /dev/urandom | base64 > /etc/musubi-pilot-a/$k; done
```

Write `/etc/musubi-pilot-a/config.json` with an editor (values pasted from the key files and from
the OAuth client of section 3; never through `echo` on a command line):

```json
{
  "listen": "0.0.0.0:8080",
  "data_dir": "/data",
  "public_url": "https://sync.example.com",
  "admin_key": "<contents of admin_key>",
  "signing_key": "<contents of signing_key>",
  "token_key": "<contents of token_key>",
  "google": { "client_id": "<client id>", "client_secret": "<client secret>" },
  "sentry": { "release": "musubi-syncd@<pinned commit>" }
}
```

- `listen` is `0.0.0.0:8080`: Traefik reaches the node over `dokploy-network`. No host port is
  published (section 5).
- `public_url` makes the OAuth redirect `<public_url>/v1/oauth/google/callback` and the Google
  push address `<public_url>/v1/webhooks/google` (`crates/musubi-syncd/src/lib.rs`, `App::open`).
- `sentry.release` is set to the pinned commit on every deploy (section 7), so Rustrak groups
  follow the deployed code (plan section 5). DSN and environment come from the environment
  (section 5.3).
- `admin_key` needs at least 32 characters and must not start with `mk_` or `mt1.`
  (`Config::check`).

Then:

```sh
chown 10001:10001 /etc/musubi-pilot-a/config.json
chmod 0600 /etc/musubi-pilot-a/config.json
rm /etc/musubi-pilot-a/admin_key /etc/musubi-pilot-a/signing_key /etc/musubi-pilot-a/token_key
# Header files for the API calls below; root-only.
# python3, not jq: a stock Ubuntu host has python3 but no jq.
(umask 077; python3 -c 'import json; print("Authorization: Bearer " + json.load(open("/etc/musubi-pilot-a/config.json"))["admin_key"])' > /etc/musubi-pilot-a/admin.h)
```

**Keys apart from backups (E4).** Store a copy of `config.json` in the owner's password manager.
It must never go into the bucket of the backups: a backup holds tokens sealed with `token_key`, so the
backup and the key together expose the accounts, and a backup without `token_key` cannot use its
tokens after a restore. The key that decrypts the backups is a separate item there (section 9.2).

## 3. Google OAuth client

A separate client for musubi-sync, not Musubi's (plan Q5). In the Google Cloud console, in a
project used only for musubi-sync:

1. **APIs & Services → Library**: enable *Google Calendar API*, *Google Tasks API*, *People API*.
2. **Google Auth Platform → Branding**: app name (e.g. "musubi-sync pilot"), support and developer
   contact address of the owner.
3. **Google Auth Platform → Data access**: add the scopes the node asks for. They are defined in
   `crates/musubi-syncd/src/scopes.rs` (`google.scopes` in the config changes them): `openid`,
   `https://www.googleapis.com/auth/calendar.readonly`,
   `https://www.googleapis.com/auth/calendar.events`, `https://www.googleapis.com/auth/tasks`,
   `https://www.googleapis.com/auth/contacts`. The node asks for `access_type=offline` and
   `prompt=consent` (same file), so every connect returns a refresh token.
4. **Google Auth Platform → Clients → Create client**: type *Web application*; *Authorized
   redirect URIs*: `https://sync.example.com/v1/oauth/google/callback` (exactly
   `<public_url>/v1/oauth/google/callback`). Copy the client id and secret into `config.json`.
5. **Google Auth Platform → Audience**: user type *External*, **Publish app** → publishing status
   *In production*. Do not submit for verification. A client in *Testing* issues refresh tokens
   that expire after 7 days, which would break the pilot every week.
6. The owner is the only user. An unverified app in production shows Google's "Google hasn't
   verified this app" screen; the owner continues through *Advanced*. Nobody else can connect an
   account to this node: the callback accepts only a `state` created by `POST /v1/accounts`
   (`oauth.rs`, `callback`), which needs a tenant admin key.

## 4. Apple app-specific password

1. At account.apple.com → *Sign-In and Security* → *App-Specific Passwords*, create one named
   `musubi-pilot-a`. Two-factor authentication must be on.
2. Keep it only in the password manager and, for the connect call (section 8), in a `0600` file
   that is deleted afterwards. The node seals it with `token_key` and never logs or returns it
   (`crates/musubi-syncd/src/dav.rs`).

## 5. The Dokploy application

One application in its own Dokploy project, not part of Musubi's compose stack (plan Q2).

### 5.1 Source and build

- **Provider**: GitHub, repository `f-tuma/musubi-sync`, branch `deploy/pilot-a` (section 7 pins
  it). **Autodeploy off.**
- **Build type**: Dockerfile, path `Dockerfile`, context `.`.
- **Build-time arguments** (Environment tab): `REVISION=<pinned commit, 40 hex>`. Dokploy passes
  each as `--build-arg` (`packages/server/src/utils/builders/docker-file.ts`); the Dockerfile
  refuses to build without it.
- Dokploy tags the image `$APP` (`:latest`) on the host. No registry is used.

### 5.2 Mounts (Advanced → Volumes/Mounts)

| Type | Source | Mount path |
| --- | --- | --- |
| Volume | `musubi-pilot-data` | `/data` |
| Volume (not used by Pilot A) | `musubi-pilot-backup` | `/backup` |
| Volume (not used by Pilot A) | `musubi-pilot-offsite` | `/offsite` |
| Bind | `/etc/musubi-pilot-a/config.json` | `/etc/musubi-syncd/config.json` |

`/data` holds `control.db`, `tenants/`, `musubi.lock` and the accept log (`/data/accept-log`). A
new named volume takes the image's `/data` (uid `10001`, mode `0700`). The image has no `/backup`,
so the backup volume starts root-owned: create both backup volumes before the deploy that mounts them
(section 9.3 step 2).

Dokploy bind mounts have no read-only flag; the node never writes its config file.

### 5.3 Environment (runtime)

```
SENTRY_DSN=<DSN of the Rustrak project for the pilot>
SENTRY_ENVIRONMENT=pilot-a
MUSUBI_LOG=info
```

`SENTRY_DSN` overrides `sentry.dsn` of the config file, an empty value counts as unset;
`SENTRY_ENVIRONMENT` is the environment when the config has none (`config.rs` module docs,
`report.rs`). Rustrak accepts the Sentry protocol, so the DSN is the one Rustrak shows for the
project. The DSN is a secret of the reporting project only; if it should not live in Dokploy's
database, put it in `sentry.dsn` of `config.json` instead and leave `SENTRY_DSN` unset.

### 5.4 Single replica, stop before start (Advanced)

- **Cluster settings → Replicas**: `1`.
- **Ports**: none. The node is reached only through Traefik and the tailnet bridge (section 6).
- **Swarm settings → Update Config**:
  ```json
  { "Parallelism": 1, "Order": "stop-first", "FailureAction": "pause", "Monitor": 10000000000 }
  ```
- **Swarm settings → Rollback Config**:
  ```json
  { "Parallelism": 1, "Order": "stop-first" }
  ```

Dokploy's defaults are `"Order": "start-first"` for both (verified in
`packages/server/src/utils/docker/utils.ts`, `generateConfigContainer`). With `start-first` the
new task starts while the old one still holds `/data/musubi.lock` and the accept log's `.lock`; it
is refused (`AcceptLogError::Locked`, see `shortcuts.md` section 3) and Swarm would roll back or
loop. `stop-first` stops the old task first. `FailureAction: pause` leaves a failed update stopped
for a person to look at instead of starting the previous image behind their back.

A stop (`docker service scale $APP=0`, which is what Dokploy's **Stop** runs, verified in
`stopService` of the same file) sends SIGTERM; the node stops taking requests, waits up to 5 s for
open ones and exits 0 (`crates/musubi-syncd/src/main.rs`, `GRACE`), inside Swarm's default 10 s
stop grace period.

## 6. Routes

`syncd` has one listener. Every `/v1` route except the OAuth callback and the Google webhook needs
a bearer credential (`crates/musubi-syncd/src/lib.rs` module docs); the proxy additionally keeps
all of them off the internet.

### 6.1 Public: two paths on `sync.example.com`

In Dokploy **Domains**, two entries:

| Host | Path | Internal Path | Strip Path | Container Port | HTTPS | Certificate |
| --- | --- | --- | --- | --- | --- | --- |
| `sync.example.com` | `/v1/oauth/google/callback` | `/` | off | `8080` | on | Let's Encrypt |
| `sync.example.com` | `/v1/webhooks/google` | `/` | off | `8080` | on | Let's Encrypt |

Dokploy writes one Traefik file-provider config per application
(`/etc/dokploy/traefik/dynamic/$APP.yml`). For these two domains it is:

```yaml
http:
  routers:
    $APP-router-1:
      rule: Host(`sync.example.com`) && PathPrefix(`/v1/oauth/google/callback`)
      service: $APP-service-1
      middlewares: [redirect-to-https]
      entryPoints: [web]
    $APP-router-websecure-1:
      rule: Host(`sync.example.com`) && PathPrefix(`/v1/oauth/google/callback`)
      service: $APP-service-1
      middlewares: []
      entryPoints: [websecure]
      tls: { certResolver: letsencrypt }
    $APP-router-2:
      rule: Host(`sync.example.com`) && PathPrefix(`/v1/webhooks/google`)
      service: $APP-service-2
      middlewares: [redirect-to-https]
      entryPoints: [web]
    $APP-router-websecure-2:
      rule: Host(`sync.example.com`) && PathPrefix(`/v1/webhooks/google`)
      service: $APP-service-2
      middlewares: []
      entryPoints: [websecure]
      tls: { certResolver: letsencrypt }
  services:
    $APP-service-1:
      loadBalancer: { servers: [{ url: "http://$APP:8080" }], passHostHeader: true }
    $APP-service-2:
      loadBalancer: { servers: [{ url: "http://$APP:8080" }], passHostHeader: true }
```

What was verified, and where:

- **Verified in Dokploy's source** (`packages/server/src/utils/traefik/domain.ts`,
  `createRouterConfig`, and `application.ts`, `createServiceConfig`, at commit `740b8c1`): a domain
  with a path other than `/` becomes `Host(...) && PathPrefix(<path>)`; HTTPS adds a `web` router
  with only `redirect-to-https` and a `websecure` router with the Let's Encrypt resolver; Strip
  Path off and Internal Path `/` add no path middleware; the service URL is
  `http://<appName>:<container port>`. The numbers `-1`/`-2` are Dokploy's per-domain
  `uniqueConfigKey` and differ on a real install; read the generated file in Dokploy
  (Advanced → Traefik, bottom) after adding the domains.
- **Verified in Traefik's documentation** (routing rules and priority): `PathPrefix` is a plain
  string prefix, so it also matches e.g. `/v1/webhooks/googleX` or
  `/v1/oauth/google/callback/x`. No `syncd` route starts with either path except the route itself
  (`lib.rs`, `router`), so such requests reach the node's fallback and get `404`; the allow-list
  is as tight as an exact `Path`. A request for any other path on `sync.example.com` matches no
  router and Traefik answers `404` without reaching the node.
- **Not verified on the pilot host**: that no other router on the Dokploy instance (a wildcard
  host or a catch-all of another application) matches `sync.example.com`. Check with the probes
  below after every proxy change.

Probes, from a machine outside the tailnet:

```sh
curl -s -o /dev/null -w '%{http_code}\n' https://sync.example.com/v1/oauth/google/callback   # 400 (node: missing state)
curl -s -o /dev/null -w '%{http_code}\n' -X POST https://sync.example.com/v1/webhooks/google # 400 (node: not a channel notification)
curl -s -o /dev/null -w '%{http_code}\n' https://sync.example.com/v1/collections            # 404 (Traefik, never 401)
curl -s -o /dev/null -w '%{http_code}\n' https://sync.example.com/v1/admin/tenants          # 404 (Traefik)
```

A `401` on the last two means the API is public: stop the node (section 11, step 2) and fix the
domains first. The first probe is also the external uptime probe of E6.

### 6.2 Private: the rest of `/v1` over the tailnet

The service publishes no port. A small bridge container on `dokploy-network` (an attachable
overlay network, verified in Dokploy's `packages/server/src/setup/setup.ts`) forwards a loopback
port of `$HOST` to the service, and Tailscale serves that port to the tailnet only. On `$HOST`:

```sh
docker pull alpine/socat
docker image inspect alpine/socat --format '{{index .RepoDigests 0}}'   # record; use this digest below
docker run -d --name musubi-pilot-bridge --restart unless-stopped \
  --network dokploy-network -p 127.0.0.1:18080:8080 \
  alpine/socat@sha256:<digest> TCP-LISTEN:8080,fork,reuseaddr "TCP:$APP:8080"
tailscale serve --bg --https=8443 http://127.0.0.1:18080
```

- On `$HOST` the API is `http://127.0.0.1:18080`; on the tailnet it is
  `https://<host>.<tailnet>.ts.net:8443`; without Tailscale, `ssh -N -L 8080:127.0.0.1:18080 $HOST`
  gives `http://127.0.0.1:8080` locally.
- A port published on `127.0.0.1` is not reachable from other machines; check from outside the
  tailnet that `$HOST:18080` does not answer.
- Verified with Tailscale 1.104.5 on the pilot host: `tailscale serve status` then shows
  `https://<host>.<tailnet>.ts.net:8443 (tailnet only)` proxying to `http://127.0.0.1:18080`.

Below, `API=http://127.0.0.1:18080` (on `$HOST`).

## 7. Deploy and pin

Each deploy is one commit of `main`, pinned three ways: the `deploy/pilot-a` branch, the image's
`org.opencontainers.image.revision` label, and the image id recorded in the pilot log.

1. Pick commit `C` on `main` and check entry gates E1 and E2 for it (plan section 5):
   ```sh
   gh run list --commit "$C" --workflow ci --json conclusion,status,url
   ```
2. **Backup before deploy** (by hand, with a name of its own; it stays on `$HOST`):
   ```sh
   cid=$(docker ps -q --filter "label=com.docker.swarm.service.name=$APP")
   docker exec "$cid" musubi-syncd backup --config /etc/musubi-syncd/config.json --to "/backup/pre-deploy-$C"
   ```
   (skip on the very first deploy). Pilot A has no `/backup`: there use the block of
   `pilot-a-redeploy.md` section 9.1 instead; its last line is the copy's directory, `$B` below. Go on
   only when `backup` printed `{"tenants": N}` with the expected `N`. Note whether the schema changes between the running commit
   `R` and `C`: `git diff --stat "$R" "$C" -- crates/musubi-store-sqlite/src/schema.rs`.
   If `C` brings `MAIN_V6` and `R` does not, first pause the writes (section 11 step 1), and start
   the backup only an hour after the last one ended: the older binary did not store which versions
   its writes replaced, so a listing that lags behind them could still move their state back.
3. Point the branch at `C` (from a clone of the repository):
   ```sh
   git push --force-with-lease origin "$C:refs/heads/deploy/pilot-a"
   ```
4. In Dokploy: set the build argument `REVISION=$C`; set `sentry.release` in
   `/etc/musubi-pilot-a/config.json` to `musubi-syncd@$C`; press **Deploy**.
5. Check, on `$HOST`:
   ```sh
   docker service ps "$APP" --no-trunc                       # one Running task, the previous one Shutdown
   cid=$(docker ps -q --filter "label=com.docker.swarm.service.name=$APP")
   docker inspect "$cid" --format '{{.Image}}'               # image id: record in the pilot log
   docker image inspect "$APP" --format '{{index .Config.Labels "org.opencontainers.image.revision"}}'  # must equal $C
   docker logs "$cid" 2>&1 | grep 'listening on'
   curl -s -o /dev/null -w '%{http_code}\n' "$API/v1/collections"   # 401: node up, API needs a key
   curl -sS -o /dev/null -w '%{http_code}\n' -H @/etc/musubi-pilot-a/tenant.h "$API/v1/collections"   # 200: the tenant is open
   docker logs "$cid" 2>&1 | grep 'tenant not opened'       # prints nothing
   ```
   `listening on` and the `401` also come from a node that refuses the tenant. The `200` with its key is
   what shows that it is open, on every version. On the very first deploy there is no tenant yet: run
   that check after section 8.
6. Record in the pilot log: `C`, the CI run link, the image id, the time, the reason (plan
   section 6: only P0 and P1 fixes change the deployed digest).

**Rolling back a deploy** to the previous commit `R`: repeat steps 3 to 5 with `R`. If the schema
changed between `R` and `C`, the older binary refuses the newer files (`SchemaTooNew`,
`crates/musubi-store-sqlite/src/schema.rs`) and leaves them unchanged. What that looks like depends on the
file:

| Newer file | The older node |
| --- | --- |
| `control.db` | does not start: the task stops with `schema version … is newer than supported …` |
| `outbox.db` of any tenant | does not start, the same way |
| `main.db` of a tenant | **starts and looks healthy**: `listening on` and the `401` of step 5 are there, the other tenants run. This tenant is neither read, written nor synced: its requests answer `500 tenant_too_new`, and the log and Sentry have one error `tenant not opened` for it at each start. Its jobs keep retrying, each time with a warning `job failed; retrying` in the log. Builds without `tenant_too_new` answer `500 internal` and log `replaying accepted mutations` instead |

In each case restore
the backup of step 2 by section 10.1, steps 5 to 10: `pre-deploy-$C`, or in Pilot A `$B/data`. Its step 8
deploys `R` on the restored volume, and step 10 says what clients see of the mutations accepted after that
backup. The column `mutations.edits` of `outbox.db` (`OUTBOX_V4`) and the tables `settled_deliveries`
(`MAIN_V7`), `pending_exceptions` (`MAIN_V8`) and `refused_deliveries` (`MAIN_V9`) of `main.db` are such changes: they only add, but the first
start of the newer node raises the file's version, so from then on going back needs that backup.

## 8. Tenant and accounts

On `$HOST`, with `umask 077` and the header file of section 2:

```sh
curl -sS -X POST -H @/etc/musubi-pilot-a/admin.h "$API/v1/admin/tenants"          # {"id": "<tenant>"}
printf '{"scope":"admin"}' > /tmp/scope.json
curl -sS -X POST -H @/etc/musubi-pilot-a/admin.h -H 'Content-Type: application/json' \
  --data @/tmp/scope.json "$API/v1/admin/tenants/$TENANT/keys"                     # {"key": "mk_…", "id": …}
```

Put the key into a header file (`Authorization: Bearer mk_…`) with an editor,
`/etc/musubi-pilot-a/tenant.h`, mode `0600`. The verifier and canary (A4, A6) get their own keys
(`"scope":"read"` for the verifier).

- **Google**: `printf '{"provider":"google"}' > /tmp/g.json` and
  `curl -sS -X POST -H @/etc/musubi-pilot-a/tenant.h -H 'Content-Type: application/json' --data @/tmp/g.json "$API/v1/accounts"`
  answers `authorization_url`; open it within 10 minutes as the account owner. The browser lands on
  `https://sync.example.com/v1/oauth/google/callback`, which answers the new account as JSON.
- **iCloud**: write `{"profile":"icloud","username":"<Apple ID>","password":"<app-specific password>"}`
  into `/tmp/icloud.json` (mode `0600`, editor), then
  `curl -sS -X POST -H @/etc/musubi-pilot-a/tenant.h -H 'Content-Type: application/json' --data @/tmp/icloud.json "$API/v1/accounts/dav"`
  and `shred -u /tmp/icloud.json`. Discovery runs inside the request (up to 20 s).
- State: `curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/accounts/$ACCOUNT"` (expect
  `active`).

Switching from the test accounts to the real ones (plan section 8, order): a reconnect refuses a
different account subject (`oauth.rs`, `dav.rs`), so the real accounts are connected as new
accounts, preferably into a new tenant so the verifier's counts start clean.

## 9. Daily backup (E4)

**Not used by Pilot A** since the owner's decision of 2026-12-23 (plan 2.3); kept for the first user other than
him, before whom backups are a gate. Section 9.4 on a missing or
empty `outbox.db` applies to Pilot A too, with options 1 and 3; option 2 needs a backup.

Three steps a day, all UTC, each checked by the next one:

| When | Who | What |
| --- | --- | --- |
| 03:30 | `musubi-pilot-backup.timer`, `backup.sh make` | the node writes a complete backup to `/backup/<day>`; it is encrypted and put into the volume `musubi-pilot-offsite` as `<day>.tar.age` |
| 04:30 | Dokploy volume backup | archives `musubi-pilot-offsite` to the S3 destination "Musubi", keeps the archives of its newest 14 runs (section 9.5) |
| 05:15 | `musubi-pilot-backup-verify.timer`, `backup.sh verify` | reads the newest archive back from S3 and compares it with the day's file by SHA-256, checks that at most 14 are kept, records the day |
| 06:05 | `monitor.py` (section 12) | an `error` check-in when the recorded day is not today |

The script is `scripts/pilot-a/backup.sh`; its comments say what each step guarantees. Dokploy never
sees the live volume `musubi-pilot-data`: a `tar` of an open SQLite database is not a backup.

### 9.1 What Dokploy's volume backup does

Read in Dokploy's source at the host's version, v0.31.13 (commit `3a4b5ae`),
`packages/server/src/utils/volume-backups/`:

- With **Turn Off Container** off, the container keeps running. With it on, the service is scaled to
  0 for the time of the backup, so it stays off.
- It runs `tar` over the whole volume and accepts "file changed as we read it" (exit 1). It checks
  no content and has no hook before the archive. That is why the volume holds only one finished,
  encrypted file, which appears by a hard link and is never written in place.
- The object is `<prefix>/$APP/musubi-pilot-offsite-<ISO time>.tar`. After an upload it deletes all
  but the newest *Keep Latest* objects of that name, so it counts runs, not days (section 9.5). An
  error of that deletion is only logged by Dokploy, so `verify` counts them.
- A failed run is an error in Dokploy's deployment list, with a notification only if one is set up
  for volume backups. A run that never started is reported by nobody. `verify` notices both.
- If `make` fails, Dokploy archives the previous day's file again. It is a complete backup, but not
  a fresh one: `verify` fails and the monitor alerts the same morning.

Disk use on `$HOST` is bounded: 3 dated backups in `musubi-pilot-backup`, one encrypted file in
`musubi-pilot-offsite`, for a moment a second one, and Dokploy's temporary archive.

### 9.2 What a backup contains

`control.db`, `main.db` and `outbox.db` of every tenant, and `backup-complete.json`, written last,
with the size and SHA-256 of every file.

| Content | In the backup |
| --- | --- |
| Google refresh and access tokens, the Apple ID with its app-specific password | sealed with AES-256-GCM under `token_key` of `config.json` |
| API keys (`mk_…`) | only their hashes |
| Google push channel tokens | in clear; they can only trigger a sync |
| PKCE verifiers of open logins | in clear; useless without the code and the client secret, valid 10 minutes |
| **calendar, tasks, contacts and undelivered changes** | **in clear** |
| `config.json` (`admin_key`, `signing_key`, `token_key`, client secret, DSN) | not in the backup |

Because of the personal data, `make` encrypts the backup with [age](https://age-encryption.org) to
the owner's public key before Dokploy can see it. The host knows only the public key and cannot read
its own archives.

- The **private key** is made on the owner's computer and kept only in the password manager, never on
  `$HOST` or in the bucket. Without it no S3 archive can be read; losing it loses all of them.
- `config.json` is a separate item in the password manager (section 2) and never goes into the
  bucket. A full restore needs both: the age key opens the archive, `token_key` opens the tokens in
  it.

### 9.3 Installation

Needs one redeploy (step 3), the `/backup` and `/offsite` mounts. The image must be one whose
backups have `backup-complete.json`.

1. **On the owner's computer** (`age` 1.0 or newer): `(umask 077; age-keygen -pq=false -o musubi-pilot-age.key)`.
   Current versions make post-quantum keys (`age1pq…`) by default, which the `age` 1.0.0 of the host
   refuses; a version that does not know `-pq` makes the right key without it. Store the whole file in
   the password manager as its own item, note the `age1…` public key, and delete the file (`shred -u`).
2. **On `$HOST`**, packages and volumes:
   ```sh
   apt-get install -y age rclone
   docker volume create musubi-pilot-backup
   docker volume create musubi-pilot-offsite
   docker run --rm -v musubi-pilot-backup:/backup debian:trixie-slim sh -c 'chown 10001:10001 /backup && chmod 0700 /backup'
   docker run --rm -v musubi-pilot-offsite:/offsite debian:trixie-slim chmod 0700 /offsite
   ```
3. **In Dokploy**, application → Advanced → Volumes: add the two volume mounts of section 5.2, then
   deploy (section 7). `/offsite` is mounted only because Dokploy offers a volume backup just for
   volumes of the application; it stays root-owned and the node cannot read or write it.
4. **A read-only S3 key for `verify`.** A Hetzner key can by default read and write every bucket of
   its project ([S3 credentials](https://docs.hetzner.com/storage/object-storage/faq/s3-credentials/)),
   so do not copy Dokploy's key to the host. Create a key in *another* Hetzner project and allow it
   only this prefix with a policy on the bucket `musubi`:
   ```json
   {
     "Version": "2012-10-17",
     "Statement": [
       { "Effect": "Allow", "Principal": { "AWS": "arn:aws:iam:::user/p<project id of the key>:<access key>" },
         "Action": "s3:ListBucket", "Resource": "arn:aws:s3:::musubi",
         "Condition": { "StringLike": { "s3:prefix": "pilot-a/*" } } },
       { "Effect": "Allow", "Principal": { "AWS": "arn:aws:iam:::user/p<project id of the key>:<access key>" },
         "Action": "s3:GetObject", "Resource": "arn:aws:s3:::musubi/pilot-a/*" }
     ]
   }
   ```
   Setting a policy replaces the whole existing one: read it first (`aws s3api get-bucket-policy`)
   and merge. This policy has not been tried against Hetzner yet; step 7 tests it.
5. **On `$HOST`**, with `umask 077` and an editor:
   ```sh
   # /etc/musubi-pilot-a/backup.env
   APP=<App Name>
   RECIPIENT=<age1… public key>
   S3=pilot:musubi/pilot-a/<App Name>
   ```
   ```ini
   # /etc/musubi-pilot-a/rclone.conf
   [pilot]
   type = s3
   provider = Other
   access_key_id = <read-only key>
   secret_access_key = <its secret>
   endpoint = https://<location>.your-objectstorage.com
   region = <location>
   no_check_bucket = true
   ```
6. **The script and its units.** From a checkout of the deployed commit:
   ```sh
   install -d -m 0700 /var/lib/musubi-pilot
   install -m 0700 scripts/pilot-a/backup.sh /usr/local/sbin/musubi-pilot-backup
   install -m 0700 scripts/pilot-a/monitor.py /usr/local/sbin/musubi-pilot-monitor   # only after step 7
   ```
   `/etc/systemd/system/musubi-pilot-backup.service`, and the same as
   `musubi-pilot-backup-verify.service` with `verify` instead of `make`:
   ```ini
   [Unit]
   Description=Pilot A backup of musubi-syncd (make)
   [Service]
   Type=oneshot
   ExecStart=/usr/local/sbin/musubi-pilot-backup make
   ```
   `/etc/systemd/system/musubi-pilot-backup.timer`, and the same as
   `musubi-pilot-backup-verify.timer` with `05:15:00`:
   ```ini
   [Unit]
   Description=Daily Pilot A backup of musubi-syncd (make)
   [Timer]
   OnCalendar=*-*-* 03:30:00 UTC
   Persistent=true
   [Install]
   WantedBy=timers.target
   ```
7. **First run by hand**, in this order, so Dokploy never archives an empty volume:
   ```sh
   systemctl daemon-reload
   systemctl start musubi-pilot-backup.service && journalctl -u musubi-pilot-backup -n 20
   ```
   Then in Dokploy, application → **Volume Backups** → create:

   | Setting | Value |
   | --- | --- |
   | Volume | `musubi-pilot-offsite` |
   | Destination | `Musubi` |
   | Prefix | `pilot-a` |
   | Schedule | `30 4 * * *` (Dokploy's container runs in UTC) |
   | Keep Latest | `14` (runs, not days: section 9.5) |
   | Turn Off Container | off |

   Leave the destination's own encryption off: it renames the objects to `.tar.bin`, which `verify`
   does not accept, and its key sits in Dokploy's database. Press **Run** once, then on `$HOST`:
   ```sh
   systemctl start musubi-pilot-backup-verify.service && journalctl -u musubi-pilot-backup-verify -n 20
   cat /var/lib/musubi-pilot/backup-verified                  # today
   (set -a; RCLONE_CONFIG=/etc/musubi-pilot-a/rclone.conf; . /etc/musubi-pilot-a/backup.env
    echo x | rclone rcat "$S3/write-test")                    # must fail with AccessDenied
   systemctl enable --now musubi-pilot-backup.timer musubi-pilot-backup-verify.timer
   ```
   If the write test succeeds, the key is not read-only: delete the object `write-test` under
   `pilot-a/<App Name>/` in Hetzner's console, delete the key, and repeat step 4. Install the new
   `monitor.py` last, with `day1` and `"backup": "s3"` in `monitor.json` (section 12); from 06:00 UTC on it reports an
   error until a backup was verified that day.

E4 evidence: `journalctl -u musubi-pilot-backup-verify` after the first two scheduled runs, and one
drill (section 10.2).

### 9.4 When a backup fails

A failed step leaves its unit `failed` and the monitor alerts; nothing retries by itself. After
fixing the cause run the steps by hand in the same order: `make`, Dokploy's **Run**, `verify`. Press
**Run** once per fix, and only after `make` succeeded: every run pushes the oldest archive out of S3
(section 9.5). `make`
can be repeated at any time: it uses a backup the node already finished that day and waits for one
still running.

- **Never delete `/backup/<day>.partial`.** The node may still be writing it, even when the script or
  its `docker exec` died. The node replaces a leftover itself at the next backup of that name.
- **`<day> has no backup-complete.json`**: an image from before the record made it, `restore` refuses
  it. Delete that dated directory and run `make` again.
- **`<day> is not what the node wrote`**: a file of the finished backup changed or disappeared after
  the node wrote it (`make` names it). S3 still holds the older days. Check the disk
  (`journalctl -k`, SMART), rename that directory to `<day>.damaged`, run `make` again and delete it
  once `verify` passed.
- **`outbox.db is missing: …`** or **`outbox.db was lost and is empty: …`**, in the node's log and error
  reports as `tenant not opened` with the tenant's id. The
  tenant's `main.db` is there, but its `outbox.db`, which holds the undelivered changes, is missing or
  is an empty one. The node does not open that tenant: its API requests answer `500 tenant_damaged`,
  it is neither synced nor delivered to, and its accepted changes stay in the accept log, which grows
  meanwhile. The other tenants run on, but **there is no new backup of any tenant until this is
  solved**. The refusal lasts until the node starts again.

  First stop the node (`docker service scale "$APP=0"`) and copy the tenant's directory from the
  `/data` volume (`tenants/<tenant>`) aside. Then choose one, and record the choice in the pilot
  log:
  1. **The original file still exists** (moved, renamed): put it back as `outbox.db`, with its `-wal`
     file if there is one (the one still in the directory belongs to it too), owned by `10001:10001`. If an empty `outbox.db` took its place, remove that
     one with its `-wal` and `-shm` first. Nothing is lost.
  2. **Restore the whole node** from the last good backup (section 10.1, from step 5). The host still
     has the accept log, so copy it as step 7 says. The changes accepted after the backup are lost for
     every tenant; what a client sees is in step 10.
  3. **Accept the loss for this tenant only.** `<data volume>` is the one mounted at `/data`:
     ```sh
     docker run --rm -v "<data volume>:/data" \
       -v /etc/musubi-pilot-a/config.json:/etc/musubi-syncd/config.json:ro \
       "$APP" accept-outbox-loss --config /etc/musubi-syncd/config.json --tenant "<tenant>"
     ```
     It prints what was given up and refuses a tenant that lost nothing. The changes that had not
     reached the provider are gone; the accounts stay connected and every collection is read again in
     full right after the start: retries that were waiting are due at once. The ids of the lost changes answer `410 lost_in_restore`,
     and so do their idempotency keys that the accept log still has; for the others step 10 of section
     10.1 applies. An empty outbox is kept as
     `outbox.db.lost-<seconds>`, a `-wal` and `-shm` left of the lost one as the same name with `-wal` and
     `-shm`. A second loss in the same second gets `.1` after the seconds; nothing is overwritten.

  Start the node (`docker service scale "$APP=1"`) and run `make`. A tenant in this state cannot be
  deleted either; `DELETE /v1/admin/tenants/{id}` works again after one of the three. If option 3
  refuses because the accept log is behind the tenant's `main.db`, the log was lost too: the tenant can
  then be neither accepted nor deleted, and without the original file only option 2 helps.
- `pre-deploy-*` directories are not dated: neither pruned nor sent to S3. Delete them by hand after
  30 days.

### 9.5 History in S3

*Keep Latest* `14` is the archives of the newest 14 **runs**, not of 14 days. One run a day makes it
two weeks; every manual **Run** shortens it by a day, and a day on which `make` failed is a second copy
of the day before.

The key of the S3 destination sits in Dokploy's database on `$HOST` and can delete. Whoever gets root
there, or a wrong *Keep Latest*, can remove every archive. **Bucket versioning closes this, together
with a destination key that may not delete versions.** It is an owner step; the backup and every
procedure here work without it, and until it is done this risk stays. *On the owner's computer*, with
the AWS CLI and a key of the Hetzner project that owns the bucket (never on `$HOST`):

1. Turn versioning on ([Hetzner: versioning](https://docs.hetzner.com/storage/object-storage/howto-protect-objects/protect-versioning);
   the console has no switch for it). It covers the whole bucket `musubi`, so other data in it keeps
   its old versions too, and it takes a few minutes to apply:
   ```sh
   export AWS_ENDPOINT_URL=https://<location>.your-objectstorage.com
   aws s3api put-bucket-versioning --bucket musubi --versioning-configuration Status=Enabled
   aws s3api get-bucket-versioning --bucket musubi        # "Status": "Enabled"
   ```
2. Limit the old versions of the archives to 30 days
   ([Hetzner: lifecycle](https://docs.hetzner.com/storage/object-storage/howto-protect-objects/manage-lifecycle)).
   The call replaces the bucket's whole lifecycle: read it first
   (`aws s3api get-bucket-lifecycle-configuration --bucket musubi`) and merge. `lifecycle.json`:
   ```json
   {
     "Rules": [
       { "ID": "pilot-a-old-versions", "Status": "Enabled", "Filter": { "Prefix": "pilot-a/" },
         "NoncurrentVersionExpiration": { "NoncurrentDays": 30 } },
       { "ID": "pilot-a-delete-markers", "Status": "Enabled", "Filter": { "Prefix": "pilot-a/" },
         "Expiration": { "ExpiredObjectDeleteMarker": true } }
     ]
   }
   ```
   ```sh
   aws s3api put-bucket-lifecycle-configuration --bucket musubi --lifecycle-configuration file://lifecycle.json
   aws s3api get-bucket-lifecycle-configuration --bucket musubi   # both rules, "Enabled"
   ```
3. Take the right to delete versions from Dokploy. A key of the project that owns the bucket can delete
   versions and turn versioning off, so versioning alone does not stop a thief. As in section 9.3 step
   4, create a key in *another* Hetzner project, which has no right by default, and allow it in the
   bucket policy only `s3:ListBucket` on `arn:aws:s3:::musubi` and `s3:GetObject`, `s3:PutObject` and
   `s3:DeleteObject` on `arn:aws:s3:::musubi/pilot-a/*`. Give it to a new S3 destination used only by
   this volume backup, and once a **Run** and `verify` passed, remove the project's own key from
   Dokploy. If other backups on this host still use the project's own key, it must be replaced there
   too, or the archives stay deletable from `$HOST`.

Hetzner documents that versions can be deleted by id, but not which rights a key needs for it. So
check it with the new key and a version of an object put there for the test:
`aws s3api delete-object --bucket musubi --key pilot-a/<test object> --version-id <id>` must fail with
`AccessDenied`. To get a deleted archive back, take its version from
`aws s3api list-object-versions --bucket musubi --prefix pilot-a/` and download it with
`aws s3api get-object --bucket musubi --key <key> --version-id <id> offsite.tar`.

## 10. Restore

**Not used by Pilot A** since the owner's decision of 2026-12-23 (plan 2.3); kept for the first user other than
him, before whom backups are a gate. The one exception is a copy made before a
deploy (section 7 step 2): it is restored by section 10.1, steps 5 to 10 without step 6. Step 11 is not for
Pilot A.

`restore` refuses, before it writes anything, a backup that is not complete: one without
`backup-complete.json`, with a file missing or not the one written (size and SHA-256), with a tenant
of `control.db` without data, or with a tenant directory `control.db` does not name. The error names
the file or the tenant; take the next older backup. Backups made before `backup-complete.json`
existed are refused too: only the image that made such a backup restores it (image ids are in the
pilot log). In general, restore with the image that made the backup or a newer one.

### 10.1 On the pilot host

Two starting points. **The host still runs the node:** start at step 5; the last 3 days and
`pre-deploy-*` are in the volume `musubi-pilot-backup`, only an older backup needs step 6. **The host is
lost or new:** all steps, from an empty machine. The old host must stay off: two nodes on the same
accounts deliver the same changes twice. Needed on the owner's computer: `age` and, from the password
manager, the age key (`age.key`) and `config.json`, both `0600` in a new `0700` directory; that is
where its steps run. Set `HOST` there, and `APP` on `$HOST` as soon as step 4 gave it.

1. *On `$HOST`*: install Dokploy (it brings Docker and `dokploy-network`), then the checks and
   Tailscale of section 1. Point the DNS record of `sync.example.com` at this host.
2. *On the owner's computer*: put `config.json` back. New keys would not do: only the old `token_key`
   opens the tokens in the backup.
   ```sh
   ssh "$HOST" 'umask 077 && mkdir -p /etc/musubi-pilot-a && cat > /etc/musubi-pilot-a/config.json &&
     chown 10001:10001 /etc/musubi-pilot-a/config.json' < config.json
   ```
   Then *on `$HOST`* the header file for the admin API:
   ```sh
   (umask 077; python3 -c 'import json; print("Authorization: Bearer " + json.load(open("/etc/musubi-pilot-a/config.json"))["admin_key"])' > /etc/musubi-pilot-a/admin.h)
   ```
3. *On `$HOST`*: packages and the two backup volumes, section 9.3 step 2.
4. *In Dokploy and on `$HOST`*: create the application (section 5, with all mounts of 5.2), its routes
   and the bridge (section 6), and deploy (section 7 without its step 2). `C` is the commit that made
   the backup (pilot log) or a newer one. This builds the image and starts an empty node, which proves
   the config, the mounts and the routes. Dokploy gives a new App Name: use it as `$APP` from here on.
5. *On `$HOST`*: stop the canary first where it is installed (`musubi-pilot … canary stop`, section 12),
   and every other client that writes; they stay stopped until step 10. Then stop the node, the empty
   one of step 4 as well.
   ```sh
   docker service scale "$APP=0"
   ```
6. *On the owner's computer*, for a backup from S3: download the archive in Hetzner's console from
   `pilot-a/<App Name of the lost host>/` as `offsite.tar`. It is decrypted here, so the age key never
   reaches the host.
   ```sh
   tar -xf offsite.tar && ls ./*.tar.age                 # one file, <day>.tar.age
   day=<day>
   age -d -i age.key "$day.tar.age" | ssh "$HOST" '
     v=$(docker volume inspect musubi-pilot-backup --format "{{.Mountpoint}}") &&
     tar -x --no-same-owner -C "$v" && chown -R 10001:10001 "$v"'
   ```
7. *On `$HOST`*: restore into a new volume. `backup` is the path of the backup's directory on the host. Pilot A
   has it at `/var/lib/musubi-pilot/before-fix-<time>/data`; otherwise it is `<day>` or `pre-deploy-<commit>` in
   the volume that `docker volume inspect musubi-pilot-backup --format '{{.Mountpoint}}'` shows. If
   `musubi-pilot-data-r1` exists from an earlier restore, count on.
   ```sh
   backup=<path>
   ls "$backup/backup-complete.json"
   docker volume create musubi-pilot-data-r1
   ```
   **If the old data volume can still be read, copy its accept log first.** From it `restore` learns the
   idempotency keys of the changes accepted after the backup, so that a retry is refused instead of
   delivered a second time. `<old data volume>` is the one mounted at `/data` until now, not the empty
   one of step 4:
   ```sh
   docker run --rm -v "<old data volume>:/old:ro" -v musubi-pilot-data-r1:/data \
     --entrypoint cp "$APP" -a /old/accept-log /data/
   ```
   Then, with or without the log:
   ```sh
   docker run --rm -v musubi-pilot-data-r1:/data -v "$backup:/backup:ro" \
     -v /etc/musubi-pilot-a/config.json:/etc/musubi-syncd/config.json:ro \
     "$APP" restore --config /etc/musubi-syncd/config.json --from /backup
   ```
   The backup is mounted read-only on purpose: `backup` writes its databases without a WAL, and `restore` opens them
   read-only. A directory without `backup-complete.json`, such as a plain copy of a data volume, is refused.
   It must print `restored control.db and N tenants … (restore marker M)`, and then which lost changes
   it knows by key: note that line for step 10. If it refuses the copied log as behind the backup or
   damaged, add `--discard-log`; the restore then knows no keys, as without a log.
8. *In Dokploy*: change the source of the `/data` mount to `musubi-pilot-data-r1` and **Deploy**. Then
   check the deploy as in section 7 step 5; exactly one task runs.
9. Verify the content. *On the owner's computer*, from a checkout of the repository, what the backup
   holds:
   ```sh
   ssh "$HOST" "python3 - '<path>'" < scripts/pilot-a/backup_content.py
   ```
   (`<path>` as in step 7). *On `$HOST`*, what the node has, for every tenant of that list:
   ```sh
   curl -sS -H @/etc/musubi-pilot-a/admin.h "$API/v1/admin/tenants/<tenant>/stats"
   ```
   `entities` and `items` agree with the backup, apart from what changed at the providers since: the
   node reads that right after the start.
10. Verify the accounts. On a new host make a tenant key and `tenant.h` first (section 8). Every account
    of the list in step 9 must answer `active`; the `username` of the iCloud account also proves that
    `token_key` opens the stored tokens:
    ```sh
    curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/accounts/<account>"
    ```
    Then let the clients write again. What they see of a change accepted after the backup:
    - **Its id** (`GET /v1/mutations/{id}`) answers `410 lost_in_restore`, with or without the log.
    - **A retry with its `Idempotency-Key`** answers `410 lost_in_restore` for 24 hours after the
      restore if step 7 knew the key. It knew all of them if it printed `by id and by their N
      idempotency keys`. If it printed `has only N of their idempotency keys`, which is always so
      without the log, a retry with any other key is **accepted as a new change**. The old node may have
      delivered the first one already; a create then exists twice at the provider.
    - What the old node delivered comes back from the provider under a new entity id.

    So if the keys are not all known, before a client may retry a create, look for its object at the
    provider. If it is there, either drop the retry or delete the object at the provider first; the
    retry then makes the only one. The canary retries only the operations its ledger has as planned and
    not yet accepted. List them, treat each `create` that way (the object's title or name is the
    marker), then run `canary resume`:
    ```sh
    python3 - "$(find /var/lib/musubi-pilot -name canary-ledger.jsonl)" <<'EOF'
    import json, sys
    ops = {}
    for line in open(sys.argv[1]):
        e = json.loads(line)
        if e["ev"] in ("planned", "accepted", "rejected"):
            ops[e["id"]] = e
    for e in ops.values():
        if e["ev"] == "planned":
            print(e["op"], e["target"], e["marker"])
    EOF
    ```
    On a lost host the ledger is gone too, and a canary with an empty one makes the objects of the
    current hour and day again under the same keys: start it on the next UTC day.
11. Back the restored node up. If `<day>` is today, first rename its directory in `musubi-pilot-backup`
    to `<day>.restored`, or `make` would take it for today's backup of this node; delete it with the old
    volumes. The same goes for a backup of today that was not the one restored: it is of the old node.
    On the host that still ran, then run `make`, the volume backup in Dokploy and `verify` (section 9).
    *On a new host*, bring the daily backup back, section 9.3 from step 4 on (step 3 is done). The secret
    of the read-only key was only on the lost host, so make a new key and delete the old one, and give
    the policy and `backup.env` the new App Name. The S3 destination in Dokploy has to be created again
    too. Then the monitor, verifier and canary (section 12). If somebody else may have the old host,
    also delete the S3 key its Dokploy had.

The restore is done when step 10 passed; the node is backed up again when `verify` passed in step 11.
The old data volume, and on a new host the empty `musubi-pilot-data`, stay until the analysis is done.
The archives under the old App Name are not pruned by anybody: delete them by hand 30 days later.

### 10.2 Drill from S3 (E3, E4)

Not used by Pilot A; its drill is `docs/research/pilot-a/restore-drill.md`.

On the owner's computer, never on `$HOST`. The scratch node runs with `--network none`: it holds real
tokens and must not reach Google or Apple, where it would deliver changes a second time. Needs
Docker, `age`, `python3`, a checkout of the repository, and from the password manager the age key
(`age.key`) and `config.json`, both `0600` in a new `0700` directory.

1. Download the newest `pilot-a/$APP/musubi-pilot-offsite-*.tar` in Hetzner's console into that
   directory as `offsite.tar`.
2. Open it:
   ```sh
   tar -xf offsite.tar && ls ./*.tar.age                 # one file, <day>.tar.age
   day=<day>
   age -d -i age.key "$day.tar.age" | tar -x
   ```
3. Build the image of the commit the pilot runs (`C` in the pilot log), then restore and start:
   ```sh
   git -C <checkout> archive "$C" | docker build --build-arg "REVISION=$C" -t pilot-drill -
   mkdir data
   me="$(id -u):$(id -g)"
   node=(--network none --user "$me" -v "$PWD/data:/data" -v "$PWD/$day:/backup:ro"
         -v "$PWD/config.json:/etc/musubi-syncd/config.json:ro" pilot-drill)
   docker run --rm "${node[@]}" restore --config /etc/musubi-syncd/config.json --from /backup &&
     docker run -d --name pilot-drill "${node[@]}" serve --config /etc/musubi-syncd/config.json
   ```
   `restore` must print `restored control.db and N tenants … (restore marker M)`; note `M`.
4. Prove that the node is alone: only the header line, and a name that does not resolve.
   ```sh
   api() { docker run --rm --network container:pilot-drill --user "$me" -v "$PWD:/w:ro" -w /w curlimages/curl -sS "$@"; echo; }
   api file:///proc/net/route
   api https://www.googleapis.com                         # curl: (6) Could not resolve host
   ```
5. Compare the content; the counts of every tenant must agree:
   ```sh
   python3 -c 'import json; print("Authorization: Bearer " + json.load(open("config.json"))["admin_key"])' > admin.h
   python3 <checkout>/scripts/pilot-a/backup_content.py "$day"
   for t in "$day"/tenants/*; do
     api -H @admin.h "http://127.0.0.1:8080/v1/admin/tenants/${t##*/}/stats"
   done
   ```
6. Prove the keys. Make a tenant key, then read the accounts; `<tenant>` and `<account>` are in the list
   of step 5, take the iCloud account:
   ```sh
   printf '{"scope":"admin"}' > scope.json
   api -H @admin.h -H 'Content-Type: application/json' --data @scope.json \
     http://127.0.0.1:8080/v1/admin/tenants/<tenant>/keys > key.json
   python3 -c 'import json; print("Authorization: Bearer " + json.load(open("key.json"))["key"])' > tenant.h
   api -H @tenant.h http://127.0.0.1:8080/v1/accounts/<account>
   ```
   `state` `active` with the `username` means `token_key` opened the sealed password; one key seals
   the tokens of all accounts. With a wrong key the answer is `500` and the node logs `sealed tokens
   use another token key`.
7. Prove that writing works. Put a create for a pilot collection into `event.json`
   (`{"op":"create","kind":"event","collection":"<id>","patch":{"uid":"drill@musubi.test","title":"drill","start":"2027-01-01T10:00:00","timeZone":"Etc/UTC","duration":"PT1H"}}`):
   ```sh
   api -H @tenant.h -H 'Content-Type: application/json' -H 'Idempotency-Key: drill-1' \
     --data @event.json http://127.0.0.1:8080/v1/mutations
   api -H @tenant.h http://127.0.0.1:8080/v1/mutations/<position>
   ```
   `position` must be above `M`, and the state `pending` or `sent`, never `synced`: nothing reached a
   provider.
8. Clean up, then write the report (`docs/research/pilot-a/restore-drill.md`): the archive's name, the
   day, both counts, the marker and the position.
   ```sh
   docker rm -f pilot-drill && docker rmi pilot-drill
   shred -u age.key config.json admin.h key.json tenant.h && cd .. && rm -r <directory>
   ```

## 11. Stop and rollback (plan section 7)

Stopping never touches provider data: the node changes providers only by delivering mutations,
so stopping the canary and the node stops all writes. On `$HOST` unless said otherwise.

1. **Pause writes.** Stop the canary (A6) with its own stop command. For every mutation id in its
   ledger that is not terminal, check the state; repeat for up to 10 minutes until each is
   `synced`, `conflict`, `failed` or `cancelled`:
   ```sh
   while read -r id; do
     printf '%s ' "$id"; curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/mutations/$id" |
       python3 -c 'import json, sys; print(json.load(sys.stdin)["state"])'
   done < open-mutations.txt
   ```
   Record what is still `pending`, `sent` or `uncertain`, with its collection (all are pilot
   collections), in the pilot log.
2. **Stop the node.**
   ```sh
   docker service scale "$APP=0"          # same as Dokploy's Stop: SIGTERM, then exit 0 within 5 s
   docker service ps "$APP"               # no Running task
   ```
   Emergency (no waiting): `cid=$(docker ps -q --filter "label=com.docker.swarm.service.name=$APP")`,
   then `docker service scale --detach "$APP=0" && docker kill "$cid"`. The worst case is one
   uncertain write in a pilot collection. Also stop the bridge: `docker stop musubi-pilot-bridge`.
3. **Keep, do not delete.** Keep `musubi-pilot-data` and the copies made before deploys in
   `/var/lib/musubi-pilot/` for 30 days, and stop the monitor (`musubi-pilot-monitor.timer`). With backups (not in
   Pilot A) keep `musubi-pilot-backup` and the archives in S3 as well: first disable the volume backup in Dokploy, so that it does not replace old archives
   with copies of the last one, then
   `systemctl disable --now musubi-pilot-backup.timer musubi-pilot-backup-verify.timer`. Do **not** call `DELETE /v1/admin/tenants/{id}` before the analysis (it never deletes
   provider objects, `shortcuts.md` section 5, but it deletes the local evidence).
4. **Cut access.** In the owner's Google account, myaccount.google.com/connections (*Linked
   apps*): the pilot app is listed under the domain of its OAuth consent screen, not under its
   name. Open the entry, check that its access is the pilot's (calendar, tasks, contacts) and
   that no other app of the same domain is linked to this account, then *Delete all*. At account.apple.com →
   *App-Specific Passwords*: revoke `musubi-pilot-a`. Neither touches data. Remove the public
   routes: delete both domains of the application in Dokploy, then check that
   `https://sync.example.com/v1/oauth/google/callback` answers `404`.
5. **Pilot collections and canary contacts** stay in place. Deleting them is a separate cleanup
   the owner approves explicitly (plan Q9): the canary's cleanup mode after the owner approved the
   list it prints, or by hand. iCloud brings back the content of a deleted calendar recreated at
   the same URL (`docs/research/phase2/live-k13.md` 4.5), so a later pilot uses new names.
6. **After 30 days**, unless the owner extends retention (what belongs to the backup, S3 and `age` does not exist
   in Pilot A; its copies made before deploys in `/var/lib/musubi-pilot/` go too):
   ```sh
   docker volume rm musubi-pilot-data musubi-pilot-backup musubi-pilot-offsite
   shred -u /etc/musubi-pilot-a/config.json /etc/musubi-pilot-a/*.h /etc/musubi-pilot-a/rclone.conf
   ```
   and delete the objects under `pilot-a/` in the bucket `musubi` (nothing else in it), the volume
   backup in Dokploy, the read-only S3 key and its statements in the bucket policy, the application, the bridge container (`docker rm musubi-pilot-bridge`,
   `tailscale serve --https=8443 off`, which removes only the handler on port 8443; not
   `tailscale serve reset`, which clears every serve config of the host), the backup units, and the copy of `config.json` and the age key in the password
   manager. Volumes and backups hold personal data and sealed tokens.

Nothing in Musubi is rolled back: Musubi does nothing in Pilot A (plan section 4).

E9 asks for this procedure to be rehearsed once on the test accounts; record the rehearsal in the
pilot log. To bring the node back after a rehearsal: recreate the two domains (section 6.1),
`docker service scale "$APP=1"`, `docker start musubi-pilot-bridge`, `canary resume`, and check
the probes of section 6.1 and the account states (section 8).

## 12. Monitoring (A5, E5, E6)

**Errors (E5).** Rustrak project for the pilot (platform `rust`), its DSN in `sentry.dsn` of
`config.json` (section 5.3), `sentry.environment` `pilot-a`. Alert rule in Rustrak's web UI
(project → *Alerts* → *New alert*): *New issue*, email channel, at most every 5 minutes. A
forced `error!` without touching the pilot's data: start a scratch node from the pilot image with
the same `sentry` settings, fresh keys, `/data` on a tmpfs and a 16 KiB tmpfs at `/scratch`, then
`POST /v1/admin/backup` with `{"to":"/scratch/b1"}`: the backup fails with `database or disk is
full` and `ApiError::internal` logs it at `error!`. Remove the scratch node and its keys after.

**Uptime (E6).** A Rustrak uptime monitor on `GET https://sync.example.com/v1/oauth/google/callback`
expecting `400` (section 6.1), every 5 minutes, down after 2 failures. It fails with `502` while
the node is stopped and `404` once the domains are gone.

**Stats, account states, disk, failed units, backup (E6).** `scripts/pilot-a/monitor.py`, installed as
`/usr/local/sbin/musubi-pilot-monitor` (mode `0700`) with its inputs in
`/etc/musubi-pilot-a/monitor.json` (`{"tenant": "<tenant>", "accounts": ["<id>", …], "day1":
"<YYYY-MM-DD>", "backup": "none"}`, `0600`; `day1` is the pilot's first day in UTC and changes with every new run),
runs hourly at `:05` from a `oneshot` service and timer (`musubi-pilot-monitor.service`,
`OnCalendar=*-*-* *:05:00 UTC`, `Persistent=true`). It appends `stats`, account states, disk use
of the volume's filesystem and failed `musubi-pilot*` units to
`/var/lib/musubi-pilot/monitor/<day>.jsonl` and checks in to a Rustrak cron monitor
`pilot-a-monitor` (interval 1 hour, margin 15 minutes, issue after 1 failure). A problem is an
`error` check-in, a run that dies is a missed one; both open an issue.

Problems are: `reset_failures` above 0, an account that is not `active`, disk use above 80 %, a
failed unit, and the stop thresholds of gate G8 (`docs/research/pilot-a/shortcuts.md`,
section 2.1): `wal_bytes` above 64 MB, or `main_bytes` above twice its value in the last
capture of `day1` while `items` grew less than 20 %. Only on `day1` itself there is nothing to
compare. A missing or unreadable `day1`, a `day1` after today and a `day1` file without stats
are problems too, so the growth is never left unjudged. `main.db` never shrinks, so on the day a
node with pruning is first deployed set `day1` in `monitor.json` to that day.
The script's tests: `python3 -m unittest discover -s scripts/pilot-a`.

`backup` has no default: `"none"` says that this pilot has no backup (Pilot A), `"s3"` that the daily one
must be there; a missing or other value is a problem.

With `"s3"` it is also a problem from 06:00 UTC on when no backup of the current day was verified in S3
(section 9): whatever step failed, or did not run at all, the alert comes at 06:05. Rustrak runs on
the same host, so the loss of the whole host raises no alert there; that needs a probe from outside.

**Verifier and canary (A4, A6).** They live outside the repository (`f-tuma/musubi-pilot`, plan
Q10). On the pilot host: a `git archive` of a pinned commit in `/opt/musubi-pilot` (its commit in
`/opt/musubi-pilot/REVISION`), run by a wrapper `/usr/local/sbin/musubi-pilot` in a
digest-pinned `python:3.12-slim` container (the tool needs Python 3.11 or later) with
`--network host`, the config and credentials in `/etc/musubi-pilot-a/pilot/` (`0600`, read-only
mount) and state and reports in `/var/lib/musubi-pilot/`. System units with the schedule of the
tool's README: canary hourly at `:20`, verifier daily 05:00 UTC, canary report 00:30 UTC for the
previous day. A run with findings exits 1, so its unit shows as failed and the monitor reports
it.
