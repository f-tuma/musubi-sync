# Pilot A runbook

How to run `musubi-syncd` for musubi-sync Pilot A: the Dokploy application, its secrets, the public
and private routes, the Google and Apple credentials, deploys, backups, and how to stop. The plan
is `docs/plan/pilot-a.md` (task A2, entry gates E3, E4 and E9); the image is described in
`docs/ops/container.md`; the accepted limits are in `docs/research/pilot-a/shortcuts.md`.

## 0. Names used below

| Placeholder | Meaning |
| --- | --- |
| `sync.example.com` | the dedicated public subdomain of the node (not the Musubi API host) |
| `$APP` | the Dokploy **App Name** of the application (Dokploy generates it, e.g. `musubi-pilot-a-xxxxxx`); it is the Swarm service name and the node's DNS name on `dokploy-network` |
| `$HOST` | the pilot host (the Dokploy server) as reached over SSH |
| `backup-host` | the off-host backup target, an SSH destination |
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
It must never be copied to `backup-host`: a backup holds tokens sealed with `token_key`, so the
backup and the key together expose the accounts, and a backup without `token_key` cannot use its
tokens after a restore.

## 3. Google OAuth client

A separate client for musubi-sync, not Musubi's (plan Q5). In the Google Cloud console, in a
project used only for musubi-sync:

1. **APIs & Services → Library**: enable *Google Calendar API*, *Google Tasks API*, *People API*.
2. **Google Auth Platform → Branding**: app name (e.g. "musubi-sync pilot"), support and developer
   contact address of the owner.
3. **Google Auth Platform → Data access**: add the scopes the node asks for. They are defined in
   `crates/musubi-syncd/src/oauth.rs` (`SCOPES`): `openid`,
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
| Volume | `musubi-pilot-backup` | `/backup` |
| Bind | `/etc/musubi-pilot-a/config.json` | `/etc/musubi-syncd/config.json` |

`/data` holds `control.db`, `tenants/`, `musubi.lock` and the accept log (`/data/accept-log`). A
new named volume takes the image's `/data` (uid `10001`, mode `0700`). The image has no `/backup`,
so the backup volume starts root-owned; once, before the first deploy, on `$HOST`:

```sh
docker volume create musubi-pilot-backup
docker run --rm -v musubi-pilot-backup:/backup debian:trixie-slim sh -c 'chown 10001:10001 /backup && chmod 0700 /backup'
```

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
2. **Backup before deploy** (section 9 script, run by hand with a name):
   ```sh
   cid=$(docker ps -q --filter "label=com.docker.swarm.service.name=$APP")
   docker exec "$cid" musubi-syncd backup --config /etc/musubi-syncd/config.json --to "/backup/pre-deploy-$C"
   ```
   (skip on the very first deploy). Go on only when it printed `{"tenants": N}` with the expected
   `N`. Note whether the schema changes between the running commit
   `R` and `C`: `git diff --stat "$R" "$C" -- crates/musubi-store-sqlite/src/schema.rs`.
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
   ```
6. Record in the pilot log: `C`, the CI run link, the image id, the time, the reason (plan
   section 6: only P0 and P1 fixes change the deployed digest).

**Rolling back a deploy** to the previous commit `R`: repeat steps 3 to 5 with `R`. If the schema
changed between `R` and `C`, the older binary refuses the newer files (`SchemaTooNew`,
`crates/musubi-store-sqlite/src/schema.rs`) and the task stops; then restore
`/backup/pre-deploy-$C` (section 10) and deploy `R` on the restored volume. Mutations accepted
after that backup answer `410 lost_in_restore` (plan section 6, phase 3 3.5).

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

`/usr/local/sbin/musubi-pilot-backup` on `$HOST`, root-owned `0700`:

```bash
#!/usr/bin/env bash
# Daily backup of the Pilot A node: a dated directory on the backup volume, copied off-host, 14 days kept.
# A directory named YYYY-MM-DD is always a complete backup, here and off-host: an unfinished one is
# called YYYY-MM-DD.partial until its last step, the rename.
set -euo pipefail
APP=<App Name>
REMOTE=backup-host:musubi-pilot-a
day=$(date -u +%F)
vol=$(docker volume inspect musubi-pilot-backup --format '{{.Mountpoint}}')

