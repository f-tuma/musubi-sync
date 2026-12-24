#!/usr/bin/env bash
# Power loss at every flush point with dm-log-writes (docs/plan/phase3.md
# chapter 9, K2; the method of xfstests generic/482). Run by the coordinator
# by hand, as root, in a throwaway VM: it creates loop devices and device-mapper
# targets. Guide: docs/research/phase3/powerloss.md, "dm-log-writes".
#
#   scripts/powerloss/dm-log-writes.sh <ext4|xfs|btrfs> <powerloss test binary> <replay-log>
#
# <powerloss test binary>: target/release/deps/powerloss-* built by
#   cargo test --release -p musubi-store-sqlite --features crash-points --test powerloss --no-run
# <replay-log>: src/log-writes/replay-log of xfstests.
#
# The workload: the node starts, accepts until crash point
# acceptlog-after-sync:$KILL_AT, kill -9, starts again (recovery over the
# page-cache tail), accepts until acceptlog-after-sync:$END_AT, kill -9. Every
# write reaches a dm-log-writes device. An accept that was answered leaves the
# mark a<position>: a batch written over the room of the log can end in a flush
# without a FUA write. Then the log is replayed to every FUA write (every
# fdatasync of a file that grew ends in one) and to every such mark, and at each
# the filesystem is mounted, the node starts and is checked (`powerloss_step`):
# the start does not stop, no key or position twice, a mutation found at one
# point is found at every later one, at a mark every accept acknowledged up to
# its position is in, and at the last point every acknowledged accept.
#
# H1=1 runs the plan's "kill, restart, repeat, power loss" instead: the first
# child accepts only (no `Sent` or `Outcome`, so any write holds an accept)
# and is killed at acceptlog-after-write:$KILL_AT (after `write`, before
# `fdatasync`), the second (`h1::powerloss_repeat_child`) starts over the
# page-cache tail, repeats every key the first one got no answer for with the
# same key, prints the answers and gets kill -9; then the mark `h1`. The power
# loss is the last point before `h1`: there every accept acknowledged so
# far, the repeats included, must be in. The replay and its other checks are
# the same.
#
# WAL=1 checks the commits of main.db instead, which can end in a flush without
# a FUA write: a child marks the log after each commit that returned
# (`wal::powerloss_wal_child`), and at each mark the tenant opens and has every
# commit up to it.
set -euo pipefail

fs=${1:?usage: dm-log-writes.sh <ext4|xfs|btrfs> <powerloss test binary> <replay-log>}
exe=$(realpath "${2:?test binary}")
replay=$(realpath "${3:?replay-log}")
KILL_AT=${KILL_AT:-60}
END_AT=${END_AT:-200}
H1=${H1:-0}
WAL=${WAL:-0}
[ "$(id -u)" = 0 ] || { echo "dm-log-writes: run as root in a VM" >&2; exit 1; }

work=$(mktemp -d /tmp/musubi-dmlog.XXXXXX)
mnt=$work/mnt
mkdir "$mnt"
truncate -s 1G "$work/data.img" "$work/replay.img" "$work/check.img"
truncate -s 8G "$work/log.img"
data=$(losetup -f --show "$work/data.img")
log=$(losetup -f --show "$work/log.img")
rdev=$(losetup -f --show "$work/replay.img")
cleanup() {
  umount "$mnt" 2>/dev/null || true
  dmsetup remove musubi-log 2>/dev/null || true
  losetup -d "$data" "$log" "$rdev" 2>/dev/null || true
}
trap cleanup EXIT

mkfs_opts=() mount_opts=()
case $fs in
  ext4) mkfs_opts=(-F -q) ;;
  xfs) mkfs_opts=(-f -q) ;;
  btrfs) mkfs_opts=(-f -q) mount_opts=(-o nodatacow) ;;
  *) echo "dm-log-writes: unknown filesystem $fs" >&2; exit 1 ;;
esac

dmsetup create musubi-log --table "0 $(blockdev --getsz "$data") log-writes $data $log"
dev=/dev/mapper/musubi-log
"mkfs.$fs" "${mkfs_opts[@]}" "$dev"
mount "${mount_opts[@]}" "$dev" "$mnt"

