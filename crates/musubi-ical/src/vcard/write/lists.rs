//! The list members of a contact as lines: one line per item (with its
//! Apple group for a label), matched to the items by what they are
//! ([`musubi_model::patch::align`]), never by where they stand. An item
//! the patch does not name keeps its line byte for byte; a changed one is
//! edited in place: parameters and group lines no item carries stay (an
//! address keeps Apple's `X-ABADR`). Where the line of an item that went or
//! changed is not told, only one that holds nothing else is dropped.

use calcard::vcard::{VCardEntry, VCardValue};
use musubi_model::patch::{Aligned, align};
use serde_json::Value;

use super::super::{non_empty, texts};
use crate::patch::{
    Block, Map, PLine, Res, escape, head, head_parts, param_value, raw_value, refuse_fields, str_of,
};

pub(super) fn items<'a>(m: &'a Map, k: &str) -> &'a [Value] {
    m.get(k)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn group(text: &str) -> Option<String> {
    let name = text.split([':', ';']).next().unwrap_or("");
    name.rsplit_once('.').map(|(g, _)| g.to_ascii_uppercase())
}

/// The line `i` and the other lines of its group, in the order of the card.
fn grouped(b: &Block<VCardEntry>, i: usize) -> Vec<String> {
    let Some(g) = group(b.text(i)) else {
        return vec![b.text(i).to_owned()];
    };
    let lines = b
        .lines
        .iter()
        .filter(|x| group(&x.text).as_ref() == Some(&g));
    lines.map(|x| x.text.clone()).collect()
}

/// Removes line `i` and the other lines of its group (`itemN.`).
pub(super) fn remove_grouped(b: &mut Block<VCardEntry>, i: usize) {
    if let Some(g) = group(b.text(i)) {
        for k in 0..b.lines.len() {
            if b.lines[k].own && group(&b.lines[k].text).as_deref() == Some(g.as_str()) {
                b.remove(k);
            }
        }
    }
    b.remove(i);
}

/// The value of an `EMAIL`, `TEL` or `URL` line.
fn item_value(k: &str, v: &Value) -> String {
    match k {
        "emails" => escape(str_of(v.get("address"))),
        "phones" => escape(str_of(v.get("number"))),
        _ => str_of(v.get("uri")).to_owned(),
    }
}

/// Apple groups (`itemN.`) for lines with a label.
pub(super) struct Groups(u32);

impl Groups {
    /// Past the groups `b` uses.
    pub fn of(b: &Block<VCardEntry>) -> Groups {
        let used = b.lines.iter().filter_map(|l| {
            let (group, _) = l.text.split([':', ';']).next()?.rsplit_once('.')?;
            group
                .to_ascii_lowercase()
                .strip_prefix("item")?
                .parse()
                .ok()
        });
        Groups(used.max().unwrap_or(0))
    }

    fn next(&mut self) -> String {
        self.0 += 1;
        format!("item{}", self.0)
    }
}

/// The lines of item `v` of list member `k`: its property with contexts,
/// features and preference as `TYPE`/`PREF`, and for a label the Apple
/// `X-ABLabel` line of its group.
fn item_lines(v4: bool, k: &str, v: &Value, groups: &mut Groups) -> Res<Vec<String>> {
    let words = |k: &str| -> Vec<String> {
        v.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|t| {
                if t == "private" {
                    "home".to_owned()
                } else {
                    t.to_owned()
                }
            })
            .collect()
    };
    let (prop, value) = match k {
        "emails" => ("EMAIL", item_value(k, v)),
        "phones" => ("TEL", item_value(k, v)),
        "links" => ("URL", item_value(k, v)),
        "addresses" => ("ADR", address_value(None, None, v)),
        "onlineServices" => ("IMPP", str_of(v.get("uri")).to_owned()),
        "photos" => ("PHOTO", str_of(v.get("uri")).to_owned()),
        _ => return refuse_fields(vec![k.into()], "not a list of lines"),
    };
    if k == "photos" && v.get("source").and_then(Value::as_str) != Some("uri") {
        return refuse_fields(
            vec![k.into()],
            "the bytes of a photo are not in the document",
        );
    }
    let mut types = words("features");
    types.extend(words("contexts"));
    let mut line = prop.to_owned();
    if let Some(service) = v.get("service").and_then(Value::as_str) {
        line.push_str(&format!(";X-SERVICE-TYPE={}", param_value(service)));
    }
    if let (true, Some(full)) = (k == "addresses", v.get("full").and_then(Value::as_str)) {
        line.push_str(&format!(";LABEL=\"{}\"", full.replace('\n', "\\n")));
    }
    let pref = v.get("pref").and_then(Value::as_u64);
    if v4 {
        if !types.is_empty() {
            line.push_str(&format!(";TYPE={}", types.join(",")));
        }
        if let Some(p) = pref {
            line.push_str(&format!(";PREF={p}"));
        }
    } else {
        match k {
            "emails" => line.push_str(";TYPE=INTERNET"),
            "photos" => line.push_str(";VALUE=uri"),
            _ => {}
        }
        for t in &types {
            line.push_str(&format!(";TYPE={}", t.to_ascii_uppercase()));
        }
        // vCard 3.0 marks the preferred entry by a type; a rank beyond the
        // first is the 4.0 parameter, which 3.0 readers pass over.
        match pref {
            Some(1) => line.push_str(";TYPE=pref"),
            Some(p) => line.push_str(&format!(";PREF={p}")),
            None => {}
        }
    }
    Ok(match v.get("label").and_then(Value::as_str) {
        Some(label) => {
            let group = groups.next();
            vec![
                format!("{group}.{line}:{value}"),
                format!("{group}.X-ABLabel:{}", escape(label)),
            ]
        }
        None => vec![format!("{line}:{value}")],
    })
}

