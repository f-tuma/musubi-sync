# What Google does with the changed occurrences of a series that moves

Status: measured on 2026-12-27 with `scripts/live/series_move.py` on a test
calendar (156 requests, everything deleted afterwards). Plan:
[S3b](../plan/s3b.md). The fake Google models it (`FIDELITY.md`), and its
tests carry the names of the cases (`google_server/series.rs`).

The series: weekly at 9:00 in Prague, five times; the second occurrence moved
to 14:00, the third cancelled, the fourth renamed. Each case is one `PATCH` of
the series, read back three times. The three reads agree: the effect is
immediate.

## Measured

| Case | `PATCH` of the series | The exceptions |
| --- | --- | --- |
| M1 | an hour later | dropped: five plain occurrences with new ids |
| M2 | the three exceptions written again after M1, under the new ids | hold (`200`, `204`, `200`) |
| M3 | a day later | dropped |
| M4 | every other week | the cancelled one, still in the rule, stays; the moved and the renamed one are dropped |
| M5 | 9:00 in New York | dropped |
| M6, M7 | `COUNT` 4, `COUNT` 8 | stay, with their ids |
| M8 | the same `UNTIL` as a date | stay, with their ids |
| M9 | an hour later, `UNTIL` as it was | dropped; the last occurrence is gone, as the rule says |
| M10 | an hour later, `UNTIL` too | dropped; all five occur |

- A dropped exception answers `events.get` with `200` and `cancelled`: its last
  summary and times, no `originalStartTime` and no `recurringEventId`.
- E1: every occurrence has the etag of the series. E2: a write of one
  occurrence with that etag is `200` and changes the etag of the series and of
  every occurrence; a delta lists the series and the written occurrence.
- E3, E4: the etag from before is `412` for every other occurrence and for the
  series.

## Inferred

An exception survives exactly when its original start is still an occurrence of
the changed series. All ten cases agree with it.

## Not measured

- A start change after which an old original start is still an occurrence, for
  example a daily series moved by a day. musubi refuses that move of a series
  with changed occurrences.
- What a delta lists of the dropped exceptions. musubi works with either.
- An `EXDATE` in the same `PATCH` as the new start. Google documents `EXDATE`
  lines in `recurrence`; musubi reads the series back and shows what it holds.