cid=$(docker ps -q --filter "label=com.docker.swarm.service.name=$APP")
[ "$(printf '%s\n' "$cid" | grep -c .)" -eq 1 ] || { echo "expected one running $APP container" >&2; exit 1; }
# What a killed run left; the node refuses to write into it.
rm -rf -- "$vol"/????-??-??.partial
# The node writes $day.partial and renames it once it is complete and synced. If today's backup
# exists, an earlier run made it and failed later: only the rest is done.
if [ ! -e "$vol/$day" ]; then
  docker exec "$cid" musubi-syncd backup --config /etc/musubi-syncd/config.json --to "/backup/$day"
fi
rsync -a --delete "$vol/$day/" "$REMOTE/$day.partial/"

# Off-host: sync the copy, then give it its name (-T: never into an existing directory, so a day
# already copied fails). Then keep today and the 13 days before it, here and off-host; only dated
# directories are touched.
cutoff=$(date -u -d '13 days ago' +%F)
for d in "$vol"/????-??-??; do
  if [ -d "$d" ] && [[ "$(basename "$d")" < "$cutoff" ]]; then rm -rf -- "$d"; fi
done
ssh "${REMOTE%%:*}" bash -s -- "${REMOTE#*:}" "$cutoff" "$day" <<'EOF'
set -euo pipefail
cd "$1"
sync -f "$3.partial"
mv -nT -- "$3.partial" "$3"
[ ! -e "$3.partial" ] || { echo "$3 already exists off-host" >&2; exit 1; }
sync -f .
rm -rf -- ????-??-??.partial
for d in ????-??-??; do
  if [ -d "$d" ] && [[ "$d" < "$2" ]]; then rm -rf -- "$d"; fi
done
EOF
```

`/etc/systemd/system/musubi-pilot-backup.service` and `.timer`:

```ini
[Unit]
Description=Pilot A backup of musubi-syncd
[Service]
Type=oneshot
ExecStart=/usr/local/sbin/musubi-pilot-backup
```

```ini
[Unit]
Description=Daily Pilot A backup of musubi-syncd
[Timer]
OnCalendar=*-*-* 03:30:00 UTC
Persistent=true
[Install]
WantedBy=timers.target
```

```sh
systemctl daemon-reload && systemctl enable --now musubi-pilot-backup.timer
systemctl start musubi-pilot-backup.service && journalctl -u musubi-pilot-backup -n 20   # first run by hand
systemctl list-timers musubi-pilot-backup.timer
```

- A failed run leaves the unit `failed` (`systemctl --failed`); A5 alerts on it. Nothing retries
  it silently.
  Start the unit again after fixing the cause: a backup already made that day is only copied.
- `backup` prints `{"tenants": N}` (`crates/musubi-syncd/src/admin.rs`, `backup_route`); the copy
  holds `control.db`, `tenants/<id>/main.db` and `outbox.db` of every tenant in `control.db`, and
  `backup-complete.json`, written last. Directories are `0700`, files `0600`. It holds no config
  and no keys (section 2).
- The newest directory with a plain date is the newest complete backup. `restore` checks that
  itself (section 10), so never complete, rename or edit a backup by hand.
- `backup-host` must keep the copies private (personal data and sealed tokens) and have the SSH
  key of `$HOST`'s root for this one directory.
- `pre-deploy-*` directories are not dated and are not pruned; delete them by hand after 30 days.
  A `pre-deploy-*.partial` is left from a failed backup: delete it before running the backup again.
- E4 evidence: `ls "$vol"` and `ssh backup-host ls musubi-pilot-a` after the first two runs.

## 10. Restore

The drill (E3) and its report are task A3; the mechanics are in `docs/ops/container.md`. In short,
on `$HOST`, restoring backup `<name>` into a new volume:

```sh
docker service scale "$APP=0"
docker volume create musubi-pilot-data-r1
docker run --rm -v musubi-pilot-data-r1:/data -v musubi-pilot-backup:/backup:ro \
  -v /etc/musubi-pilot-a/config.json:/etc/musubi-syncd/config.json:ro \
  "$APP" restore --config /etc/musubi-syncd/config.json --from "/backup/<name>"