if [ "$WAL" = 1 ]; then
  MUSUBI_PL_WAL_DIR=$mnt/wal MUSUBI_PL_MARK=musubi-log \
    "$exe" wal::powerloss_wal_child --ignored --exact --nocapture --test-threads=1 | tee "$work/wal"
  commits=$(grep -o 'commits=[0-9]*' "$work/wal" | tail -n 1 | cut -d= -f2)
  umount "$mnt"
  dmsetup remove musubi-log
  for ((n = 1; n <= commits; n++)); do
    "$replay" --log "$log" --replay "$rdev" --end-mark "c$n"
    cp "$work/replay.img" "$work/check.img"
    cdev=$(losetup -f --show "$work/check.img")
    mount "${mount_opts[@]}" "$cdev" "$mnt"
    MUSUBI_PL_WAL_CHECK=$mnt/wal MUSUBI_PL_WAL_COMMITS=$n \
      "$exe" wal::powerloss_wal_step --ignored --exact --test-threads=1 >"$work/step" 2>&1 &&
      grep -q '1 passed' "$work/step" ||
      { echo "dm-log-writes: commit $n:" >&2; cat "$work/step" >&2; exit 1; }
    umount "$mnt"
    losetup -d "$cdev"
  done
  [ "${commits:-0}" -gt 0 ] || { echo "dm-log-writes: no commit" >&2; exit 1; }
  echo "dm-log-writes: ok fs=$fs commits=$commits"
  exit 0
fi

MUSUBI_PL_SETUP=$mnt/node "$exe" powerloss_step --ignored --exact --test-threads=1 >/dev/null
sync
# The node is set up before any fault, as in the LazyFS test: the replay
# starts here, not at mkfs (the setup itself is not crash-safe).
dmsetup message musubi-log 0 mark setup
# One child up to its stop line on stderr (a crash point, or the end of the
# repeats): stderr goes through a fifo so the kill waits for the line itself,
# not for a time. Lines before it are shown; a child that ends without it fails
# the run.
# child <round> <test> <stop line prefix> [VAR=value...]
child() {
  local round=$1 test=$2 stop=$3
  shift 3
  mkfifo "$work/err$round"
  env MUSUBI_PL_DIR="$mnt/node" MUSUBI_PL_ROUND="$round" MUSUBI_PL_MARK=musubi-log "$@" \
    "$exe" "$test" --ignored --exact --nocapture --test-threads=1 \
    >"$work/acked$round" 2>"$work/err$round" &
  local pid=$! line stopped=
  while IFS= read -r line; do
    [[ $line != "$stop"* ]] || { stopped=1; break; }
    printf '%s\n' "$line" >&2
  done <"$work/err$round"
  [ -n "$stopped" ] || { echo "dm-log-writes: $test ended before '$stop'" >&2; exit 1; }
  kill -9 "$pid"
  wait "$pid" || true
}
if [ "$H1" = 1 ]; then
  child 0 powerloss_child 'musubi-crashpoint: ' MUSUBI_CRASH_AT="acceptlog-after-write:$KILL_AT" \
    MUSUBI_PL_ACCEPTS_ONLY=1
  child 1 h1::powerloss_repeat_child 'musubi-pl: repeated ' MUSUBI_PL_REPEAT="$work/acked0"
  dmsetup message musubi-log 0 mark h1
  # A repeat answered from the recovered tail is what H1 is about.
  grep -q 'repeat .* duplicate$' "$work/acked1" ||
    { echo "dm-log-writes: H1: no repeat found its key in the tail" >&2; exit 1; }
else
  child 0 powerloss_child 'musubi-crashpoint: ' MUSUBI_CRASH_AT="acceptlog-after-sync:$KILL_AT"
  child 1 powerloss_child 'musubi-crashpoint: ' MUSUBI_CRASH_AT="acceptlog-after-sync:$END_AT"
