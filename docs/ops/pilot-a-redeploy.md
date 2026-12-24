# Pilot A: the new node, step by step

What replaces the node that runs now, in which order, how each step is checked, and how one goes back.
It uses the names and rules of the runbook (`pilot-a.md`) and the gates
of the plan (`../plan/pilot-a.md`). Steps 3 and 4 were rehearsed on a made-up node; section 10 says what
that changed here and what it could not show.

**Nothing here has been done on the host yet.** It needs the owner's yes (section 8).

## 1. What goes out

| | Runs now | Goes out |
| --- | --- | --- |
| musubi-syncd | `ca516fe339a0b22fe6fe514a3352d9eadc037c81` | `C`: `028b7ddf8927b7e01c6db9bc6889bab5486a74d5` (#146, end of train 7) |
| Image | `sha256:6832f477da19d248ecf6ab2eac1420a2a682dd2f588dd2b28e7389d07765e937` | built by Dokploy from `deploy/pilot-a`; its id goes into the pilot log |
| Files | `control.db` 3, `main.db` 5, `outbox.db` 2 | `control.db` 3, `main.db` **6**, `outbox.db` **4**; migrated at the first start |
| musubi-pilot | `d69a6a157e148ce327cff172f77588aae021e990` (#2) | `P`: `a10d3c14dc7e014d529ff00e84a8b18b5e7541d7`, which adds #3 (errors name the endpoint and phase, skipped hours listed), #4 (counts after every terminal state, a delete that was not carried out fails the day), #5 (its own CI script) |
| Backup | none | none: an accepted risk, section 6 |
| Monitor | no growth or WAL limits | `day1` baseline and the G8 limits (#122); `"backup": "none"` said explicitly |

Filip decided on 2026-12-23 to deploy after train 7, which is merged. 34 commits lie between `C` and the running
node (`git log ca516fe..028b7dd`): #112, #114 to #117, #122 to #140, #142 to #151. The later pull
requests (#152 and up) do not go into this pilot. What the node does differently:

- **Writes.** A value the provider cannot store is refused at once (`422 unsupported_field`) instead of failing
  later (#124). An edit leaves everything it does not name untouched at the provider (#134). A create whose
  answer was lost is searched for more carefully before it is sent again (#135). Google contact writes go out one
  after another per Google user (#150).
- **Reads.** A late listing no longer moves an item back to a version we replaced (#127). Exceptions left behind by
  an interrupted delta are removed (#142). At the first start the stored contacts of Google and the tasks of
  iCloud are decoded again, from the files, without asking the provider (their `MAPPING_VERSION` is 2).
- **Files.** A backup carries a completeness record and `restore` refuses one without it (#125). A missing
  `outbox.db`, or a `-wal` without its database, is refused instead of replaced by an empty file (#125, #147). The outbox
  closes without a checkpoint, so its `-wal` stays beside it after a clean stop and **belongs to it** in every
  copy or move (#147). Old changes, raw versions and ended mutations are pruned daily after 30 days (#131).
- **Process.** Passing store errors no longer end the heartbeat or a sign-in (#149). Only one process can have the data
  directory open, until it is gone (#150). The node sleeps until its next job, and `stats` has a new field
  `late_wakes` (#139).

`config.json` needs no new key; only `sentry.release` changes (3.7).

`C` does not follow `main`; only Filip changes it. A newer `C` needs all of this again: this section with the file
versions (`crates/musubi-store-sqlite/src/schema.rs`, they also stand in 3.6 and 4.2), the reasons of 3.3, E1, E2 with a
new dm-log-writes run if the accept log or the outbox changed, the restore drill, and sections 3, 4 and 7 on the
made-up node.

**What is known about `C`** (plan section 5), all from 2026-12-23. Its tree is
`bd548fdcd91c3cc216972a13daf675eb240f5c50`, that of the train's last commit `e89d15f`:

- **E1: passed** on `e89d15f`, on the development machine: `scripts/ci.sh` with conformance and benchmarks, 25 of 25
  steps.
- **E2: passed** on `e7fdabd`, which differs from `C` only in a test file
  (`crates/musubi-testkit/tests/google_server/push.rs`): 200 LazyFS rounds of the store and 200 of the whole node,
  and dm-log-writes on ext4, XFS and btrfs `nodatacow` with the H1 variant, no finding. The host's data volume is on
  ext4. Numbers: `../research/phase3/powerloss.md`, sections 5 and 6.
- **E3: passed on a made-up node** with the image of `C`, on data migrated from the running version; not on the host
  (section 6).
- **E4** does not apply to Pilot A (section 6).
- **Sections 3, 4 and 7** ran with the image of `C` (section 10).
- **G6: rehearsed on a made-up node**, still to be done on the host (section 7). 7.1 ended with `exit 0`; in 7.2 four
  kills in two hours lost and doubled nothing, a Google contact whose answer was cut off was finished ten minutes after
  its kill; 7.3 kept the acknowledged write.

## 2. Before the day

- Filip has said yes to this sheet and to D (section 8).
- **Day and hour (D).** A working day, start about 08:40 UTC, after the canary's run at 08:20. Away from
  05:00 (verifier), from 23:50 (Dokploy prunes unused images) and 00:30 (report).
  Start the stops of 3.6 and 3.7 outside minutes 04 to 06, when the monitor asks the node.
- **The host** was looked at, read-only, on 2026-12-23 at 14:30 UTC: 88 GB of disk and 9 GB of memory free, the running
  image is `$OLD`, the canary is on and clean, all files this sheet uses are there, nothing of an earlier attempt is
  left. It has waited for a reboot for kernel updates for some time: not between 3.4 and the end of section 7.

| UTC | Step |
| --- | --- |
| any time before | 3.2, 3.3: the node is not touched |
| 08:40 | 3.4, 3.5: canary off, clean up; the last write |
| 09:45 | 3.6: first outage; an hour after the last write |
| 09:55 | 3.7, 3.8: build about 4 minutes, second outage, checks |
| 10:10 | 3.9, 3.10 |
| 13:00 | section 7 (drills) |

## 3. The order

Everything runs as `root` on the host in one shell, except 3.3. After an unexpected answer stop: until
3.10 nothing is lost by waiting, the node reads on.

### 3.1 Names

Paste this again into every new shell. No secret is in it.

```sh
umask 077
APP=musubi-pilot-a-bsvqr9
API=http://127.0.0.1:18080
R=ca516fe339a0b22fe6fe514a3352d9eadc037c81
C=028b7ddf8927b7e01c6db9bc6889bab5486a74d5
OLD=sha256:6832f477da19d248ecf6ab2eac1420a2a682dd2f588dd2b28e7389d07765e937
T=$(python3 -c 'import json; print(json.load(open("/etc/musubi-pilot-a/monitor.json"))["tenant"])')
KEEP=/var/lib/musubi-pilot/before-redeploy
L=/var/lib/musubi-pilot/state/canary-ledger.jsonl
running() { docker ps -q --filter "label=com.docker.swarm.service.name=$APP"; }
stats() { curl -sS -H @/etc/musubi-pilot-a/admin.h "$API/v1/admin/tenants/$T/stats"; echo; }
accounts() {
  for a in $(python3 -c 'import json; print(*json.load(open("/etc/musubi-pilot-a/monitor.json"))["accounts"])'); do
    curl -sS -H @/etc/musubi-pilot-a/tenant.h "$API/v1/accounts/$a" | python3 -c 'import json, sys; print(json.load(sys.stdin)["state"])'
  done
}
# True when no node has the data open: a node holds this lock as long as it lives.
stopped() { [ ! -e "$vol/musubi.lock" ] || flock -n "$vol/musubi.lock" true; }
code() { curl -s -o /dev/null -w '%{http_code}\n' "$API/v1/collections"; }
# versions <dir> <control> <main> <outbox>: prints every file's version and state; fails unless all are as named and ok.
versions() { python3 - "$@" <<'EOF'
import pathlib, sqlite3, sys
want = dict(zip(("control.db", "main.db", "outbox.db"), sys.argv[2:], strict=True))
seen, wrong = set(), []
for f in sorted(pathlib.Path(sys.argv[1]).rglob("*.db")):
    c = sqlite3.connect(f)
    v, ok = str(c.execute("SELECT v FROM meta WHERE k = 'schema'").fetchone()[0]), c.execute("PRAGMA integrity_check").fetchone()[0]
    print(f.name, v, ok)
    seen.add(f.name)
    if ok != "ok" or want.get(f.name) != v:
        wrong.append(f.name)
if wrong or seen != set(want):
    sys.exit(f"wrong or missing: {', '.join(wrong + sorted(set(want) - seen))}")
EOF
}
# The reasons a failed write goes out again for, after a new login or consent: REVIVABLE in
# crates/musubi-model/src/store.rs. 3.3 compares them with R and C.
REVIVABLE='["reauth_required", "missing_scope"]'
# The writes in a copy of the data that a node would still deliver, one a line: mutation, state, reason.
unfinished() { python3 - "$1" "$REVIVABLE" <<'EOF'
import pathlib, sqlite3, sys
files = list(pathlib.Path(sys.argv[1]).glob("tenants/*/outbox.db"))
assert files, "no outbox.db"
for f in files:
    for row in sqlite3.connect(f).execute("""
        SELECT mutation, state, coalesce(json_extract(CAST(outcome AS TEXT), '$.reason'), '-') AS reason FROM deliveries
        WHERE state IN ('pending', 'sent', 'uncertain')
           OR (state = 'failed' AND reason IN (SELECT value FROM json_each(?))) ORDER BY mutation""", (sys.argv[2],)):
        print(*row)
EOF
}
# Asks the running node every ten seconds, for at most fifteen minutes, until the writes listed in a file are finished.
finished() { python3 - "$1" "$REVIVABLE" "$API" <<'EOF'
import json, subprocess, sys, time
revivable = json.loads(sys.argv[2])
ids = sorted({line.split()[0] for line in open(sys.argv[1])}, key=int)
for _ in range(90):
    left = []
    for i in ids:
        r = subprocess.run(["curl", "-sS", "--fail", "-H", "@/etc/musubi-pilot-a/tenant.h", f"{sys.argv[3]}/v1/mutations/{i}"],
                           check=True, stdout=subprocess.PIPE)
        left += [(i, d["state"], d["reason"]) for d in json.loads(r.stdout)["deliveries"]
                 if d["state"] in ("pending", "sent", "uncertain") or d["state"] == "failed" and d["reason"] in revivable]
    if not left:
        sys.exit(print("all finished"))
    time.sleep(10)
sys.exit(f"still unfinished: {left}")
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
mkdir "$KEEP"
```

`mkdir` fails if a first attempt left the directory: look into it before doing anything else.

### 3.3 Stage the monitor and the tool

From a computer with both checkouts: `SYNC` and `PILOT` are their paths, `HOST` the ssh name
of the host.

```sh
C=028b7ddf8927b7e01c6db9bc6889bab5486a74d5
P=a10d3c14dc7e014d529ff00e84a8b18b5e7541d7
: "${C:?}" && git -C "$SYNC" archive "$C" scripts/pilot-a/monitor.py |
  ssh "$HOST" 'umask 077 && mkdir /root/pilot-a && tar -x --strip-components=2 -C /root/pilot-a'
git -C "$PILOT" archive "$P" |
  ssh "$HOST" "mkdir /opt/musubi-pilot.new && tar -x -C /opt/musubi-pilot.new && echo $P >/opt/musubi-pilot.new/REVISION"
```

Check on the host: the revision is `P`, and the monitor knows the setting of 3.9.

```sh
cat /opt/musubi-pilot.new/REVISION
grep -c 'no backup setting' /root/pilot-a/monitor.py
```

Check on the computer: `reasons: same`. Otherwise `REVIVABLE` in 3.1 is not that of the running version or of `C`,
and 3.6 would count wrongly: stop.

```sh
R=ca516fe339a0b22fe6fe514a3352d9eadc037c81
want=$(sed -n "s/^REVIVABLE='\(.*\)'$/pub const REVIVABLE: \&[\&str] = \&\1;/p" "$SYNC/docs/ops/pilot-a-redeploy.md")
[ -n "$want" ] && git -C "$SYNC" show "$R:crates/musubi-model/src/store.rs" | grep -qxF "$want" &&
  git -C "$SYNC" show "$C:crates/musubi-model/src/store.rs" | grep -qxF "$want" && echo 'reasons: same'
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

Check: the list names the leftovers of old interrupted cycles. On 2026-12-23 at 14:30 UTC the ledger had **seven**:
`g-event` `20261215T08`, `20261218T16`, `20261221T06`, `20261223T04`, `20261223T08`, `i-contact` `20261214T21`,
`i-event` `20261215T21`. The five Google ones appear twice (first `would finish its delete (terminal)`, then the
object), so twelve lines. Their delete ended in `conflict`: the running version takes a late listing for a change
at Google (#127 fixes it), so until D there may be more `g-event` pairs of exactly this form. The day's Google
series may be there as well while its occurrence is still to be checked. Anything else: stop and look.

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
accounts
```

Check: the id is `$OLD`; otherwise the node runs something else than this sheet assumes. Both accounts are `active`;
otherwise Filip signs in again first, because their writes would hold up 3.6.

### 3.6 Copy the data (first outage)

**The old version writes no completeness record, so its own `backup` is not used.** The node is stopped and
its files are copied: after a clean stop nothing is in flight and the copy is the state itself. Start an
hour after the last write (`tail -n1 "$L"`): the old version did not record which versions its writes
replaced, so a listing that lags behind them could still move an item back.

```sh
cid=$(running); exit=
docker service scale --detach "$APP=0" && exit=$(docker wait "$cid"); echo "exit $exit"
[ "$exit" = 0 ] && stopped && [ ! -e "$KEEP/data" ] && cp -a "$vol" "$KEEP/data" && diff -r "$vol" "$KEEP/data" &&
  touch "$KEEP/same" && echo 'copy: same'
docker service scale "$APP=1"
code
```

Check: `exit 0` (a clean stop; after any other nothing is copied), then `copy: same`, then `401` (up; the API
wants a key). Without `copy: same` look into the node's log. The copy holds personal data and sealed tokens;
it stays in a directory only root can open.

```sh
[ -e "$KEEP/same" ] && cp -a "$KEEP/data" "$KEEP/check" && versions "$KEEP/check" 3 5 2 &&
  unfinished "$KEEP/check" >"$KEEP/unfinished" && cat "$KEEP/unfinished" && echo "unfinished writes: $(wc -l <"$KEEP/unfinished")" &&
  [ ! -s "$KEEP/unfinished" ] && touch "$KEEP/copied"
rm -rf "${KEEP:?}/check"; ls "$KEEP/copied"
```

Check: `control.db 3 ok`, `main.db 5 ok`, `outbox.db 2 ok`, `unfinished writes: 0`, then the path of `copied`. Any
other version, a damaged or a missing file ends the block without `copied`. It opens a second copy, because opening
a database may write to it.

**A copy with an unfinished write is no way back.** The new node would deliver that write, and the old one,
put back to this copy, would deliver it again: in the rehearsal a waiting Google contact then existed twice. A write
that `failed` with `reauth_required` or `missing_scope` counts too: both versions send it after the next login or
consent. Without `copied`, 3.7 stops.

If writes are listed, the node is up again and finishes them. Wait for it, a Google contact takes up to twelve minutes:

```sh
finished "$KEEP/unfinished"
```

Check: `all finished`. If `accounts` shows one that is not `active`, or a write `failed`, waiting does not help: Filip
signs in to that account again (or gives the missing consent), then run it again. Then remove the copy and repeat 3.6 from its start; **every repeat is
another outage** of a few seconds:

```sh
rm -rf "${KEEP:?}/data" "$KEEP/same" "$KEEP/unfinished"
```

After a wrong version or a damaged file do not repeat: stop and look.

### 3.7 Deploy (second outage)

```sh
[ -e "$KEEP/copied" ] && sed -i "s/musubi-syncd@$R/musubi-syncd@${C:?}/" /etc/musubi-pilot-a/config.json
ls -l /etc/musubi-pilot-a/config.json
release=$(python3 -c 'import json; print(json.load(open("/etc/musubi-pilot-a/config.json"))["sentry"]["release"])')
[ "$release" = "musubi-syncd@${C:?}" ] && echo 'release: C'
```

Check: owner `10001`, mode `-rw-------`, then `release: C`. Then:

1. From a clone (this push needs the owner's yes; autodeploy is off, so it starts nothing):
   `git push --force-with-lease origin "${C:?}:refs/heads/deploy/pilot-a"`. With an empty `C` git would delete
   the branch; `:?` stops that.
2. Dokploy, Environment → build-time arguments: `REVISION=` the full `C`.
3. **Deploy.** The old node serves while the image is built; then it stops and the new one starts and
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
accounts
```

Check:

- one task `Running`, the previous one `Shutdown`, no restarts;
- the mounts are `/data` and `/etc/musubi-syncd/config.json`, the revision is `C`; note the image id;
- the log has `listening on` and no `ERROR`; `401`;
- `entities` and `items` equal the values from before, apart from what the owner changed meanwhile;
  `reset_failures` 0;
- both accounts `active`.

If the task keeps restarting, or a count is wrong without a reason: section 4, from 4.2.

### 3.9 Monitor and timers

`day1` is D: the monitor takes the last stats of D as the baseline and judges growth from D+1 on.
`backup` says that this pilot has none (section 6); without the setting the monitor reports an error every
hour.

```sh
python3 - <<'EOF'
import datetime, json, os
p = "/etc/musubi-pilot-a/monitor.json"
d = json.load(open(p))
d["day1"] = datetime.datetime.now(datetime.timezone.utc).date().isoformat()
d["backup"] = "none"
with open(p + ".new", "w") as f:
    json.dump(d, f)
os.replace(p + ".new", p)
EOF
install -m 0700 /root/pilot-a/monitor.py /usr/local/sbin/musubi-pilot-monitor
install -m 0644 /opt/musubi-pilot/systemd/musubi-pilot-canary.timer /etc/systemd/system/
systemctl daemon-reload
systemctl restart musubi-pilot-canary.timer
systemctl list-timers 'musubi-pilot*' --no-pager
systemctl start musubi-pilot-monitor.service; journalctl -u musubi-pilot-monitor -n 3
```

Only the canary's **timer** is copied from the tool: its `.service` files are made for a user session and
would replace the host's. The new timer starts at the full hour, up to five minutes late, and may run once
at once, which the stopped canary answers without writing. Check: four `musubi-pilot` timers (canary, its
report, verifier, monitor) with their hours; the monitor reports `problems: []`.

### 3.10 Canary on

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

The old version refuses the migrated files (`accept log store: schema version 4 is newer than supported
2`), so the old image alone is not enough: it gets the files of 3.6 back. Nothing changes at Google or
Apple; the old node reads again whatever changed since.

### 4.1 Settle

Only after 3.10, and only if the new node still answers.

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
  "$APP:latest" restore --config /etc/musubi-syncd/config.json --from /backup &&
  versions "$KEEP/data-old" 3 5 2 && touch "$KEEP/restored"
```

Check: the id is `$OLD`; `restored control.db and 1 tenants … (restore marker M)`; versions 3, 5, 2. The files
go through the old version's own `restore`, not back by a plain copy: it moves the next position far above
every one the new node gave out. After a plain copy both nodes use the same positions, and creates at Google
fail with `remote_id_collision`. The old `restore` reads from a second, writable copy: this plain
copy has databases in WAL mode, which it cannot open on a read-only mount.

Then the switch, the third outage:

```sh
cp -p "$KEEP/config.json" /etc/musubi-pilot-a/config.json
cid=$(running)
[ -e "$KEEP/restored" ] && mkdir "$KEEP/data-new" && docker service scale --detach "$APP=0" && docker wait "$cid"
[ -e "$KEEP/restored" ] && stopped &&
  { [ -e "$KEEP/data-new/moved" ] ||
    { find "$vol" -mindepth 1 -maxdepth 1 -exec mv -t "$KEEP/data-new" {} + && touch "$KEEP/data-new/moved"; }; } &&
  find "$KEEP/data-old" -mindepth 1 -maxdepth 1 -exec mv -t "$vol" {} + &&
  docker service scale "$APP=1"
code
```

Without a finished `restore` the block does nothing and the new node runs on. Then give it its image back at once,
so that a restart does not start the old one: `docker tag <image id of 3.8> "$APP:latest"`.

Check: `docker wait` prints `0` (an error or another number only if the new node was not running properly),
then `401`; then 3.8 with the revision `$R`. The new node's files stay in `$KEEP/data-new` for the analysis.

If a move fails, the node stays at 0 with its files in two places. Do not scale it up by hand: fix the cause and
paste the block again from its line with `stopped` on. It goes on where it stopped and starts the node only when all
old files are back.

Dokploy still points at `C`, and its next deploy would bring the new version back. So set the branch
(`git push --force-with-lease origin "$R:refs/heads/deploy/pilot-a"`) and `REVISION=$R` back at once.

### 4.3 The rest

```sh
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
| Copy (3.6) | 1.1 to 3.0 s | about 3 s, under 15 s: the proxy comes on top |
| Deploy (3.7) | 0.3 to 0.9 s | about 2 s, under 30 s |
| Way back (4.2) | 1.1 to 2.5 s | about 3 s, under 30 s |
| `kill -9` (7.2, 7.3) | 5.3 to 6.1 s | about 6 s: Swarm waits 5 s before it starts a task again |

The rehearsal is the image of `C` on a machine busy with other work, five times there and four times back. The
size does not show: with 1216 items and a `main.db` of 10.8 MB (the host has 244 and 5.7 MB) it took 1.5, 0.3 and 1.3 s. The host's
column is an estimate. Above two minutes something is wrong: `docker service ps "$APP"`.

- **Google push.** Notifications sent while the node is down get `502` from the proxy and are lost; Google
  does not repeat them. The node does not rely on them: at start it asks for the changes of every
  collection with an open push channel (`catch_up`, `crates/musubi-engine/src/lib.rs`). The channels
  themselves live on, about seven days, and are renewed as before. After a way back the old node does not
  know the channels the new one opened and answers them `404` until they end; it opens its own.
- **iCloud and collections without push** are read by the next poll, at most 5 minutes after the start.
- **Waiting writes.** A write that was accepted is on disk before its answer, survives both a stop and a
  kill, and goes on at the start, also when that start migrates the files: in the rehearsal three writes without an
  answer and a waiting one were in the files when `C` took over, and each ended as one object. With the canary off
  there should be none, and 3.6 checks it for the way back. New writes get a connection error or
  `502`; the canary sends the same write again with the same key. Musubi is not connected to this node.
- **A write in flight at a kill** may have reached the provider without its answer coming back. The node
  then looks for it instead of sending it twice. For a **new Google contact** that takes **ten to twelve minutes**
  (11.5 in the rehearsal), because Google's list may lag that long (`PEOPLE_DELAY`, `crates/musubi-google/src/write.rs`); it is
  `sent` until then. This is so in the old version too.
- The outside uptime probe may report one short outage per stop.

## 6. No backup: the accepted risk

Decided by Filip on 2026-12-23: Pilot A serves only him, so it runs without backups outside the host.

**If the host or its disk is lost, the pilot starts again from nothing, and the writes the node had accepted
but not yet delivered are lost.** The originals of everything else are with Google and iCloud: a new node reads
them again after both accounts are connected anew. The history of changes, conflicts and canary results is lost
too, and the 14 days begin again. The copies in `$KEEP` do not help here, they are on the same disk; they
protect the deploy.

Backups come back as a gate (E4) before the first user other than Filip. The scripts and the runbook's sections
9 and 10 stay for that.

**The restore drill (E3)** is done on a made-up node instead of the host: `../research/pilot-a/restore-drill.md`.
It leaves unproven: a restore at the real size, about twelve times the drill's; real tokens under the host's
`token_key`; catching up with the real Google and iCloud after a restore; the host's own disk, kernel and the
image built by Dokploy; the way over S3 with `age`; and bringing up a new host.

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
2. In Dokploy, press the buttons of 3.7 (or let the agent do it).
3. After 3.7, save `/etc/musubi-pilot-a/config.json` in the password manager again: its `sentry.release` changed.
4. During the 14 days, change a pilot item in Google or iCloud about twice a week and answer one test invitation a week.

## 9. Proposal for the new 14 days

D is the day of the deploy and of the drills. **The clock starts on D+1 at 00:00 UTC**, if on D section 7
passed and the canary's first hours are clean. Days 1 to 14 are D+1
to D+14. The run of the old version counts for nothing any more.

| Gate | Judged how | By |
| --- | --- | --- |
| G1 nothing lost inbound | the verifier's report, daily after 05:00 UTC; every difference explained the same day | agent |
| G2 nothing lost or doubled outbound | the canary's day report after 00:30 UTC: all operations terminal, counts as expected; an `uncertain` or missing count fails the day | agent |
| G3 no writes elsewhere | the ledger's collections, plus the verifier's changes in real collections that nobody can account for | agent; owner for flagged items |
| G4 no `uncertain` over 1 h | the same report; up to twelve minutes of `sent` after a kill is normal | agent |
| G5 no unexplained error or restart | Rustrak groups and `docker service ps`, daily | agent |
| G6 drills | day 3: 7.1. Day 7: 7.2 and 7.3. No restore on day 10 (section 6) | agent |
| G7 push and polling alive | monitor: accounts `active`; days 7 and 14: every Google collection has an open channel | monitor, agent |
| G8 limits | monitor: WAL up to 64 MB, `reset_failures` 0, growth against D | monitor |
| G9 latency, reported only | the canary's medians and p95 on days 7 and 14 against Google 365/1719 ms and iCloud 560/774 ms; twice that is a P1 | agent |

One difference from the plan needs a yes: **a restart caused by the host** (Docker re-created the node three
times on 2026-12-21 between 03:05 and 03:29 UTC) does not fail G5 if the cause is in the host's log and the
day's reports are clean.

**What may be deployed without starting again:**

- anything outside the node: documents, the monitor, musubi-pilot, as long as no check gets weaker and no
  day goes without its report. A day without a verifier or canary report does not count and is added at
  the end;
- a fix of a P1 finding, with the copy of 9.1 first and the new image id in the pilot log.

**What starts the 14 days again:**

- every P0 (a loss, a double, a write outside the pilot collections, a node that will not start, a secret in
  a report), from the day after its fix;
- a fix that changes the file formats, the accept log, the outbox or how writes are delivered, even for a
  P1. The plan does not say this; without it the last days would test something else than the first;
- a way back by section 4.

Features wait. Work on `main` goes on; it is just not deployed.

### 9.1 The copy before a fix

The new version writes complete backups, so the node keeps running. It can only write into its volume; the
copy is moved out at once. The block needs no names from 3.1; the runbook (section 7 step 2) uses it too.

```sh
umask 077
APP=musubi-pilot-a-bsvqr9
cid=$(docker ps -q --filter "label=com.docker.swarm.service.name=$APP")
data=$(docker inspect "$cid" --format '{{range .Mounts}}{{if eq .Destination "/data"}}{{.Source}}{{end}}{{end}}')
B=/var/lib/musubi-pilot/before-fix-$(date -u +%Y%m%dT%H%M)
mkdir "$B" &&
  docker exec "$cid" musubi-syncd backup --config /etc/musubi-syncd/config.json --to /data/before-fix &&
  mv "${data:?}/before-fix" "$B/data" && docker save -o "$B/image.tar" "$APP:latest" && ls "$B" "$B/data"
echo "$B"
```

Check: `{"tenants":1}`, then `data`, `image.tar`, and in `data` a `backup-complete.json`. Note the last line, the
copy's directory, in the pilot log. If the fix is no good, the previous image goes back on the same files; this
is possible because a fix that changes their format starts the 14 days again. The copy is for files the fix
damaged or migrated: the runbook restores it (section 7, "Rolling back a deploy").

The runbook mounts this copy read-only (10.1 step 7), and that is right: `backup` writes its databases without a WAL, and
`C` opens them read-only. It is the plain copy of 3.6 that the old version cannot read this way (4.2); `C` refuses a
plain copy altogether, because it has no `backup-complete.json`.

## 10. What the rehearsal changed

A node of `ca516fe` with made-up data on the fake providers was taken through sections 3, 7 and 9.1 to `C` and back
through section 4, by running the blocks of this file, on 2026-12-23. A second one was migrated with writes in
flight, a third one was used for the restore drill, a fourth one had a `main.db` larger than the host's. The kills of 7.2 were
followed to their end on a fifth one. Earlier rehearsals the same day went to `ac27ab8` (the tree of `28a9952`).

| Found | Changed |
| --- | --- |
| After a plain copy back, the old node gave out positions the new one had used; a Google create failed with `remote_id_collision` | 4.2 uses the old version's `restore` |
| `restore` failed on the read-only copy (`unable to open database file`), and by then the node was down and its volume empty | 4.2 restores from a second, writable copy into a new directory while the node still runs; the stop only swaps the files |
| A write that waited in the copy of 3.6 was delivered by the new node and, after the way back, once more by the old one: two Google contacts | 3.6 lists the unfinished writes in the copy and gives no `copied` while there is one; with that, everything exists once after the way back |
| A write that failed for a missing login is sent after the next one, so it doubles the same way (found in review) | 3.6 counts it, with the reasons 3.3 compares with the code; 3.5 looks at the accounts before the stop |
| Right after `docker wait`, `docker ps` still listed the stopped node once, so 3.6 made no copy | `stopped` asks for the node's own lock instead |
| Without that copy, 4.2 restored nothing and still put an empty node in place | 4.2 needs a finished `restore`, 3.7 a finished copy |
| `docker wait` succeeds whatever the exit code, so a copy after an unclean stop counted as good (found in review) | 3.6 copies only after `exit 0` |
| `docker service scale` itself waits 5 seconds longer than the stop | `--detach` and `docker wait`, which also shows that the stop was clean |
| The old image and config were loaded while the node was down | moved before the stop |
| The version of a file is in its table `meta`, not in `user_version` | `versions` in 3.1 |
| `start … && journalctl` hides the log exactly when the start failed | `;` |
| The canary logs `accepted` only after the delivery, too late for a kill; a late `tail` waited forever | `run_until_write` waits for `planned` and ends with the run |
| A Google contact cut off by a kill needs ten to twelve minutes | 7.2 has a second block; sections 4.1 and 5 say it |
| The canary's timer would have used up the hour of the drill | 7.1 stops it, 7.2 starts it |
| The new tool's `.service` files do not fit the host | 3.9 copies the timer only |
| The write of 7.3 needs a `uid`, its delete a `base_rev` | in the blocks |

**What it could not show:**

- the hour before 3.6 was shortened, and the data is made up;
- Dokploy, systemd and Sentry were stand-ins: the build, the clicks, the timers and the monitor's report to
  Rustrak are first tried on the host. The monitor's own record had `problems: []`;
- the fakes answer in milliseconds, so one or two kills an hour hit a write; Google and iCloud are slower and
  more will;
- the made-up node had no Google push channel. What section 5 says about push is read from the code and its
  tests.

## 11. Afterwards

The pilot log gets `C`, the image id, the times of both outages, the counts before and after, and the results
of section 7. `$KEEP` with `$KEEP/data-new`, `/root/pilot-a` and the copies of 9.1 stay until the 14 days are
over; they hold personal data, so they are deleted then, with the owner's yes.
