//! The organizations and titles of a contact, which are one People field:
//! an entry holds an organization, a title, or both.

use musubi_model::ContactCard;
use musubi_model::patch::{self, Aligned, Map};
use serde_json::{Value, json};

use super::{entries, list, metadata, opt, put_entries};

const FIELD: &str = "organizations";

/// One entry as it will be written.
#[derive(Default)]
struct Job {
    /// The entry Google gave us that it starts from.
    entry: Option<usize>,
    org: Option<Value>,
    title: Option<Value>,
}

/// An organization, a title, or both.
type Sides = (Option<Value>, Option<Value>);

/// The organization and the title an entry reads as (`picture` of it).
fn sides(picture: &Value) -> Sides {
    let org = json!({ "name": picture["name"], "department": picture["department"] });
    let named = !org["name"].is_null() || !org["department"].is_null();
    let title = Some(picture["title"].clone()).filter(|t| !t.is_null());
    (named.then_some(org), title)
}

/// Brings the entries of `organizations` to the organizations and titles of
/// `c`. `false`, and nothing written, when the two lists do not say which
/// entry an edit is of, or it is of another source than the contact.
///
/// Where every entry has both and the lists stay equally long, they are
/// edited as pairs. Else each list is edited on its own: an entry keeps its
/// title when its organization goes and the other way round, and a new
/// title joins the first organization without one between its neighbours.
/// Only where one list alone does not say what became of an entry is the
/// other half of the entries asked, as pairs again.
pub(super) fn write(
    raw: &mut Map,
    c: &ContactCard,
    items: Vec<Value>,
    picture: &dyn Fn(&Value) -> Option<Value>,
) -> bool {
    let old = entries(raw, FIELD);
    let read: Vec<Option<Value>> = old.iter().map(picture).collect();
    let was: Vec<Sides> = read
        .iter()
        .map(|p| p.as_ref().map(sides).unwrap_or_default())
        .collect();
    let pairs = |raw: &mut Map, items: Vec<Value>| {
        let read: Vec<Value> = read.iter().flatten().cloned().collect();
        !repaired(&read, &items) && list(raw, FIELD, items, picture)
    };
    let both = was.iter().all(|w| w.0.is_some() == w.1.is_some());
    if both && c.organizations.len() == c.titles.len() {
        return pairs(raw, items);
    }
    let orgs: Vec<Value> = items[..c.organizations.len()]
        .iter()
        .filter_map(|i| sides(i).0)
        .collect();
    let titles: Vec<Value> = c.titles.iter().map(|t| json!(t)).collect();
    let Some(jobs) = arranged(&old, &was, orgs, titles) else {
        // The other half of the entries may still tell which is which,
        // where the places in the two lists are those of the entries.
        let half: Vec<_> = was
            .iter()
            .filter(|w| w.0.is_some() || w.1.is_some())
            .collect();
        let first = half.iter().take_while(|w| w.0.is_some() && w.1.is_some());
        let first = first.count();
        let rest = &half[first..];
        let by_place = rest.iter().all(|w| w.0.is_none()) || rest.iter().all(|w| w.1.is_none());
        return by_place && pairs(raw, items);
    };
    let mut out = Vec::new();
    for job in jobs {
        let (mut entry, (org, title)) = match job.entry {
            Some(e) => (old[e].clone(), was[e].clone()),
            None => (json!({}), (None, None)),
        };
        if org != job.org {
            for k in ["name", "department"] {
                let of = |o: &Option<Value>| o.as_ref().map(|o| o[k].clone());
                let to = of(&job.org).filter(|v| !v.is_null());
                if of(&org).filter(|v| !v.is_null()) != to {
                    opt(&mut entry, k, to);
                }
            }
        }
        if title != job.title {
            opt(&mut entry, "title", job.title);
        }
        out.push(entry);
    }
    let kept = |e: &Value| metadata(e).own() || out.contains(e);
    if !old.iter().all(kept) {
        return false;
    }
    put_entries(raw, FIELD, out);
    true
}

/// An edit that hands the title of an entry to another organization, both
/// still there: the documents do not say that the titles should move.
fn repaired(old: &[Value], new: &[Value]) -> bool {
    let mut now: Vec<&Value> = new.iter().collect();
    let mut gone: Vec<&Value> = Vec::new();
    for o in old {
        match now.iter().position(|n| *n == o) {
            Some(i) => drop(now.remove(i)),
            None => gone.push(o),
        }
    }
    gone.into_iter().any(|was| {
        let (org, title) = sides(was);
        let apart = |n: &&Value| sides(n).0 == org && sides(n).1 != title;
        now.iter().any(apart) && now.iter().any(|n| sides(n).1 == title)
    })
}

