//! Which occurrence of an edited series each of its exceptions belongs to.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ToSpan};
use musubi_model::MutationError;
use musubi_model::patch::Map;
use musubi_model::series::{SeriesMove, anchor};
use musubi_recurrence::{Series, expand, recurrence_id};
use serde_json::Value;

use super::{OVERRIDES, RULES, unsupported, until, zone};

/// Where an exception is after an edit of its series.
pub(super) enum Place {
    At(DateTime),
    /// The edit ends the series before it.
    Ended,
    /// The edited series has no such occurrence.
    Nowhere,
}

/// The occurrences of a series before and after an edit.
pub(super) struct Places {
    shift: Option<SeriesMove>,
    old: Occurrences,
    new: Occurrences,
    pairs: BTreeMap<DateTime, DateTime>,
    /// The occurrences keep their days, whatever the start does.
    stays: bool,
    /// The client gave the series another rule, and so its end.
    another_rule: bool,
}

impl Places {
    /// `keys`: the exceptions to place.
    ///
    /// Where the client gave the rule other days and those are the old ones
    /// moved as far as the start, it is the whole series that moved, and each
    /// occurrence went that far, also onto a day both rules have.
    pub(super) fn between(
        old: &Map,
        new: &Map,
        another_rule: bool,
        keys: impl Iterator<Item = DateTime>,
    ) -> Result<Self, MutationError> {
        let shift = SeriesMove::between(old, new);
        let last = keys.flat_map(|k| [Some(k), shift.and_then(|s| s.key(k))]);
        let last = last.flatten().max();
        let (was, now) = (Occurrences::of(old, last)?, Occurrences::of(new, last)?);
        let whole = shift.filter(|_| until::other_days(old, new));
        let pairs = whole
            .and_then(|s| was.moved_to(&now, s))
            .or_else(|| Some(shift?.pairs(&was.on, &now.on)))
            .unwrap_or_default();
        let own_day = |k: DateTime| shift.and_then(|s| s.same_day(k));
        let kept = |(k, at): &(&DateTime, &DateTime)| k == at || own_day(**k) == Some(**at);
        let stays = pairs.iter().filter(kept).count() * 2 > pairs.len();
        Ok(Self {
            shift,
            old: was,
            new: now,
            pairs,
            stays,
            another_rule,
        })
    }

    /// The place of the exception `k`, which is `excluded` or has content.
    pub(super) fn of(&self, k: DateTime, excluded: bool) -> Place {
        let was = self.old.civil(k);
        if let Some(at) = self.pairs.get(&was) {
            // The time as it was written, where a clock change reads it as another.
            let shift = self.shift.as_ref();
            let written = [
                Some(k),
                shift.and_then(|s| s.same_day(k)),
                shift.and_then(|s| s.key(k)),
            ];
            let mut written = written.into_iter().flatten();
            return Place::At(written.find(|t| self.new.civil(*t) == *at).unwrap_or(*at));
        }
        let to = self.shift.and_then(|s| match self.stays {
            true => s.same_day(k),
            false => s.key(k),
        });
        let Some(to) = to else {
            return Place::Nowhere;
        };
        let before_end = self.old.end.is_none_or(|end| was <= end);
        let after_end = self.new.end.is_some_and(|end| self.new.civil(to) > end);
        if self.another_rule && before_end && after_end {
            return Place::Ended;
        }
        // A date of its own (an RDATE) was never one of the rule's.
        match excluded || self.old.on.contains(&was) {
            true => Place::Nowhere,
            false => Place::At(to),
        }
    }
}

/// The occurrences the rules of a series give, without its exceptions, on
/// its own clock.
struct Occurrences {
    zone: Option<TimeZone>,
    on: BTreeSet<DateTime>,
    /// The last one, of a series that ends.
    end: Option<DateTime>,
}

impl Occurrences {
    /// Those of `item` up to `last` and the next ones after it.
    fn of(item: &Map, last: Option<DateTime>) -> Result<Self, MutationError> {
        // In a zone that is not known the rules still hold on the wall clock.
        let mut out = Self {
            zone: zone(item).flatten(),
            on: BTreeSet::new(),
            end: None,
        };
        let (Some(start), Some(last)) = (anchor(item), last) else {
            return Ok(out);
        };
        let rules = |k: &str| -> Vec<String> {
            let v = item.get(k).and_then(Value::as_array);
            let texts = v.into_iter().flatten().filter_map(Value::as_str);
            texts.map(str::to_owned).collect()
        };
        let [rules, exrules] = RULES.map(rules);
        let yearly = rules.iter().any(|r| r.contains("YEARLY"));
        // A leap day comes back after eight years at most.
        let next = if yearly { 10.years() } else { 400.days() };
        let ends = rules.iter().all(|r| until::ends(r));
        let series = Series {
            start,
            zone: out.zone.clone(),
            duration: Span::new(),
            rules,
            exrules,
            rdates: Vec::new(),
            exdates: Vec::new(),
            overrides: Vec::new(),
        };
        let unknown = || unsupported(vec![OVERRIDES.to_owned()]);
        let to = last.max(start).saturating_add(next);
        let to = recurrence_id(to, None).map_err(|_| unknown())?;
        let all = expand(&series, Timestamp::MIN..to, usize::MAX).map_err(|e| {
            tracing::warn!(error = %e, "a series with exceptions does not expand; its edit is refused");
            unknown()
        })?;
        out.on = all.into_iter().map(|i| out.wall(i.recurrence_id)).collect();
        out.end = out.on.last().copied().filter(|_| ends);
        Ok(out)
    }

    /// Each occurrence with the one `by` leads to, if those are all of `to`.
    fn moved_to(&self, to: &Self, by: SeriesMove) -> Option<BTreeMap<DateTime, DateTime>> {
        let there = |k: &DateTime| Some((*k, to.civil(by.key(*k)?)));
        let pairs: BTreeMap<_, _> = self.on.iter().map(there).collect::<Option<_>>()?;
        // Both are cut off at one moment: past the last of either is unknown.
        let last = *to.on.last()?.min(pairs.values().max()?);
        let all: BTreeSet<_> = pairs.values().filter(|t| **t <= last).collect();
        let on: BTreeSet<_> = to.on.iter().filter(|t| **t <= last).collect();
        (all == on).then_some(pairs)
    }

    fn wall(&self, at: Timestamp) -> DateTime {
        let zone = self.zone.clone().unwrap_or(TimeZone::UTC);
        at.to_zoned(zone).datetime()
    }

    /// `at` as the clock of the series shows it: a time the clock skips is
    /// a later one.
    fn civil(&self, at: DateTime) -> DateTime {
        recurrence_id(at, self.zone.as_ref()).map_or(at, |t| self.wall(t))
    }
}
