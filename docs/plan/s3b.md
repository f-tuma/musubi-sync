# S3b: a series and its exceptions at a provider that keeps them apart

Status: in progress. Done: the table of pending exceptions (`MAIN_V8`) with its store operations; the refusals of `MAIN_V9`; the hand-over of an occurrence writes and reads it, from the delivery and from every incoming page (`musubi-engine/src/exceptions.rs`); an occurrence edited at Google during our write, or refused by it, is told apart. Open: the measurement below and the series that move. Google Calendar keeps a changed or cancelled occurrence as an event of its own. iCloud and CalDAV keep the whole series in one object and are not concerned.

## What holds today

- **iCloud, CalDAV.** A series that moves (`start`, `timeZone`, `showWithoutTime`) takes its exceptions along: each keeps its own content, time and length, and only the occurrence it belongs to moves. An occurrence the edited series still has keeps its exception; the others go in order to the next one. A cancelled one without an occurrence goes, a changed one refuses the edit. The `UNTIL` of a rule follows the dates: where the occurrences stay on their dates the last date stays and none is added after it, where they go to other dates the end goes with them (`musubi-model/src/series.rs`, `musubi-engine/src/series.rs`, `musubi-ical/src/ical/write/reframe.rs`). Named tests: `every_exception_stays_with_its_occurrence`, `every_real_series_moves_with_its_exceptions`, `a_series_moves_with_its_exceptions_at_the_fake_icloud`.
- **Google.** The same edit is refused at accept with `unsupported_field` and the fields `start` (or the other changed member, the rules too) and `recurrenceOverrides` whenever the series has a changed or cancelled occurrence (`movable` in `musubi-engine/src/accept.rs`). A series without one moves.
- **Why refused.** Google's documentation does not say what becomes of the exceptions when their series moves or gets another rule, and nobody has measured it. A change of the title is known to overwrite titles of exceptions (musubi, `docs/audits/calendar-google-series-live-acceptance.md`, 2026-09-08), so exceptions cannot be assumed to survive.

## The behaviour to reach

Decided by the owner on 2026-09-08 (the content of exceptions is preserved) and confirmed for this case: a series that moves keeps every exception's own content, time and length, at Google as elsewhere.

1. Send the change of the series.
2. Read the instances of the series that had an exception.
3. Compare each with what the accepted document says. Google's own result stands where it is equal.
4. Put back each one that Google changed or dropped, as a write of its own in the same delivery.
5. The delivery is `synced` only when all of them hold. Until then the series is `pending`; a permanent refusal of one exception names it.

## What it needs

The delivery becomes several writes, and a crash between any two of them must not lose an exception: once the series is written, Google may hold the only copy that is still wrong. The accept log keeps the patch, but not which exceptions were already put back.

- An additive table in `main.db` for the pending exceptions of a series, `pending_exceptions` (`MAIN_V8`): placement, entity, mutation, occurrence, the provider's key of the exception, wanted document, state. A binary that does not know it refuses the file, as for `MAIN_V4` and `MAIN_V5`. The wanted document is whole, not a patch of the series, so it holds after the series moved, and a new state needs no migration: both are for the steps 2 to 4 above.
- Done: a write of the series records the occurrences it makes events of their own before it goes out, and marks them once Google confirmed it. Any page that shows such an event takes the occurrence out of the series in the same transaction, the delivery's own read as well as a sync: an occurrence is never in both, also when the read after the write failed.
- Done: an event that does not hold what we sent, while the write has no answer, is an edit made at Google, and so is one the write finds changed or cancelled. The event of the provider is kept and leaves the series, ours of the occurrence is a conflict on the series (`recurrenceOverrides/<occurrence>`), and the rest of the edit is delivered; an edit of that occurrence alone ends as `conflict`. An occurrence our own earlier write made, its answer lost, is taken over before the next write goes out.
- Done: a refused occurrence is named in the reason of the failed delivery. An edit whose occurrences Google took before the refusal is delivered, the others fail. The refusal and the entity without the edit are one transaction (`refused_deliveries`, `MAIN_V9`): no reader and no kill sees one without the other.
- Done: our version of a conflict about an occurrence that is an event of its own is restored to that event, whole and over what the event is now, also when it was moved or cancelled at Google, or deleted here (`musubi-engine/src/restore.rs`): where a conflict is about it, a deleted occurrence is read back cancelled before its deletion is reported (`deliver/record.rs`); any other deletion costs no read, there or in the sync that lists it cancelled (`asof.rs`), and the series leaves the day out from what we know ourselves until Google shows what it keeps (`Versions.confirmed`). While the deletion has not reached Google, or Google has not shown since what it keeps, which a sync that began before the deletion does not, a restore answers `503 busy` and the conflict keeps our version. Only for a deleted series or an occurrence the series no longer has does it answer `422 not_restorable` and close the conflict.
- `movable` goes, together with `Apart`.

The frozen contract v0.1 does not change.

## First step: the measurement

`scripts/live/series_move.py run google --account <test account> --config <file> --out <new dir>`, started by the owner, on the Google test calendar only. It answers what Google does with a moved, a cancelled and a renamed occurrence when the series starts an hour later, a day later, repeats by another rule (one that still has every exception, too), or changes its zone, whether exceptions written again hold, and what becomes of the last occurrence when only the start of a series with an `UNTIL` moves. It also answers what `events.patch` of an unchanged occurrence does: whose etag that occurrence has, what becomes of the etags of the series and of the other occurrences, and whether an etag read before is still accepted. Without a refresh token in the configuration the script opens Google's consent page itself; a run takes about four minutes after that. The result goes to `docs/research/`, and the fake Google (`musubi-testkit/src/google.rs`) then behaves as measured. An edit the measurement shows to keep the exceptions is accepted again, before the rest of this package.

## Tests

1. **First:** `a_google_series_with_a_changed_occurrence_does_not_move` (`musubi-syncd/tests/series_move.rs`) turns into its opposite. Standup on Mondays at 9:00; 9 November moved to 14:00, 16 November cancelled, 23 November renamed "Demo". The series moves to 10:00. Afterwards, at Google and in the store: 9 November at 14:00, 16 November cancelled, 23 November "Demo" at 10:00, the others at 10:00. The same for a change of the rule alone.
2. The same with a fake that keeps, drops and overwrites the exceptions, whatever the measurement says.
3. (`musubi-syncd/tests/crash_exceptions.rs`, for an update of a series that does not move.) The node is killed after each write of the sequence: the end state is the same, with no exception written twice or lost.
4. (`a_refused_occurrence_is_named_and_never_reported_synced`, `musubi-syncd/tests/series_move.rs`, for a series that does not move.) Google refuses one exception for good: the delivery ends as failed with that occurrence named, never as `synced`.
5. (`an_occurrence_edited_at_google_between_two_writes_is_a_conflict`, the same.) Someone edits an exception at Google between two writes of the sequence: a conflict, not an overwrite.
