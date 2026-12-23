# Pilot A: restore drill (gate E3)

Done on 2026-12-23 on a **made-up node**, not on the pilot host: Pilot A runs without backups by the owner's
decision of that day (`docs/plan/pilot-a.md` 2.3). It shows that `backup` and `restore` of the version to be
deployed work, for the copies made before a fix and for the day backups come back.

**Commit:** `ac27ab8358abc2220929061327b8998840669e31`, the same tree as `28a9952`. The deployed commit will be a
later one; the drill is repeated with it (`docs/ops/pilot-a-redeploy.md` section 1).

## Set-up

Docker 29 with Swarm inside one container on the development machine; the image of the commit as service
`musubi-pilot-a-bsvqr9`; one tenant with a Google and an iCloud account against the repository's fake providers,
seven collections, 118 items after one canary run. Made-up data only.

## Steps and results

| Step | Result |
| --- | --- |
| Canary run, then the block of `pilot-a-redeploy.md` 9.1 on the running node | `{"tenants":1}`, files with `backup-complete.json` |
| Copy off the node to another file system and back, readable by uid 10001 | `restore` checks size and SHA-256 of every file and accepted it |
| One event created after the backup, `synced` | mutation 61, 119 items |
| Stop the node; copy its `accept-log` into an empty volume; `restore --from <copy>` without network | `restored control.db and 1 tenants` (restore marker 63), `by id and by their 1 idempotency keys` |
| Start the result with `--network none` | no name resolves; 118 entities and 118 items, as `backup_content.py` counts in the backup; both accounts `active` |
| A new event on it | position 64, above the marker; stays `sent`, it cannot reach the provider |
| `restore` once more into another empty volume, which becomes the service's `/data` | one node on the new volume, 118 and 118, both accounts `active` |
| The lost mutation, by its id and by a retry with its key | `410 lost_in_restore` both times |
| A new event | position 64, `synced` at the first attempt |
| Objects at the fake Google afterwards | the lost event once, the one after the restore once, the one of the node without network none; the node reads the lost one again, 120 items |

Passed.

## What this leaves unproven

- a restore at the real size: the pilot's `main.db` is about twelve times this one;
- the real tokens under the host's `token_key`;
- catching up with the real Google and iCloud after a restore, push channels included;
- the host's own disk and kernel, and the image built by Dokploy;
- the way over S3 with `age` (runbook sections 9 and 10.2);
- bringing up a new host after the old one is lost.