fi
cat "$work/acked0" "$work/acked1" >"$work/acked"
umount "$mnt"
dmsetup message musubi-log 0 mark end
dmsetup remove musubi-log

# Replay to every point after the setup; check a copy, so the check's own
# writes never reach the next replay.
"$replay" --log "$log" --replay "$rdev" --end-mark setup
end=$("$replay" --log "$log" --find --end-mark end | cut -d@ -f1)
cur=$("$replay" --log "$log" --find --end-mark setup | cut -d@ -f1)
fuas=()
while next=$("$replay" --log "$log" --find --next-fua --start-entry "$((cur + 1))" | cut -d@ -f1) &&
  [ -n "$next" ] && [ "$next" -lt "$end" ]; do
  fuas+=("$next")
  cur=$next
done
declare -A to=() # The acknowledged position at the entry of its mark.
while read -r pos; do
  e=$("$replay" --log "$log" --find --end-mark "a$pos" | cut -d@ -f1)
  [ -n "$e" ] || { echo "dm-log-writes: no mark of the accept at $pos" >&2; exit 1; }
  to[$e]=$pos
done < <(grep -oE 'acked [^ ]+ [^ ]+ [0-9]+$' "$work/acked" | cut -d' ' -f4)
[ "${#to[@]}" -gt 0 ] || { echo "dm-log-writes: no acknowledged accept" >&2; exit 1; }
mapfile -t at < <(printf '%s\n' "${fuas[@]}" "${!to[@]}" | sort -nu)
# H1: the power loss is the last point before the mark `h1`.
h1_at=
if [ "$H1" = 1 ]; then
  h1=$("$replay" --log "$log" --find --end-mark h1 | cut -d@ -f1)
  for e in "${at[@]}"; do [ "$e" -lt "$h1" ] && h1_at=$e; done
  [ -n "$h1_at" ] || { echo "dm-log-writes: no point before the mark h1" >&2; exit 1; }
fi
points=0
for next in "${at[@]}"; do
  "$replay" --log "$log" --replay "$rdev" --limit "$((next + 1))"
  cp "$work/replay.img" "$work/check.img"
  cdev=$(losetup -f --show "$work/check.img")
  mount "${mount_opts[@]}" "$cdev" "$mnt"
  acked=()
  [ -z "${to[$next]:-}" ] || acked=(MUSUBI_PL_ACKED="$work/acked" MUSUBI_PL_ACKED_TO="${to[$next]}")
  [ "$next" = "$h1_at" ] && acked=(MUSUBI_PL_ACKED="$work/acked")
  env MUSUBI_PL_CHECK="$mnt/node" MUSUBI_PL_FOUND="$work/found" "${acked[@]}" \
    "$exe" powerloss_step --ignored --exact --nocapture --test-threads=1 | grep -o 'powerloss-step:.*' |
    sed "s/^/entry $next: /" | tee -a "$work/tails"
  umount "$mnt"
  losetup -d "$cdev"
  points=$((points + 1))
done
# The final state: everything acknowledged is in.
"$replay" --log "$log" --replay "$rdev" --limit "$((end + 1))"
mount "${mount_opts[@]}" "$rdev" "$mnt"
MUSUBI_PL_CHECK=$mnt/node MUSUBI_PL_FOUND=$work/found MUSUBI_PL_ACKED=$work/acked \
  "$exe" powerloss_step --ignored --exact --nocapture --test-threads=1 | grep -o 'powerloss-step:.*'
umount "$mnt"
[ "${#fuas[@]}" -gt 0 ] || { echo "dm-log-writes: no FUA point replayed" >&2; exit 1; }
echo "dm-log-writes: ok fs=$fs points=$points fua=${#fuas[@]} acked=$(grep -c 'acked ' "$work/acked")"
if [ "$H1" = 1 ]; then
  echo "dm-log-writes: h1 repeated=$(grep -c 'acked ' "$work/acked1")" \
    "duplicates=$(grep -c 'repeat .* duplicate$' "$work/acked1")" \
    "point $(grep "^entry $h1_at: " "$work/tails")"
fi
cut -d' ' -f3- "$work/tails" | sort | uniq -c