/// The value of an `ADR` line for address `v`: with the raw PO box and
/// extended parts of the line it replaces (`raw`, of `o`) while its street
/// is unchanged.
fn address_value(raw: Option<&str>, o: Option<&Value>, v: &Value) -> String {
    const PARTS: [&str; 4] = ["locality", "region", "postcode", "country"];
    let kept: Vec<String> = match (raw, o) {
        (Some(raw), Some(o)) if str_of(o.get("street")) == str_of(v.get("street")) => {
            split_unescaped(raw).into_iter().take(3).collect()
        }
        _ => vec![
            String::new(),
            String::new(),
            escape(str_of(v.get("street"))),
        ],
    };
    let mut parts = kept;
    parts.resize(3, String::new());
    parts.extend(PARTS.iter().map(|p| escape(str_of(v.get(p)))));
    parts.join(";")
}

/// The parts of a structured value, split at unescaped `;`, kept escaped.
fn split_unescaped(raw: &str) -> Vec<String> {
    let (mut out, mut cur, mut esc) = (Vec::new(), String::new(), false);
    for c in raw.chars() {
        match c {
            ';' if !esc => out.push(std::mem::take(&mut cur)),
            c => {
                esc = c == '\\' && !esc;
                cur.push(c);
            }
        }
    }
    out.push(cur);
    out
}

/// How the lines of one list member are found and written.
pub(super) struct Lines<'a> {
    /// The member and the properties its items are read from; a new item
    /// is written as the first.
    pub member: &'a str,
    pub props: &'a [&'a str],
    /// The part of an item its line's value holds: the item member, or
    /// `""` for the whole item (a text) and `"*"` for an address's parts.
    pub primary: &'a str,
}

const PARTS: [&str; 5] = ["street", "locality", "region", "postcode", "country"];

/// The parameters [`item_lines`] writes.
const PARAMS: [&str; 5] = ["TYPE", "PREF", "VALUE", "LABEL", "X-SERVICE-TYPE"];

/// `part` of a line's head is one of [`PARAMS`].
fn known(part: &str) -> bool {
    let name = part.split('=').next().unwrap_or("").trim();
    PARAMS.iter().any(|p| name.eq_ignore_ascii_case(p))
}

