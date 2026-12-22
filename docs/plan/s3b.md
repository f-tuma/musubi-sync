# S3b: a series and its exceptions at a provider that keeps them apart

Status: planned; next package after PR #134. Google Calendar keeps a changed or cancelled occurrence as an event of its own. iCloud and CalDAV keep the whole series in one object and are not concerned.

## What holds today

- **iCloud, CalDAV.** A series that moves (`start`, `timeZone`, `showWithoutTime`) takes its exceptions along: each keeps its own content, time and length, and only the occurrence it belongs to moves (`musubi-engine/src/series.rs`, `musubi-ical/src/ical/write/reframe.rs`). Named tests: `every_real_series_moves_with_its_exceptions`, `a_series_moves_with_its_exceptions_at_the_fake_icloud`.
- **Google.** The same edit is refused at accept with `unsupported_field` and the fields `start` (or the other moved member) and `recurrenceOverrides` whenever the series has a changed or cancelled occurrence (`movable` in `musubi-engine/src/accept.rs`). A series without one moves.
- **Why refused.** Google's documentation does not say what becomes of the exceptions when their series moves, and nobody has measured it. A change of the title is known to overwrite titles of exceptions (musubi, `docs/audits/calendar-google-series-live-acceptance.md`, 2026-09-08), so exceptions cannot be assumed to survive.
- **Not measured either.** A change of the rule alone is still accepted for such a series.

## The behaviour to reach

Decided by the owner on 2026-09-08 (the content of exceptions is preserved) and confirmed for this case: a series that moves keeps every exception's own content, time and length, at Google as elsewhere.

1. Send the change of the series.
2. Read the instances of the series that had an exception.
3. Compare each with what the accepted document says. Google's own result stands where it is equal.
4. Put back each one that Google changed or dropped, as a write of its own in the same delivery.
5. The delivery is `synced` only when all of them hold. Until then the series is `pending`; a permanent refusal of one exception names it.

## What it needs

The delivery becomes several writes, and a crash between any two of them must not lose an exception: once the series is written, Google may hold the only copy that is still wrong. The accept log keeps the patch, but not which exceptions were already put back.

- An additive table in `main.db` for the pending exceptions of a series: placement, entity, mutation, occurrence, wanted document, state. A binary that does not know it refuses the file, as for `MAIN_V4` and `MAIN_V5`.
- `hand_over` (`musubi-engine/src/deliver.rs`) writes and reads that table. This also closes the two cases its comment lists: an occurrence shown twice until the retry, and a resend that Google refuses because an instance changed since.
- `ingest` applies a pending exception instead of taking the provider's state for an edit of the user.
- `movable` goes, together with `Apart`.

The frozen contract v0.1 does not change.

## First step: the measurement

`scripts/live/series_move.py run google --account <test account> --config <file> --out <new dir>`, started by the owner, on the Google test calendar only. It answers what Google does with a moved, a cancelled and a renamed occurrence when the series starts an hour later, a day later, repeats by another rule, or changes its zone, and whether exceptions written again hold. The result goes to `docs/research/`, and the fake Google (`musubi-testkit/src/google.rs`) then behaves as measured. If M4 shows that a change of the rule drops exceptions, that edit goes the same way.

## Tests

1. **First:** `a_google_series_with_a_changed_occurrence_does_not_move` (`musubi-syncd/tests/series_move.rs`) turns into its opposite. Standup on Mondays at 9:00; 9 November moved to 14:00, 16 November cancelled, 23 November renamed "Demo". The series moves to 10:00. Afterwards, at Google and in the store: 9 November at 14:00, 16 November cancelled, 23 November "Demo" at 10:00, the others at 10:00.
2. The same with a fake that keeps, drops and overwrites the exceptions, whatever the measurement says.
3. The node is killed after each write of the sequence: the end state is the same, with no exception written twice or lost.
4. Google refuses one exception for good: the delivery ends as failed with that occurrence named, never as `synced`.
5. Someone edits an exception at Google between two writes of the sequence: a conflict, not an overwrite.