```

`restore` refuses, before it writes anything, a backup that is not complete: one without
`backup-complete.json`, with a file missing or of another size, with a tenant of `control.db`
without data, or with a tenant directory `control.db` does not name. The error names the file or
the tenant; take the next older backup. Backups made before `backup-complete.json` existed are
refused too. Only the image that made such a backup restores it (image ids are in the pilot log).
In general, restore with the image that made the backup or a newer one.

Then change the `/data` mount of the application to `musubi-pilot-data-r1` and **Deploy**. The old
volume stays until the analysis is done.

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
3. **Keep, do not delete.** Keep `musubi-pilot-data`, `musubi-pilot-backup` and the off-host copies
   for 30 days: `systemctl disable --now musubi-pilot-backup.timer` stops new backups and the
   pruning. Do **not** call `DELETE /v1/admin/tenants/{id}` before the analysis (it never deletes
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
6. **After 30 days**, unless the owner extends retention:
   ```sh
   docker volume rm musubi-pilot-data musubi-pilot-backup
   ssh backup-host 'rm -rf -- musubi-pilot-a'
   shred -u /etc/musubi-pilot-a/config.json /etc/musubi-pilot-a/*.h
   ```
   and delete the application, the bridge container (`docker rm musubi-pilot-bridge`,
   `tailscale serve --https=8443 off`, which removes only the handler on port 8443; not
   `tailscale serve reset`, which clears every serve config of the host), the backup units and the copy of `config.json` in the password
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

**Stats, account states, disk, failed units (E6).** `scripts/pilot-a/monitor.py`, installed as
`/usr/local/sbin/musubi-pilot-monitor` (mode `0700`) with its inputs in
`/etc/musubi-pilot-a/monitor.json` (`{"tenant": "<tenant>", "accounts": ["<id>", …], "day1":
"<YYYY-MM-DD>"}`, `0600`; `day1` is the pilot's first day in UTC and changes with every new run),
runs hourly at `:05` from a `oneshot` service and timer (`musubi-pilot-monitor.service`,
`OnCalendar=*-*-* *:05:00 UTC`, `Persistent=true`). It appends `stats`, account states, disk use
of the volume's filesystem and failed `musubi-pilot*` units to
`/var/lib/musubi-pilot/monitor/<day>.jsonl` and checks in to a Rustrak cron monitor
`pilot-a-monitor` (interval 1 hour, margin 15 minutes, issue after 1 failure). A problem is an
`error` check-in, a run that dies is a missed one; both open an issue.

Problems are: `reset_failures` above 0, an account that is not `active`, disk use above 80 %, a
failed unit, and the stop thresholds of gate G8 (`docs/research/pilot-a/shortcuts.md`,
`jobs.rs:126`): `wal_bytes` above 64 MB, or `main_bytes` above twice its value in the last
capture of `day1` while `items` grew less than 20 %. Only on `day1` itself there is nothing to
compare. A missing or unreadable `day1`, a `day1` after today and a `day1` file without stats
are problems too, so the growth is never left unjudged.
The script's tests: `python3 -m unittest discover -s scripts/pilot-a`.

**Verifier and canary (A4, A6).** They live outside the repository (`f-tuma/musubi-pilot`, plan
Q10). On the pilot host: a `git archive` of a pinned commit in `/opt/musubi-pilot` (its commit in
`/opt/musubi-pilot/REVISION`), run by a wrapper `/usr/local/sbin/musubi-pilot` in a
digest-pinned `python:3.12-slim` container (the tool needs Python 3.11 or later) with
`--network host`, the config and credentials in `/etc/musubi-pilot-a/pilot/` (`0600`, read-only
mount) and state and reports in `/var/lib/musubi-pilot/`. System units with the schedule of the
tool's README: canary hourly at `:20`, verifier daily 05:00 UTC, canary report 00:30 UTC for the
previous day. A run with findings exits 1, so its unit shows as failed and the monitor reports
it.