impl Lines<'_> {
    /// The lines that decode to the member's items, in order.
    fn of(&self, b: &Block<VCardEntry>) -> Vec<usize> {
        (0..b.lines.len())
            .filter(|&i| {
                let l = &b.lines[i];
                l.own
                    && !l.text.is_empty()
                    && self.props.contains(&l.name().as_str())
                    && l.entry.as_ref().is_some_and(|e| {
                        // An embedded photo is not an item of the projection.
                        !matches!(e.values.first(), Some(VCardValue::Binary(_)))
                            && (texts(e).iter().any(|t| non_empty(t).is_some())
                                || (self.member == "addresses"
                                    && super::super::address(e).is_some()))
                    })
            })
            .collect()
    }

    /// What must be equal for a change to be one of the line's value.
    fn rest(&self, v: &Value) -> Value {
        let mut v = v.clone();
        match (self.primary, v.as_object_mut()) {
            ("", _) => return Value::Null,
            ("*", Some(m)) => PARTS.iter().for_each(|k| {
                m.remove(*k);
            }),
            (k, Some(m)) => {
                m.remove(k);
            }
            _ => {}
        }
        v
    }

    /// The value of the line of item `v`, in place of the line `raw` of `o`.
    fn value(&self, raw: &str, o: &Value, v: &Value) -> String {
        match (self.member, self.primary) {
            (_, "*") => address_value(Some(raw), Some(o), v),
            ("organizations", _) => {
                let mut parts = vec![escape(str_of(v.get("name")))];
                let units = v.get("units").and_then(Value::as_array);
                parts.extend(
                    units
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(escape),
                );
                parts.join(";")
            }
            (_, "") => escape(v.as_str().unwrap_or("")),
            (k, _) => item_value(k, v),
        }
    }

    fn fresh(&self, v4: bool, v: &Value, groups: &mut Groups) -> Res<Vec<String>> {
        match self.primary {
            "" => Ok(vec![format!("{}:{}", self.props[0], self.value("", v, v))]),
            _ => item_lines(v4, self.member, v, groups),
        }
    }

    /// Line `i` holds nothing but what an item carries: the property a new
    /// item is written as, the parameters of [`item_lines`], and in its
    /// group at most a label and the country Apple lays the address out for.
    fn plain(&self, b: &Block<VCardEntry>, i: usize) -> bool {
        let text = b.text(i);
        let params = head_parts(head(text)).into_iter().skip(1).all(known);
        let alone = group(text).is_none_or(|g| {
            b.lines.iter().enumerate().all(|(k, l)| {
                k == i
                    || l.text.is_empty()
                    || group(&l.text).as_ref() != Some(&g)
                    || ["X-ABLABEL", "X-ABADR"].contains(&l.name().as_str())
            })
        });
        b.lines[i].name() == self.props[0] && params && alone
    }

    /// Line `l` of item `o` edited to hold `n`: its types, preference,
    /// service and label. The line of a label it has only now is returned,
    /// to follow the line.
    fn edit(
        &self,
        b: &mut Block<VCardEntry>,
        v4: bool,
        l: usize,
        (o, n): (&Value, &Value),
        groups: &mut Groups,
    ) -> Res<Option<String>> {
        let mut bare = n.clone();
        if let Some(m) = bare.as_object_mut() {
            m.remove("label");
        }
        let fresh = item_lines(v4, self.member, &bare, groups)?.concat();
        let text = b.text(l).to_owned();
        let value = raw_value(&text);
        let value = match self.same_value(o, n) {
            true => value.to_owned(),
            false => self.value(value, o, n),
        };
        let mut parts = head_parts(head(&text));
        let name = parts.remove(0);
        parts.retain(|p| !known(p));
        let line = |name: &str| {
            let params = head_parts(head(&fresh)).into_iter().skip(1);
            let parts: Vec<&str> = [name].into_iter().chain(params).chain(parts).collect();
            format!("{}:{value}", parts.join(";"))
        };
        let label = |v: &Value| v.get("label").and_then(Value::as_str).map(escape);
        let (was, now) = (label(o), label(n));
        if was == now {
            b.lines[l].text = line(name);
            return Ok(None);
        }
        let Some(g) = name.rsplit_once('.').map(|(g, _)| g.to_owned()) else {
            let g = groups.next();
            b.lines[l].text = line(&format!("{g}.{name}"));
            return Ok(now.map(|t| format!("{g}.X-ABLabel:{t}")));
        };
        b.lines[l].text = line(name);
        let of_label = |x: &PLine<VCardEntry>| {
            x.name() == "X-ABLABEL" && group(&x.text) == Some(g.to_ascii_uppercase())
        };
        match (b.lines.iter().position(of_label), now) {
            (Some(i), Some(t)) => b.set_value(i, &t)?,
            (Some(i), None) => b.remove(i),
            (None, t) => return Ok(t.map(|t| format!("{g}.X-ABLabel:{t}"))),
        }
        Ok(None)
    }

    /// The value of the line is the same for both items.
    fn same_value(&self, o: &Value, n: &Value) -> bool {
        match self.primary {
            "" => o == n,
            "*" => PARTS.iter().all(|k| o.get(*k) == n.get(*k)),
            k => o.get(k) == n.get(k),
        }
    }

    /// Brings the member's lines from `old` to `new`.
    pub fn write(
        &self,
        b: &mut Block<VCardEntry>,
        v4: bool,
        old: &Map,
        new: &Map,
        groups: &mut Groups,
    ) -> Res<()> {
        let k = self.member;
        let (o, n) = (items(old, k), items(new, k));
        let lines = self.of(b);
        if lines.len() != o.len() {
            return refuse_fields(vec![k.into()], "lines do not match the items");
        }
        let new_line = |text: String| PLine {
            text,
            orig: None,
            own: true,
            entry: None,
        };
        // Past the other lines of a line's group (its label).
        let end = |b: &Block<VCardEntry>, mut i: usize| {
            while let (Some(g), Some(next)) = (group(&b.lines[i].text), b.lines.get(i + 1)) {
                if group(&next.text) != Some(g) {
                    break;
                }
                i += 1;
            }
            i
        };
        if lines.is_empty() {
            for item in n {
                for line in self.fresh(v4, item, groups)? {
                    b.insert(line);
                }
            }
            return Ok(());
        }
        // Alike: the same address, number or URI.
        let id = |v: &Value| match self.primary {
            "" | "*" => None,
            k => v.get(k).cloned(),
        };
        let ops = align(
            o,
            n,
            |a, b| a == b,
            |a, b| id(a).is_some() && id(a) == id(b),
            musubi_model::patch::one_member_apart,
        );
        // An item that moved takes its lines along as they are.
        let whole: Vec<Vec<String>> = lines.iter().map(|&l| grouped(b, l)).collect();
        let ends: Vec<usize> = lines.iter().map(|&l| end(b, l)).collect();
        // New lines, each after the line index it follows (`None`: before
        // the member's first line), in the order of the items.
        let mut inserts: Vec<(Option<usize>, Vec<String>)> = Vec::new();
        let mut last: Option<usize> = None;
        for (at, op) in ops.iter().enumerate() {
            match *op {
                Aligned::Kept(i, _) => last = Some(ends[i]),
                Aligned::Removed(i) => {
                    remove_grouped(b, lines[i]);
                    last = Some(ends[i]);
                }
                // Gone, or one of the new items: only a line that holds
                // nothing a new line would not is dropped for either.
                Aligned::Unsure(i) => {
                    if !self.plain(b, lines[i]) {
                        return refuse_fields(
                            vec![k.into()],
                            "which item a line with more than the item became is not told: \
                             change, add and remove in separate edits",
                        );
                    }
                    remove_grouped(b, lines[i]);
                    last = Some(ends[i]);
                }
                Aligned::Changed(i, j) => {
                    let l = lines[i];
                    // An edited item that also stands elsewhere now takes
                    // its edited lines there.
                    let stays = ops[..at].iter().all(
                        |op| !matches!(op, Aligned::Kept(x, _) | Aligned::Changed(x, _) if *x > i),
                    ) && ops[at + 1..].iter().all(
                        |op| !matches!(op, Aligned::Kept(x, _) | Aligned::Changed(x, _) if *x < i),
                    );
                    let label = if self.rest(&o[i]) == self.rest(&n[j]) {
                        let value = self.value(raw_value(b.text(l)), &o[i], &n[j]);
                        b.set_value(l, &value)?;
                        None
                    } else if b.lines[l].name() == self.props[0] {
                        self.edit(b, v4, l, (&o[i], &n[j]), groups)?
                    } else {
                        return refuse_fields(
                            vec![format!("{k}/{j}")],
                            "the line is of another property than a new item is written as",
                        );
                    };
                    if !stays {
                        let mut texts = grouped(b, l);
                        texts.extend(label);
                        inserts.push((last, texts));
                        remove_grouped(b, l);
                        continue;
                    }
                    if let Some(label) = label {
                        inserts.push((Some(ends[i]), vec![label]));
                    }
                    last = Some(ends[i]);
                }
                Aligned::Moved(i, _) => {
                    inserts.push((last, whole[i].clone()));
                    remove_grouped(b, lines[i]);
                }
                Aligned::Added(j) => inserts.push((last, self.fresh(v4, &n[j], groups)?)),
            }
        }
        // From the last one up: the places before stay, and several at one
        // place keep the order of the items.
        for (after, texts) in inserts.iter().rev() {
            let at = after.map_or(lines[0], |l| l + 1);
            for (x, text) in texts.iter().enumerate() {
                b.lines.insert(at + x, new_line(text.clone()));
            }
        }
        Ok(())
    }
}