/// For each of `new` the old entry it is of, after an edit of the values
/// `old` (each with its entry). `None` when the lists do not say.
fn origins(
    old: &[(usize, Value)],
    new: &[Value],
    like: impl Fn(&(usize, Value), &Value) -> bool,
) -> Option<Vec<Option<usize>>> {
    let near = |a: &(usize, Value), b: &Value| patch::one_member_apart(&a.1, b);
    let mut out = vec![None; new.len()];
    for op in patch::align(old, new, |a, b| a.1 == *b, like, near) {
        match op {
            Aligned::Kept(x, j) | Aligned::Changed(x, j) | Aligned::Moved(x, j) => {
                out[j] = Some(old[x].0);
            }
            Aligned::Unsure(_) => return None,
            Aligned::Removed(_) | Aligned::Added(_) => {}
        }
    }
    Some(out)
}

/// The entries that read as `orgs` and `titles`, in an order that has both.
fn arranged(
    old: &[Value],
    was: &[Sides],
    orgs: Vec<Value>,
    titles: Vec<Value>,
) -> Option<Vec<Job>> {
    let own = |e: usize| metadata(&old[e]).own();
    let all = |side: fn(&Sides) -> &Option<Value>| {
        let some = was.iter().enumerate();
        some.filter_map(|(e, w)| Some((e, side(w).clone()?)))
            .collect::<Vec<(usize, Value)>>()
    };
    let (old_orgs, old_titles) = (all(|w| &w.0), all(|w| &w.1));
    let named = |a: &(usize, Value), b: &Value| !b["name"].is_null() && a.1["name"] == b["name"];
    let of_orgs = origins(&old_orgs, &orgs, named)?;
    let of_titles = origins(&old_titles, &titles, |_, _| false)?;
    // One of two equal values went: only the other half of its entry would
    // say which.
    let twice = |list: &[(usize, Value)], v: &Value| list.iter().filter(|o| o.1 == *v).count() > 1;
    for (e, w) in was.iter().enumerate() {
        let (Some(org), Some(title)) = w else {
            continue;
        };
        match (of_orgs.contains(&Some(e)), of_titles.contains(&Some(e))) {
            (true, false) if twice(&old_titles, title) => return None,
            (false, true) if twice(&old_orgs, org) => return None,
            _ => {}
        }
    }
    let mut jobs: Vec<Job> = Vec::new();
    for (org, &entry) in orgs.into_iter().zip(&of_orgs) {
        jobs.push(Job {
            entry,
            org: Some(org),
            title: None,
        });
    }
    // Where entry `e` stood: after those that came before it.
    let place = |jobs: &[Job], e: usize| {
        let before = |j: &Job| j.entry.is_some_and(|x| x < e);
        jobs.iter().rposition(before).map_or(0, |i| i + 1)
    };
    let at = |jobs: &[Job], e: usize| jobs.iter().position(|j| j.entry == Some(e));
    let mut from = 0;
    for (n, title) in titles.into_iter().enumerate() {
        let entry = of_titles[n];
        let next = of_titles[n + 1..].iter().flatten();
        let to = next
            .filter_map(|e| at(&jobs, *e))
            .next()
            .unwrap_or(jobs.len());
        let free = |new: bool| {
            let open = |j: &Job| match j.entry {
                None => j.title.is_none(),
                Some(e) => !new && j.title.is_none() && was[e].1.is_none() && own(e),
            };
            (from..to).find(|&i| open(&jobs[i]))
        };
        let i = match entry {
            Some(e) => match at(&jobs, e) {
                Some(i) => i,
                // A new organization joins the title that had none.
                None => match free(true).filter(|_| was[e].0.is_none() && own(e)) {
                    Some(i) => i,
                    None => {
                        let i = place(&jobs, e).max(from);
                        jobs.insert(i, Job::default());
                        i
                    }
                },
            },
            None => free(true).or_else(|| free(false)).unwrap_or_else(|| {
                jobs.insert(from, Job::default());
                from
            }),
        };
        // The two lists are in different orders.
        if i < from {
            return None;
        }
        jobs[i].entry = jobs[i].entry.or(entry);
        jobs[i].title = Some(title);
        from = i + 1;
    }
    // An entry that reads as neither stays where it is.
    for e in (0..was.len()).filter(|&e| was[e] == (None, None)) {
        let i = place(&jobs, e);
        jobs.insert(
            i,
            Job {
                entry: Some(e),
                ..Job::default()
            },
        );
    }
    Some(jobs)
}
