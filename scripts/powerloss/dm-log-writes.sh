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
# write reaches a dm-log-writes device. Then the log is replayed to every FUA
# write (every fdatasync of the log and the WAL ends in one), and at each the
# filesystem is mounted, the node starts and is checked (`powerloss_step`):
# the start does not stop, no key or position twice, a mutation found at one
# point is found at every later one, and at the last point every acknowledged
# accept is in.
set -euo pipefail

fs=${1:?usage: dm-log-writes.sh <ext4|xfs|btrfs> <powerloss test binary> <replay-log>}
exe=$(realpath "${2:?test binary}")
replay=$(realpath "${3:?replay-log}")
KILL_AT=${KILL_AT:-60}
END_AT=${END_AT:-200}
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

MUSUBI_PL_SETUP=$mnt/node "$exe" powerloss_step --ignored --exact --test-threads=1 >/dev/null
sync
# The node is set up before any fault, as in the LazyFS test: the replay
# starts here, not at mkfs (the setup itself is not crash-safe).
dmsetup message musubi-log 0 mark setup
# One child up to its crash point: stderr goes through a fifo so the kill
# waits for the point itself, not for a time.
child() {
  local round=$1 at=$2
  mkfifo "$work/err$round"
  MUSUBI_PL_DIR=$mnt/node MUSUBI_PL_ROUND=$round MUSUBI_CRASH_AT=acceptlog-after-sync:$at \
    "$exe" powerloss_child --ignored --exact --nocapture --test-threads=1 \
    >"$work/acked$round" 2>"$work/err$round" &
  local pid=$!
  grep -m1 -q '^musubi-crashpoint: ' "$work/err$round"
  kill -9 "$pid"
  wait "$pid" || true
}
child 0 "$KILL_AT"
child 1 "$END_AT"
cat "$work/acked0" "$work/acked1" >"$work/acked"
umount "$mnt"
dmsetup message musubi-log 0 mark end
dmsetup remove musubi-log

# Replay to every FUA write after the setup; check a copy, so the check's own
# writes never reach the next replay.
"$replay" --log "$log" --replay "$rdev" --end-mark setup
end=$("$replay" --log "$log" --find --end-mark end | cut -d@ -f1)
cur=$("$replay" --log "$log" --find --end-mark setup | cut -d@ -f1)
points=0
while next=$("$replay" --log "$log" --find --next-fua --start-entry "$((cur + 1))" | cut -d@ -f1) &&
  [ -n "$next" ] && [ "$next" -lt "$end" ]; do
  "$replay" --log "$log" --replay "$rdev" --limit "$((next + 1))"
  cp "$work/replay.img" "$work/check.img"
  cdev=$(losetup -f --show "$work/check.img")
  mount "${mount_opts[@]}" "$cdev" "$mnt"
  MUSUBI_PL_CHECK=$mnt/node MUSUBI_PL_FOUND=$work/found \
    "$exe" powerloss_step --ignored --exact --nocapture --test-threads=1 | grep -o 'powerloss-step:.*' |
    sed "s/^/entry $next: /" | tee -a "$work/tails"
  umount "$mnt"
  losetup -d "$cdev"
  points=$((points + 1))
  cur=$next
done
# The final state: everything acknowledged is in.
"$replay" --log "$log" --replay "$rdev" --limit "$((end + 1))"
mount "${mount_opts[@]}" "$rdev" "$mnt"
MUSUBI_PL_CHECK=$mnt/node MUSUBI_PL_FOUND=$work/found MUSUBI_PL_ACKED=$work/acked \
  "$exe" powerloss_step --ignored --exact --nocapture --test-threads=1 | grep -o 'powerloss-step:.*'
umount "$mnt"
[ "$points" -gt 0 ] || { echo "dm-log-writes: no FUA point replayed" >&2; exit 1; }
echo "dm-log-writes: ok fs=$fs points=$points acked=$(grep -c '^acked' "$work/acked")"
cut -d' ' -f3- "$work/tails" | sort | uniq -c