const DATES: [(&str, &str); 3] = [
    ("BDAY", "birth"),
    ("ANNIVERSARY", "wedding"),
    ("DEATHDATE", "death"),
];

/// The date lines from `old` to `new`, each matched to its anniversary: a
/// line the patch does not name stays as it is, one that goes is removed,
/// a new anniversary gets a new line. A date line that reads as no
/// anniversary (a text, a year alone) or has parameters of its own is not
/// ours to place the others around: the change is refused.
pub(super) fn anniversaries(b: &mut Block<VCardEntry>, v4: bool, old: &Map, new: &Map) -> Res<()> {
    fn refuse<T>(why: &str) -> Res<T> {
        refuse_fields(vec!["anniversaries".into()], why)
    }
    let (o, n) = (items(old, "anniversaries"), items(new, "anniversaries"));
    let mut lines = Vec::new();
    for (prop, _) in DATES {
        lines.extend(b.all(prop));
    }
    if lines.len() != o.len() {
        return refuse("a date line that no anniversary reads");
    }
    let kind = |v: &Value| {
        DATES
            .iter()
            .find(|(_, k)| *k == str_of(v.get("kind")))
            .map(|d| d.0)
    };
    let line = |a: &Value| -> Res<String> {
        let Some(prop) = kind(a) else {
            return refuse("unknown anniversary");
        };
        let part = |k: &str| a.get("date").and_then(|d| d.get(k)).and_then(Value::as_u64);
        let (Some(m), Some(d)) = (part("month"), part("day")) else {
            return refuse("a date without its day");
        };
        Ok(match (part("year"), v4) {
            (Some(y), _) => format!("{prop}:{y:04}{m:02}{d:02}"),
            (None, true) => format!("{prop}:--{m:02}{d:02}"),
            // vCard 3.0 has no date without a year; Apple's form.
            (None, false) => format!("{prop};X-APPLE-OMIT-YEAR=1604:1604{m:02}{d:02}"),
        })
    };
    // Alike: the same kind, one property.
    let ops = align(o, n, |a, b| a == b, |a, b| kind(a) == kind(b), |_, _| false);
    // The line holds only what a date line of ours does.
    let ours = |text: &str| {
        head_parts(head(text)).into_iter().skip(1).all(|p| {
            let name = p.split('=').next().unwrap_or("").to_ascii_uppercase();
            ["VALUE", "X-APPLE-OMIT-YEAR"].contains(&name.as_str())
        })
    };
    let mut added = Vec::new();
    // The lines of `new`'s items so far, to place a new one among them.
    let mut placed: Vec<(usize, String)> = Vec::new();
    for op in &ops {
        match *op {
            // One property per kind in the order read: a line stays put.
            Aligned::Kept(i, j) | Aligned::Moved(i, j) => {
                placed.push((j, b.text(lines[i]).to_owned()));
            }
            Aligned::Removed(i) => b.remove(lines[i]),
            Aligned::Unsure(i) => {
                if !ours(b.text(lines[i])) {
                    return refuse("which date a line with more than the date became is not told");
                }
                b.remove(lines[i]);
            }
            // Another kind is another property: the old line goes.
            Aligned::Changed(i, j) if kind(&o[i]) != kind(&n[j]) => {
                if !ours(b.text(lines[i])) {
                    return refuse("the date line holds more than the date");
                }
                b.remove(lines[i]);
                added.push(j);
            }
            Aligned::Changed(i, j) => {
                if !ours(b.text(lines[i])) {
                    // Another client's parameters stay around a whole date.
                    let dated = head_parts(head(b.text(lines[i])))
                        .into_iter()
                        .skip(1)
                        .all(|p| {
                            let name = p.split('=').next().unwrap_or("").to_ascii_uppercase();
                            !["VALUE", "X-APPLE-OMIT-YEAR"].contains(&name.as_str())
                        });
                    let text = line(&n[j])?;
                    let value = raw_value(&text).to_owned();
                    if !dated || text.contains(';') {
                        return refuse("the date line holds more than the date");
                    }
                    b.set_value(lines[i], &value)?;
                    placed.push((j, b.text(lines[i]).to_owned()));
                    continue;
                }
                let text = line(&n[j])?;
                placed.push((j, text.clone()));
                b.lines[lines[i]].text = text;
            }
            Aligned::Added(j) => added.push(j),
        }
    }
    for j in added {
        let prop = kind(&n[j]).unwrap_or("");
        let text = line(&n[j])?;
        // Before the next anniversary of its kind, else after the last.
        let next = placed
            .iter()
            .filter(|(k, _)| *k > j && kind(&n[*k]) == Some(prop))
            .min_by_key(|(k, _)| *k)
            .and_then(|(_, t)| b.all(prop).into_iter().find(|&l| b.text(l) == t));
        match (next, b.all(prop).last()) {
            (Some(l), _) => b.lines.insert(
                l,
                PLine {
                    text: text.clone(),
                    orig: None,
                    own: true,
                    entry: None,
                },
            ),
            (None, Some(&l)) => b.insert_after(l, text.clone()),
            (None, None) => b.insert(text.clone()),
        }
        placed.push((j, text));
    }
    Ok(())
}
