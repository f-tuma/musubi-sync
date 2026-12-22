#!/usr/bin/env bash
# Daily Pilot A backup (E4) on the pilot host, `docs/ops/pilot-a.md` section 9.
#
#   make    the node writes a complete backup into the volume `musubi-pilot-backup`; it is encrypted
#           to the owner's age key and put into the volume `musubi-pilot-offsite`, which a Dokploy
#           volume backup sends to S3.
#   verify  after Dokploy's run: the newest archive in S3 holds today's encrypted backup, byte for
#           byte. Records the day, which `monitor.py` checks.
#
# `musubi-pilot-offsite` holds only whole encrypted backups named <day>.tar.age, and from the first
# run on never none: Dokploy archives whatever is there, whenever it runs. Anything unexpected ends
# the run with an error and leaves the unit failed.
set -euo pipefail
shopt -s nullglob
# APP (Dokploy App Name), RECIPIENT (age public key), S3 (rclone path of the archives).
. /etc/musubi-pilot-a/backup.env
# The read-only S3 key of `verify`.
export RCLONE_CONFIG=/etc/musubi-pilot-a/rclone.conf
STATE=/var/lib/musubi-pilot
KEEP_LOCAL=3
KEEP_S3=14 # "Keep Latest" of the Dokploy volume backup

fail() { echo "$*" >&2; exit 1; }
mountpoint() { docker volume inspect "$1" --format '{{.Mountpoint}}'; }

# The files of a completion record (`backup.rs`) as `sha256sum --check` reads them.
recorded_hashes() {
  python3 -c 'import json, sys
files = json.load(sys.stdin)["files"]
print(files["control.db"]["sha256"] + "  control.db")
for tenant, of in files["tenants"].items():
    for name in ("main.db", "outbox.db"):
        print(of[name]["sha256"] + "  tenants/" + tenant + "/" + name)'
}

make() {
  local cid dirs
  # What a killed run of this script left. A <day>.partial directory belongs to the node, which may
  # still be writing it after its client died; the node clears its own leftovers.
  rm -f -- "$vol"/????-??-??.tar.age.partial
  # The node writes $day.partial and renames it once it is complete and synced, so an existing $day
  # is a complete backup of an earlier run that failed later. If that run's backup is still being
  # written, the node finishes it first and then refuses this one: $day exists then as well.
  if [ ! -e "$vol/$day" ]; then
    cid=$(docker ps -q --filter "label=com.docker.swarm.service.name=$APP")
    [ "$(grep -c . <<<"$cid")" -eq 1 ] || fail "expected one running $APP container"
    docker exec "$cid" musubi-syncd backup --config /etc/musubi-syncd/config.json --to "/backup/$day" ||
      [ -e "$vol/$day" ] || fail "the node made no backup"
  fi
  # An image from before the record existed makes backups that restore refuses.
  [ -e "$vol/$day/backup-complete.json" ] || fail "$vol/$day has no backup-complete.json: not restorable"
  # The record holds the SHA-256 of every file as the node wrote it. A file that was damaged or lost
  # since then must not replace the good archive of an earlier day.
  (cd "$vol/$day" && recorded_hashes <backup-complete.json | sha256sum --check --strict --quiet) ||
    fail "$vol/$day is not what the node wrote"
  dirs=("$vol"/????-??-??)
  if [ "${#dirs[@]}" -gt "$KEEP_LOCAL" ]; then
    rm -rf -- "${dirs[@]:0:${#dirs[@]}-KEEP_LOCAL}"
  fi
  if [ ! -e "$offsite/$day.tar.age" ]; then
    tar -C "$vol" -c "$day" | age -r "$RECIPIENT" >"$vol/$day.tar.age.partial"
    sync "$vol/$day.tar.age.partial"
    # A hard link appears whole or not at all, and fails across filesystems instead of copying.
    ln "$vol/$day.tar.age.partial" "$offsite/$day.tar.age"
    rm -- "$vol/$day.tar.age.partial"
  fi
  for f in "$offsite"/*; do
    if [ "$f" != "$offsite/$day.tar.age" ]; then rm -rf -- "$f"; fi
  done
  sync -f "$offsite"
}

verify() {
  local archives newest want got
  [ -e "$offsite/$day.tar.age" ] || fail "no backup was made on $day"
  archives=$(rclone lsf --files-only --include 'musubi-pilot-offsite-*.tar' "$S3" | sort)
  newest=$(tail -n 1 <<<"$archives")
  [ -n "$newest" ] || fail "no archive in S3"
  want=$(sha256sum <"$offsite/$day.tar.age")
  got=$(rclone cat "$S3/$newest" | tar -xO "./$day.tar.age" | sha256sum) ||
    fail "$newest does not hold the backup of $day"
  [ "$got" = "$want" ] || fail "$newest holds another backup of $day"
  [ "$(wc -l <<<"$archives")" -le "$KEEP_S3" ] || fail "S3 keeps more than $KEEP_S3 archives"
  echo "$day" >"$STATE/backup-verified.tmp"
  mv -- "$STATE/backup-verified.tmp" "$STATE/backup-verified"
  echo "$newest holds the backup of $day"
}

umask 077
# One run at a time, whoever starts it; a second one waits.
exec 9>"$STATE/backup.lock"
flock 9
day=$(date -u +%F)
vol=$(mountpoint musubi-pilot-backup)
offsite=$(mountpoint musubi-pilot-offsite)
case "${1:-}" in
  make | verify) "$1" ;;
  *) fail "usage: ${0##*/} make|verify" ;;
esac
