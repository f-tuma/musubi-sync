# Pilot A: the new node, step by step

What replaces the node that runs now, in which order, how each step is checked, and how one goes back.
It uses the names and rules of the runbook (`pilot-a.md`) and the gates
of the plan (`../plan/pilot-a.md`). Steps 3 and 4 were rehearsed on a made-up node; section 10 says what
that changed here and what it could not show.

**Nothing here has been done on the host yet.** It needs the owner's yes (section 8).

## 1. What goes out

| | Runs now | Goes out |
| --- | --- | --- |
| musubi-syncd | `ca516fe339a0b22fe6fe514a3352d9eadc037c81` | `C`: `28a9952f7fe928e002b932aec8b9a239f90c18ea` (#127, the last commit of the train on `main`) |
| Image | `sha256:6832f477da19d248ecf6ab2eac1420a2a682dd2f588dd2b28e7389d07765e937` | built by Dokploy from `deploy/pilot-a`; its id goes into the pilot log |
| Files | `control.db` 3, `main.db` 5, `outbox.db` 2 | `control.db` 3, `main.db` **6**, `outbox.db` **3**; migrated at the first start |
| musubi-pilot | `d69a6a157e148ce327cff172f77588aae021e990` (#2) | `P`: `a10d3c14dc7e014d529ff00e84a8b18b5e7541d7`, which adds #3 (errors name the endpoint and phase, skipped hours listed), #4 (counts after every terminal state, a delete that was not carried out fails the day), #5 (its own CI script) |
| Backup | none | daily, encrypted, in S3, verified every day |
| Monitor | no growth or WAL limits | `day1` baseline and the G8 limits (#122) |

18 commits lie between the two (`git log ca516fe..28a9952`): #112, #114 to #117, #122, #123, #125 to #133,
#135 and #136. What the node does differently: a backup carries a completeness record and `restore`
refuses one without it; a missing `outbox.db` is refused instead of replaced by an empty one; old changes, raw
versions and ended mutations are pruned daily (30 days); a create whose answer was lost is searched for
more carefully before it is sent again; a late listing no longer moves an item back to a version we
replaced.

**Entry gates of `C`** (plan section 5):

The checks ran on 2026-12-23 on `ac27ab8`, the tip of the train. The squash gave `C` another hash and the
same tree, `e7064ea55a6e1faabc5e25b70bdb5d08c32c1a21` (`git rev-parse "$C^{tree}"`).

- **E1: passed** on the development machine with `scripts/ci.sh`, benchmarks included. `deny`, `conformance`,
  `conformance-dav` and `image` ran one commit earlier, on `a92817e`; only test files changed after it.
- **E2: passed.** 200 LazyFS rounds of the store and 200 of the whole node, no failure. The accept log was
  reworked since the last dm-log-writes run (#95/#96), so that was repeated in a throwaway VM: the
  node started at every one of 2422 power loss points on ext4 (964), XFS (934) and btrfs `nodatacow` (524),
  no write seen at one point was missing at a later one, and the last state held every acknowledged
  write. The H1 variant (kill before the sync, restart, repeat, power loss) was repeated too, on the same node
  code with the test script fixed (`4d7dbd0`): 1101 points on the three, no failure. The host's data volume
  is on ext4. Numbers: `../research/phase3/powerloss.md`, sections 5 and 6.
- **E3, E4**: never done; this sheet does them (3.9, section 6).

## 2. Before the day

- `C` does not follow `main`; only Filip changes it. A newer `C` goes into section 1, 3.1 and 3.3 and needs E1
  and E2 again. If it changes the accept log or the outbox, E2 includes a new dm-log-writes run, not only the
  LazyFS rounds.
- The owner's age key exists and its public line is at hand; so is the read-only S3 key with the bucket
  policy (runbook 9.3 steps 1 and 4). Read the bucket's present policy before replacing it.
- `backup.env` and `rclone.conf` are on the host (runbook 9.3 step 5), written in an editor with
  `umask 077`; `S3=pilot:musubi/pilot-a/musubi-pilot-a-bsvqr9`.
- **Day and hour (D).** A working day, start about 08:40 UTC, after the canary's run at 08:20. Away from
  03:30 to 06:05 UTC (backup, verifier), from 23:50 (Dokploy prunes unused images) and 00:30 (report).
  Start the stops of 3.6 and 3.7 outside minutes 04 to 06, when the monitor asks the node.

| UTC | Step |
| --- | --- |
| any time before | 3.2, 3.3: the node is not touched |
| 08:40 | 3.4, 3.5: canary off, clean up; the last write |
| 09:45 | 3.6: first outage; an hour after the last write |
| 09:55 | 3.7, 3.8: build about 4 minutes, second outage, checks |
| 10:15 | 3.9, 3.10, 3.11 |
| 13:00 | section 7 (drills), then section 6 (restore) |

## 3. The order

Everything runs as `root` on the host in one shell, except 3.3. After an unexpected answer stop: until
3.11 nothing is lost by waiting, the node reads on.

### 3.1 Names

Paste this again into every new shell. No secret is in it.

```sh
umask 077
APP=musubi-pilot-a-bsvqr9
API=http://127.0.0.1:18080
R=ca516fe339a0b22fe6fe514a3352d9eadc037c81
C=28a9952f7fe928e002b932aec8b9a239f90c18ea
OLD=sha256:6832f477da19d248ecf6ab2eac1420a2a682dd2f588dd2b28e7389d07765e937
T=$(python3 -c 'import json; print(json.load(open("/etc/musubi-pilot-a/monitor.json"))["tenant"])')
KEEP=/var/lib/musubi-pilot/before-redeploy
L=/var/lib/musubi-pilot/state/canary-ledger.jsonl
running() { docker ps -q --filter "label=com.docker.swarm.service.name=$APP"; }
stats() { curl -sS -H @/etc/musubi-pilot-a/admin.h "$API/v1/admin/tenants/$T/stats"; echo; }
code() { curl -s -o /dev/null -w '%{http_code}\n' "$API/v1/collections"; }
versions() { python3 - "$1" <<'EOF'
import pathlib, sqlite3, sys
for f in sorted(pathlib.Path(sys.argv[1]).rglob("*.db")):
    c = sqlite3.connect(f)
    print(f.name, c.execute("SELECT v FROM meta WHERE k = 'schema'").fetchone()[0], c.execute("PRAGMA integrity_check").fetchone()[0])
EOF
}
# Starts a canary run and returns at its next write, or with an error when the run ends without one.
run_until_write() {
  local from=$(($(stat -c %s "$L") + 1))
  musubi-pilot canary run & pid=$!
  grep -m1 -o '"ev": "planned"' < <(tail -c "+$from" -f --pid="$pid" "$L")
}
vol=$(docker volume inspect musubi-pilot-data --format '{{.Mountpoint}}')
```

### 3.2 Prepare the host

The node is not touched.

```sh
apt-get install -y age rclone
docker volume create musubi-pilot-backup
docker volume create musubi-pilot-offsite
docker run --rm -v musubi-pilot-backup:/backup debian:trixie-slim sh -c 'chown 10001:10001 /backup && chmod 0700 /backup'
docker run --rm -v musubi-pilot-offsite:/offsite debian:trixie-slim chmod 0700 /offsite
mkdir "$KEEP"
```

```sh
for step in backup:make:03:30 backup-verify:verify:05:15; do
  IFS=: read -r unit arg at <<<"$step"
  printf '[Unit]\nDescription=Pilot A backup of musubi-syncd (%s)\n[Service]\nType=oneshot\nExecStart=/usr/local/sbin/musubi-pilot-backup %s\n' \
    "$arg" "$arg" >"/etc/systemd/system/musubi-pilot-$unit.service"
  printf '[Unit]\nDescription=Daily Pilot A backup of musubi-syncd (%s)\n[Timer]\nOnCalendar=*-*-* %s:00 UTC\nPersistent=true\n[Install]\nWantedBy=timers.target\n' \
    "$arg" "$at" >"/etc/systemd/system/musubi-pilot-$unit.timer"
done
chmod 0644 /etc/systemd/system/musubi-pilot-backup*
```

`mkdir` fails if a first attempt left the directory: look into it
before doing anything else. The timers are not enabled yet.

### 3.3 Stage the scripts and the tool

From a computer with both checkouts: `SYNC` and `PILOT` are their paths, `HOST` the ssh name
of the host.

```sh
C=28a9952f7fe928e002b932aec8b9a239f90c18ea
P=a10d3c14dc7e014d529ff00e84a8b18b5e7541d7
git -C "$SYNC" archive "$C" scripts/pilot-a |
  ssh "$HOST" 'umask 077 && mkdir /root/pilot-a && tar -x --strip-components=2 -C /root/pilot-a && install -m 0700 /root/pilot-a/backup.sh /usr/local/sbin/musubi-pilot-backup'
git -C "$PILOT" archive "$P" |
  ssh "$HOST" "mkdir /opt/musubi-pilot.new && tar -x -C /opt/musubi-pilot.new && echo $P >/opt/musubi-pilot.new/REVISION"
```

Check on the host: the revision is `P`, and `systemd-analyze` names no problem of the backup units.

```sh
cat /opt/musubi-pilot.new/REVISION
systemd-analyze verify /etc/systemd/system/musubi-pilot-backup*
```

### 3.4 Stop the canary, change its tool, clean up once

```sh
musubi-pilot canary stop
systemctl is-active musubi-pilot-canary.service musubi-pilot-verify.service
```

Check: both `inactive`. If one runs, wait for its end; do not stop it.

```sh
mv /opt/musubi-pilot "$KEEP/musubi-pilot" && mv /opt/musubi-pilot.new /opt/musubi-pilot
cp -a /var/lib/musubi-pilot/state "$KEEP/state"
musubi-pilot canary cleanup
```

Check: the list names **five** leftovers of old interrupted cycles and nothing else: `g-event`
`20261215T08`, `20261218T16`, `20261221T06`, `i-contact` `20261214T21`, `i-event` `20261215T21`. The three
Google ones appear twice (first their unfinished delete, then the object), so eight lines. The day's
Google series may be there as well while its occurrence is still to be checked. Anything else: stop and
look.

```sh
musubi-pilot canary cleanup --confirm
musubi-pilot canary cleanup
```

Check: every object ends `delete synced` (a `delete conflict` line before it is the old, finished delete);
the second listing is empty. This was the last write. Note the time.

### 3.5 Keep the old version

Dokploy prunes images nobody uses, so the old one is saved to a file.

```sh
docker image inspect "$APP:latest" --format '{{.Id}}'
docker save -o "$KEEP/image.tar" "$APP:latest"
cp -p /etc/musubi-pilot-a/config.json "$KEEP/config.json"
cp -p /etc/systemd/system/musubi-pilot-* /usr/local/sbin/musubi-pilot-monitor "$KEEP/"
stats >"$KEEP/stats-before.json"; cat "$KEEP/stats-before.json"
```

Check: the id is `$OLD`; otherwise the node runs something else than this sheet assumes.

### 3.6 Copy the data (first outage)

**The old version writes no completeness record, so its own `backup` is not used.** The node is stopped and
its files are copied: after a clean stop nothing is in flight and the copy is the state itself. Start an
hour after the last write (`tail -n1 "$L"`): the old version did not record which versions its writes
replaced, so a listing that lags behind them could still move an item back.

```sh
cid=$(running)
docker service scale --detach "$APP=0" && docker wait "$cid"
[ -z "$(running)" ] && [ ! -e "$KEEP/data" ] && cp -a "$vol" "$KEEP/data" && diff -r "$vol" "$KEEP/data" && echo 'copy: same'
docker service scale "$APP=1"
code
```

Check: `docker wait` prints `0` (a clean stop), then `copy: same`, then `401` (up; the API wants a key).
On anything but `0` start the node again (`docker service scale "$APP=1"`), look into its log and repeat;
the copy of an unclean stop is not kept. The copy holds personal data and sealed tokens; it stays in a
directory only root can open.

```sh
cp -a "$KEEP/data" "$KEEP/check"
versions "$KEEP/check"
rm -r "$KEEP/check"
```

Check: `control.db 3 ok`, `main.db 5 ok`, `outbox.db 2 ok`. It opens a second copy, because opening a
database may write to it.

### 3.7 Deploy (second outage)

```sh
sed -i "s/musubi-syncd@$R/musubi-syncd@$C/" /etc/musubi-pilot-a/config.json
ls -l /etc/musubi-pilot-a/config.json
```

Check: owner `10001`, mode `-rw-------`. Then:

1. From a clone (this push needs the owner's yes; autodeploy is off, so it starts nothing):
   `git push --force-with-lease origin "$C:refs/heads/deploy/pilot-a"`.
2. Dokploy, application → Advanced → Volumes: volume `musubi-pilot-backup` at `/backup`, volume
   `musubi-pilot-offsite` at `/offsite`.
3. Dokploy, Environment → build-time arguments: `REVISION=` the full `C`.
4. **Deploy.** The old node serves while the image is built; then it stops and the new one starts and
   migrates the files.

Do not press Dokploy's cleaning of volumes at any point of this sheet.

### 3.8 Check the new node

```sh
docker service ps "$APP" --no-trunc
docker inspect "$(running)" --format '{{.Image}} {{range .Mounts}}{{.Destination}} {{end}}'
docker image inspect "$APP:latest" --format '{{index .Config.Labels "org.opencontainers.image.revision"}}'
docker logs "$(running)" 2>&1 | grep -E 'listening on|WARN|ERROR'
code
cat "$KEEP/stats-before.json"; stats
for a in $(python3 -c 'import json; print(*json.load(open("/etc/musubi-pilot-a/monitor.json"))["accounts"])'); do
  curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/accounts/$a" | python3 -c 'import json, sys; print(json.load(sys.stdin)["state"])'
done
```

Check:

- one task `Running`, the previous one `Shutdown`, no restarts;
- the mounts are `/data /backup /offsite /etc/musubi-syncd/config.json`, the revision is `C`; note the
  image id;
- the log has `listening on` and no `ERROR`; `401`;
- `entities` and `items` equal the values from before, apart from what the owner changed meanwhile;
  `reset_failures` 0;
- both accounts `active`.

If the task keeps restarting, or a count is wrong without a reason: section 4, from 4.2.

### 3.9 First complete backup

```sh
systemctl daemon-reload
systemctl start musubi-pilot-backup.service ; journalctl -u musubi-pilot-backup -n 20
b=$(docker volume inspect musubi-pilot-backup --format '{{.Mountpoint}}')/$(date -u +%F)
python3 /root/pilot-a/backup_content.py "$b"
cp -a "$b" "$KEEP/check"; versions "$KEEP/check"; rm -r "$KEEP/check"
```

Check: `{"tenants":1}`; the content lists both accounts and the counts of 3.8; versions 3, 6, 3.

Then Dokploy, application → **Volume Backups** → create: volume `musubi-pilot-offsite`, destination
`Musubi`, prefix `pilot-a`, schedule `30 4 * * *`, keep latest `14`. Leave **Turn Off Container**
unchecked and the destination without encryption. Press **Run** once, wait for its end, then:

```sh
systemctl start musubi-pilot-backup-verify.service ; journalctl -u musubi-pilot-backup-verify -n 20
cat /var/lib/musubi-pilot/backup-verified
(set -a; RCLONE_CONFIG=/etc/musubi-pilot-a/rclone.conf; . /etc/musubi-pilot-a/backup.env
 echo x | rclone rcat "$S3/write-test")
```

Check: `verify` names today's archive, `backup-verified` is today. The write test **must fail** with
`AccessDenied`. If it succeeds the key can write: runbook 9.3 step 7.

### 3.10 Monitor and timers

`day1` is D: the monitor takes the last stats of D as the baseline and judges growth from D+1 on.

```sh
python3 - <<'EOF'
import datetime, json, os
p = "/etc/musubi-pilot-a/monitor.json"
d = json.load(open(p))
d["day1"] = datetime.datetime.now(datetime.timezone.utc).date().isoformat()
with open(p + ".new", "w") as f:
    json.dump(d, f)
os.replace(p + ".new", p)
EOF
install -m 0700 /root/pilot-a/monitor.py /usr/local/sbin/musubi-pilot-monitor
install -m 0644 /opt/musubi-pilot/systemd/musubi-pilot-canary.timer /etc/systemd/system/
systemctl daemon-reload
systemctl restart musubi-pilot-canary.timer
systemctl enable --now musubi-pilot-backup.timer musubi-pilot-backup-verify.timer
systemctl list-timers 'musubi-pilot*' --no-pager
systemctl start musubi-pilot-monitor.service; journalctl -u musubi-pilot-monitor -n 3
```

Only the canary's **timer** is copied from the tool: its `.service` files are made for a user session and
would replace the host's. The new timer starts at the full hour, up to five minutes late, and may run once
at once, which the stopped canary answers without writing. Check: six `musubi-pilot` timers with their
hours; the monitor reports `problems: []`.

### 3.11 Canary on

> **This is the point of no return for the simple way back.** Until here the new node has accepted no
> write, so going back loses nothing. From the first new write on, section 4 needs its first step as well,
> and the new node's record of its own writes is given up.

```sh
musubi-pilot canary resume
musubi-pilot canary run
musubi-pilot canary report
```

Check: every operation of the hour `synced` with the expected count.

## 4. The way back

The old version refuses the migrated files (`accept log store: schema version 3 is newer than supported
2`), so the old image alone is not enough: it gets the files of 3.6 back. Nothing changes at Google or
Apple; the old node reads again whatever changed since.

### 4.1 Settle

Only after 3.11, and only if the new node still answers.

```sh
musubi-pilot canary stop
musubi-pilot canary cleanup --confirm
musubi-pilot canary cleanup
```

Check: the second listing is empty. An interrupted Google contact takes ten to twelve minutes (section 5); run
the two again until it is. If the new node cannot do it any more, go on: the listing names what stays
behind, all of it in pilot collections, and 4.3 lists it again.

### 4.2 Old image, old files

Prepare it while the new node still runs. From `docker load` on go straight through: a restart in between
would start the old image on the new files, which it refuses.

```sh
docker load -i "$KEEP/image.tar"
docker image inspect "$APP:latest" --format '{{.Id}}'
cp -a "$KEEP/data" "$KEEP/restore-from"
install -d -o 10001 -g 10001 -m 0700 "$KEEP/data-old"
docker run --rm -v "$KEEP/data-old:/data" -v "$KEEP/restore-from:/backup" \
  -v "$KEEP/config.json:/etc/musubi-syncd/config.json:ro" \
  "$APP:latest" restore --config /etc/musubi-syncd/config.json --from /backup
versions "$KEEP/data-old"
```

Check: the id is `$OLD`; `restored control.db and 1 tenants … (restore marker M)`; versions 3, 5, 2. The files
go through the old version's own `restore`, not back by a plain copy: it moves the next position far above
every one the new node gave out. After a plain copy both nodes use the same positions, and creates at Google
fail with `remote_id_collision`. `restore` reads from a second copy because it cannot open the files read-only.

Then the switch, the third outage:

```sh
cp -p "$KEEP/config.json" /etc/musubi-pilot-a/config.json
cid=$(running)
mkdir "$KEEP/data-new" && docker service scale --detach "$APP=0" && docker wait "$cid"
[ -z "$(running)" ] &&
  { [ -e "$KEEP/data-new/moved" ] ||
    { find "$vol" -mindepth 1 -maxdepth 1 -exec mv -t "$KEEP/data-new" {} + && touch "$KEEP/data-new/moved"; }; } &&
  find "$KEEP/data-old" -mindepth 1 -maxdepth 1 -exec mv -t "$vol" {} + &&
  docker service scale "$APP=1"
code
```

Check: `docker wait` prints `0` (an error or another number only if the new node was not running properly),
then `401`; then 3.8 with the revision `$R`. The new node's files stay in `$KEEP/data-new` for the analysis.

If a move fails, the node stays at 0 with its files in two places. Do not scale it up by hand: fix the cause and
paste the block again from `[ -z "$(running)" ]` on. It goes on where it stopped and starts the node only when all
old files are back.

Dokploy still points at `C`, and its next deploy would bring the new version back. So set the branch
(`git push --force-with-lease origin "$R:refs/heads/deploy/pilot-a"`) and `REVISION=$R` back at once, and
disable the volume backup, which would push the last archive again every day. The two mounts may stay.

### 4.3 The rest

```sh
systemctl disable --now musubi-pilot-backup.timer musubi-pilot-backup-verify.timer
install -m 0700 "$KEEP/musubi-pilot-monitor" /usr/local/sbin/musubi-pilot-monitor
musubi-pilot canary resume
musubi-pilot canary run
musubi-pilot canary cleanup
```

Check: all `synced`, the last listing empty. The new musubi-pilot stays: it works with the old node. The old
canary timer comes back with `cp "$KEEP/musubi-pilot-canary.timer" /etc/systemd/system/` and
`systemctl daemon-reload`, if wanted; both hours work.

## 5. How long the node is down, and what happens meanwhile

| Stop | Rehearsal | Expected on the host |
| --- | --- | --- |
| Copy (3.6) | 2.2 s | under 15 s: about 6 MB, plus the proxy |
| Deploy (3.7) | 0.5 s | under 30 s: `main.db` is twelve times the rehearsal's and is migrated |
| Way back (4.2) | 1.5 s | under 30 s |
| `kill -9` (7.2, 7.3) | 5.3 to 5.9 s | about 6 s: Swarm waits 5 s before it starts a task again |

The host's column is an estimate. Above two minutes something is wrong: `docker service ps "$APP"`.

- **Google push.** Notifications sent while the node is down get `502` from the proxy and are lost; Google
  does not repeat them. The node does not rely on them: at start it asks for the changes of every
  collection with an open push channel (`catch_up`, `crates/musubi-engine/src/lib.rs`). The channels
  themselves live on, about seven days, and are renewed as before. After a way back the old node does not
  know the channels the new one opened and answers them `404` until they end; it opens its own.
- **iCloud and collections without push** are read by the next poll, at most 5 minutes after the start.
- **Waiting writes.** A write that was accepted is on disk before its answer, survives both a stop and a
  kill, and goes on at the start. With the canary off there is none. New writes get a connection error or
  `502`; the canary sends the same write again with the same key. Musubi is not connected to this node.
- **A write in flight at a kill** may have reached the provider without its answer coming back. The node
  then looks for it instead of sending it twice. For a **new Google contact** that takes **ten to twelve minutes**
  (11.5 in the rehearsal), because Google's list may lag that long (`PEOPLE_DELAY`, `crates/musubi-google/src/write.rs`); it is
  `sent` until then. This is so in the old version too.
- The outside uptime probe may report one short outage per stop.

## 6. The restore drill (E3, E4)

On D, with the archive of 3.9, by runbook 10.2, on the owner's computer: a scratch node without network, so
it cannot reach Google or Apple. It needs Docker, `age` (`pacman -S age`), `python3`, `config.json` and the
age key from the password manager.

It passes when: `restore` prints `1 tenants` and a marker `M`; `www.googleapis.com` does not resolve; the
counts of `backup_content.py` and of the node agree; the iCloud account is `active` with its user name (the
keys fit); a new write gets a position above `M` and stays `pending` or `sent`. The result goes to
`docs/research/pilot-a/restore-drill.md`, then everything is shredded (step 8).

E4 is complete when `journalctl -u musubi-pilot-backup-verify` shows the scheduled runs of D+1 and D+2.
E3 asks for the drill on the pilot host; the scratch node on another computer replaces that, because on the
host it would hold live tokens next to the real one.

## 7. The drills of G6

Never done so far. Once on D, before the clock starts, and again on their days of the run. **Before a full
hour** run `systemctl stop musubi-pilot-canary.timer`, then start 7.1 in the first 15 minutes of the new
hour: once the canary has run there is nothing left to write, and later the hour may end before its writes
are complete.

### 7.1 Planned restart

```sh
systemctl stop musubi-pilot-canary.timer
cid=$(running)
run_until_write
docker service update --force "$APP" >/dev/null; wait "$pid"
docker inspect "$cid" --format 'exit {{.State.ExitCode}}'
```

Check: `exit 0`. The run may end with an error (its connection was cut); 7.2 completes the hour.

### 7.2 kill -9 during canary writes

```sh
for i in 1 2 3 4 5; do
  cid=$(running)
  run_until_write || break
  docker kill -s KILL "$cid"; wait "$pid"
  until [ "$(code)" = 401 ]; do sleep 1; done
done
```

The loop ends by itself when nothing is left to write. A run whose Google contact was cut off waits up to ten
minutes, and the next run finishes it; that is no hang. When the loop is done:

```sh
musubi-pilot canary run; musubi-pilot canary cleanup; musubi-pilot canary report
systemctl start musubi-pilot-canary.timer
```

If the listing is not empty, repeat this block twelve minutes after the last kill. Pass: every operation of the
hour `synced`, the counts as expected (one object, none after a delete), the listing empty, no operation
missing in the report. If the hour ended first, `musubi-pilot canary cleanup --confirm` finishes the rest and
the hour counts as interrupted, not as failed.

### 7.3 kill -9 on an acknowledged write

The canary waits for the delivery, so it cannot show the moment right after the acknowledgement. This write
does. It is outside the canary's ledger, into the contacts, and tagged: note it in the pilot log for G3.

```sh
col=$(python3 -c 'import json; print(next(t["collection"] for t in json.load(open("/etc/musubi-pilot-a/pilot/config.json"))["canary"]["targets"] if t["name"] == "g-contact"))')
send() { curl -sS -H @/etc/musubi-pilot-a/tenant.h -H "Idempotency-Key: $1" -H 'Content-Type: application/json' -d "$2" "$API/v1/mutations"; echo; }
state() { curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/mutations/$1"; echo; }
n=musubi-pilot-drill-$(date -u +%Y%m%dT%H%M%S)
cid=$(running)
a=$(send "$n" '{"kind":"contact","op":"create","collection":"'"$col"'","patch":{"name":{"components":[{"kind":"given","value":"'"$n"'"}],"full":"'"$n"'"},"uid":"'"$n"'@musubi-pilot.invalid"}}'); docker kill -s KILL "$cid"; echo "$a"
until [ "$(code)" = 401 ]; do sleep 1; done
field() { python3 -c 'import json, sys; print(json.loads(sys.argv[1])[sys.argv[2]])' "$1" "$2"; }
state "$(field "$a" mutation)"
```

Check: the first line is the acknowledgement; the write is known after the restart, never `404`. `synced`, or
`sent` for at most twelve minutes. Then, once it is `synced`:

```sh
curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/mutations/$(field "$a" mutation)"; echo
e=$(field "$a" entity)
rev=$(field "$(curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/entities/$e")" rev)
b=$(send "$n-delete" '{"kind":"contact","op":"delete","entity":"'"$e"'","base_rev":'"$rev"'}'); echo "$b"
for _ in $(seq 72); do
  s=$(state "$(field "$b" mutation)")
  case $(field "$s" state) in synced|conflict|failed|cancelled) break ;; esac
  sleep 10
done; echo "$s"
```

The loop ends at the delete's final state, or after about twelve minutes. Pass: the create `synced`, exactly one
contact of that name in Google in between, the delete `synced`. Any other last state fails the drill.

## 8. What Filip has to do himself

1. Say yes to this sheet and to a day D; the node is away twice for less than a minute.
2. Make the backup key on your own computer (`age-keygen -pq=false -o musubi-pilot-age.key`), keep it in the
   password manager, and send only its public line.
3. In Hetzner, make a read-only storage key in another project and type it into the file on the host.
4. In Dokploy, press the buttons of 3.7 and 3.9 (or let the agent do it), and do the restore drill with your key.
5. During the 14 days, change a pilot item in Google or iCloud about twice a week and answer one test invitation a week.

## 9. Proposal for the new 14 days

D is the day of the deploy and of the drills. **The clock starts on D+1 at 00:00 UTC**, if on D the backup was
verified, the restore drill and section 7 passed, and the canary's first hours are clean. Days 1 to 14 are D+1
to D+14. The run of the old version counts for nothing any more.

| Gate | Judged how | By |
| --- | --- | --- |
| G1 nothing lost inbound | the verifier's report, daily after 05:00 UTC; every difference explained the same day | agent |
| G2 nothing lost or doubled outbound | the canary's day report after 00:30 UTC: all operations terminal, counts as expected; an `uncertain` or missing count fails the day | agent |
| G3 no writes elsewhere | the ledger's collections, plus the verifier's changes in real collections that nobody can account for | agent; owner for flagged items |
| G4 no `uncertain` over 1 h | the same report; up to twelve minutes of `sent` after a kill is normal | agent |
| G5 no unexplained error or restart | Rustrak groups and `docker service ps`, daily | agent |
| G6 drills | day 3: 7.1. Day 7: 7.2 and 7.3. Day 10: section 6 with the archive of day 9 | agent, day 10 with the owner |
| G7 push and polling alive | monitor: accounts `active`; days 7 and 14: every Google collection has an open channel | monitor, agent |
| G8 limits | monitor: WAL up to 64 MB, `reset_failures` 0, growth against D | monitor |
| G9 latency, reported only | the canary's medians and p95 on days 7 and 14 against Google 365/1719 ms and iCloud 560/774 ms; twice that is a P1 | agent |
| E4 backup | verified every day; a missed day is repeated the same day | monitor |

Differences from the plan that need a yes:

- **Day 10** restores to a scratch node without network, instead of making the restored node the running
  one. A switch would be a third outage and loses the writes since the backup on purpose.
- **A restart caused by the host** (Docker re-created the node three times on 2026-12-21 between 03:05 and
  03:29 UTC) does not fail G5 if the cause is in the host's log and the day's reports are clean.

**What may be deployed without starting again:**

- anything outside the node: documents, the monitor, musubi-pilot, as long as no check gets weaker and no
  day goes without its report. A day without a verifier or canary report does not count and is added at
  the end;
- a fix of a P1 finding, with the backup of runbook section 7 first and the new image id in the pilot log.

**What starts the 14 days again:**

- every P0 (a loss, a double, a write outside the pilot collections, a node that will not start, a secret in
  a report), from the day after its fix;
- a fix that changes the file formats, the accept log, the outbox or how writes are delivered, even for a
  P1. The plan does not say this; without it the last days would test something else than the first;
- a way back by section 4.

Features wait. Work on `main` goes on; it is just not deployed.

## 10. What the rehearsal changed

A node of `ca516fe` with made-up data on the fake providers was taken through section 3 to `ac27ab8`
(the tree of `C`), with the drills, and back through section 4, by running the blocks of this file.

| Found | Changed |
| --- | --- |
| Current `age-keygen` makes post-quantum keys (`age1pq…`); `age` 1.0.0, the version on the host, refuses them, so no backup could be made | `-pq=false` (section 8; runbook 9.3) |
| After a plain copy back, the old node gave out positions the new one had used; a Google create failed with `remote_id_collision` | 4.2 uses the old version's `restore` |
| `restore` failed on the read-only copy (`unable to open database file`), and by then the node was down and its volume empty | 4.2 restores from a second, writable copy into a new directory while the node still runs; the stop only swaps the files |
| `systemd-analyze verify` complains until the backup script is installed | the check moved from 3.2 to 3.3 |
| `docker service scale` itself waits 5 seconds longer than the stop | `--detach` and `docker wait`, which also shows that the stop was clean |
| The old image and config were loaded while the node was down | moved before the stop |
| The version of a file is in its table `meta`, not in `user_version` | `versions` in 3.1 |
| `start … && journalctl` hides the log exactly when the start failed | `;` |
| The canary logs `accepted` only after the delivery, too late for a kill; a late `tail` waited forever | `run_until_write` waits for `planned` and ends with the run |
| A Google contact cut off by a kill needs ten to twelve minutes | 7.2 has a second block; sections 4.1 and 5 say it |
| The canary's timer would have used up the hour of the drill | 7.1 stops it, 7.2 starts it |
| The new tool's `.service` files do not fit the host | 3.10 copies the timer only |
| The write of 7.3 needs a `uid`, its delete a `base_rev` | in the blocks |

**What it could not show:**

- the hour before 3.6 was shortened, and the file sizes are a twelfth of the real ones;
- Dokploy, systemd, S3 and Sentry were stand-ins: the build, the clicks, the timers, the bucket policy and
  the monitor's report to Rustrak are first tried on the host. The stand-in for S3 refused the write test
  with `500`, not with `AccessDenied`;
- the fakes answer in milliseconds, so one or two kills an hour hit a write; Google and iCloud are slower and
  more will;
- the made-up node had no Google push channel. What section 5 says about push is read from the code and its
  tests.

## 11. Afterwards

The pilot log gets `C`, the image id, the times of both outages, the counts before and after, and the results
of sections 6 and 7. `$KEEP`, `/root/pilot-a` and `$KEEP/data-new`, if there is one, stay until the 14 days are
over; they hold personal data, so they are deleted then, with the owner's yes.
