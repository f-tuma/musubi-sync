//! The raw patch layer (docs/plan/phase3.md, chapter 7; phase 0 calcard.md,
//! recommendation 1).
//!
//! A write never serialises a parsed object. The body is split into logical
//! lines, each property line is aligned with its calcard entry (by order
//! inside its component, checked by name), and a codec edits [`Block`]s:
//! copies of one component's lines in which it changes the value or one
//! parameter of a line, removes lines and inserts new ones. [`Doc::render`]
//! copies every untouched line byte for byte, writes changed lines folded
//! at 75 octets with the body's line ending, parses the result again and
//! refuses it unless every untouched line still parses to the same entry
//! in the same kind of component. The codec then compares the decoded
//! result with the expected canonical item, so a patch either lands as
//! intended or is [`Unsupported`].
//!
//! A value-only edit keeps the original name and parameters and is refused
//! on any line whose value is encoded (`ENCODING`, `CHARSET`, or a bare
//! vCard 2.1 `QUOTED-PRINTABLE`/`BASE64`): the kept parameters would make
//! clients decode the new plain value again.

use calcard::icalendar::{ICalendar, ICalendarEntry};
use calcard::vcard::{VCard, VCardEntry, VCardProperty};
use musubi_model::event::PatchObject;
use musubi_model::write::Unsupported;
use serde_json::Value;

pub(crate) type Res<T> = Result<T, Unsupported>;

pub(crate) fn refuse<T>(reason: impl Into<String>) -> Res<T> {
    Err(Unsupported::new(reason))
}

/// A refusal of the patch fields `fields`.
pub(crate) fn refuse_fields<T>(fields: Vec<String>, reason: &str) -> Res<T> {
    let mut u = Unsupported::new(reason);
    u.fields = fields;
    Err(u)
}

/// A component as [`Ast::components`] lists it.
pub(crate) type Component<E> = (usize, String, Vec<(String, E)>);

/// A replacement of lines `start..end` of a [`Doc`] by new lines.
pub(crate) type Change<E> = (usize, usize, Vec<PLine<E>>);

/// A parsed body as calcard sees it.
pub(crate) trait Ast: Sized {
    type Entry: Clone + PartialEq;
    fn parse(text: &str) -> Option<Self>;
    /// Every component in the order of its `BEGIN` line: its index in the
    /// AST, its type and its own entries (name without group, entry).
    fn components(&self) -> Vec<Component<Self::Entry>>;
}

impl Ast for ICalendar {
    type Entry = ICalendarEntry;

    fn parse(text: &str) -> Option<Self> {
        ICalendar::parse(text).ok()
    }

    fn components(&self) -> Vec<Component<ICalendarEntry>> {
        // Pre-order over `component_ids`: the order of the BEGIN lines.
        let mut out = Vec::new();
        let mut stack = vec![0u32];
        while let Some(id) = stack.pop() {
            let Some(c) = self.components.get(id as usize) else {
                continue;
            };
            stack.extend(c.component_ids.iter().rev());
            let entries = c
                .entries
                .iter()
                .map(|e| (e.name.as_str().to_ascii_uppercase(), e.clone()))
                .collect();
            out.push((
                id as usize,
                c.component_type.as_str().to_ascii_uppercase(),
                entries,
            ));
        }
        out
    }
}

impl Ast for VCard {
    type Entry = VCardEntry;

    fn parse(text: &str) -> Option<Self> {
        VCard::parse(text).ok()
    }

    fn components(&self) -> Vec<Component<VCardEntry>> {
        let entries = self
            .entries
            .iter()
            .filter(|e| !matches!(e.name, VCardProperty::Begin | VCardProperty::End))
            .map(|e| (e.name.as_str().to_ascii_uppercase(), e.clone()))
            .collect();
        vec![(0, "VCARD".to_owned(), entries)]
    }
}

/// One logical (unfolded) line of the body.
#[derive(Debug, Clone)]
pub(crate) struct Line<E> {
    /// Byte span in the body: the line, its folded continuations and its EOL.
    pub start: usize,
    pub end: usize,
    /// Unfolded content without EOL.
    pub text: String,
    /// The component the line belongs to (for `BEGIN`/`END`: the one it opens or closes).
    pub comp: usize,
    /// The calcard entry of a property line; `None` for `BEGIN`/`END`.
    pub entry: Option<E>,
}

/// One component: the indices of its `BEGIN` and `END` lines.
#[derive(Debug, Clone)]
pub(crate) struct Comp {
    /// Upper-case type (`VEVENT`).
    pub name: String,
    /// Index in the calcard AST (`ICalendar::components`).
    pub ast: usize,
    pub begin: usize,
    pub end: usize,
}

/// A body split into lines aligned with its calcard AST.
pub(crate) struct Doc<A: Ast> {
    pub text: String,
    pub lines: Vec<Line<A::Entry>>,
    pub comps: Vec<Comp>,
    pub ast: A,
    /// Line ending of inserted lines: the body's own.
    pub eol: &'static str,
}

impl<A: Ast> Doc<A> {
    /// Splits and aligns `body`; `Unsupported` when the body is not UTF-8 or
    /// its lines do not match calcard's entries one to one.
    pub fn parse(body: &[u8]) -> Res<Self> {
        let Ok(text) = std::str::from_utf8(body) else {
            return refuse("body is not UTF-8");
        };
        let Some(ast) = A::parse(text) else {
            return refuse("body does not parse");
        };
        let raw = logical_lines(text);
        let mut ast_comps = ast.components().into_iter();
        let mut comps: Vec<Comp> = Vec::new();
        let mut lines = Vec::with_capacity(raw.len());
        // (component, its AST entries, next entry)
        type Open<E> = (usize, std::vec::IntoIter<(String, E)>);
        let mut stack: Vec<Open<A::Entry>> = Vec::new();
        for (i, (start, end, text)) in raw.into_iter().enumerate() {
            let (comp, entry) = match begin_end(&text) {
                Some((true, name)) => {
                    // shortcut: a vCard is one component; a nested BEGIN (vCard 2.1 AGENT) is refused.
                    if !stack.is_empty() && name == "VCARD" {
                        return refuse("nested vCard");
                    }
                    let Some((ast, ty, entries)) = ast_comps.next() else {
                        return refuse("more components than calcard parsed");
                    };
                    if ty != name {
                        return refuse("component does not match calcard");
                    }
                    comps.push(Comp {
                        name,
                        ast,
                        begin: i,
                        end: i,
                    });
                    stack.push((comps.len() - 1, entries.into_iter()));
                    (comps.len() - 1, None)
                }
                Some((false, name)) => {
                    let Some((c, mut rest)) = stack.pop() else {
                        return refuse("END without BEGIN");
                    };
                    if comps[c].name != name || rest.next().is_some() {
                        return refuse("component does not match calcard");
                    }
                    comps[c].end = i;
                    (c, None)
                }
                None => {
                    let Some((c, entries)) = stack.last_mut() else {
                        return refuse("line outside the object");
                    };
                    match entries.next() {
                        Some((name, e)) if name == property_name(&text) => (*c, Some(e)),
                        _ => return refuse("line does not match calcard"),
                    }
                }
            };
            lines.push(Line {
                start,
                end,
                text,
                comp,
                entry,
            });
        }
        if !stack.is_empty() || ast_comps.next().is_some() || comps.is_empty() {
            return refuse("components do not match calcard");
        }
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        Ok(Doc {
            text: text.to_owned(),
            lines,
            comps,
            ast,
            eol,
        })
    }

    /// The doc component of AST component `ast`.
    pub fn comp_of_ast(&self, ast: usize) -> Option<usize> {
        self.comps.iter().position(|c| c.ast == ast)
    }

    /// A copy of component `comp` (all its lines, nested ones included) to edit.
    pub fn block(&self, comp: usize) -> Block<A::Entry> {
        let c = &self.comps[comp];
        Block {
            lines: (c.begin..=c.end)
                .map(|i| {
                    let l = &self.lines[i];
                    PLine {
                        text: l.text.clone(),
                        orig: Some(i),
                        own: l.comp == comp && l.entry.is_some(),
                        entry: l.entry.clone(),
                    }
                })
                .collect(),
        }
    }

    /// The body with each line range `start..end` replaced by its lines,
    /// checked: every kept line must parse to its old entry again.
    pub fn render(&self, mut changes: Vec<Change<A::Entry>>) -> Res<String> {
        changes.sort_by_key(|c| (c.0, c.1));
        let mut out = String::with_capacity(self.text.len() + 256);
        // Per output line: the kept original line, `None` for a new one.
        let mut kept: Vec<Option<usize>> = Vec::new();
        let (mut pos, mut next) = (0, 0);
        let push = |out: &mut String, kept: &mut Vec<Option<usize>>, l: &PLine<A::Entry>| {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str(self.eol);
            }
            match l.orig.filter(|&o| self.lines[o].text == l.text) {
                Some(o) => {
                    out.push_str(&self.text[self.lines[o].start..self.lines[o].end]);
                    kept.push(Some(o));
                }
                None => {
                    out.push_str(&fold(&l.text, self.eol));
                    kept.push(None);
                }
            }
        };
        for (start, end, new) in &changes {
            if *start < next || *end < *start || *end > self.lines.len() {
                return refuse("overlapping edits");
            }
            let at = self.lines.get(*start).map_or(self.text.len(), |l| l.start);
            out.push_str(&self.text[pos..at]);
            kept.extend((next..*start).map(Some));
            for l in new.iter().filter(|l| !l.removed()) {
                push(&mut out, &mut kept, l);
            }
            pos = if end > start {
                self.lines[end - 1].end
            } else {
                at
            };
            next = *end;
        }
        out.push_str(&self.text[pos..]);
        kept.extend((next..self.lines.len()).map(Some));

        let again = Doc::<A>::parse(out.as_bytes())?;
        if again.lines.len() != kept.len() {
            return refuse("edited lines changed the line structure");
        }
        for (new, old) in again.lines.iter().zip(&kept) {
            let Some(old) = old.map(|o| &self.lines[o]) else {
                continue;
            };
            if old.entry != new.entry || self.comps[old.comp].name != again.comps[new.comp].name {
                return refuse("an untouched line changed");
            }
        }
        Ok(out)
    }
}

/// A line of a [`Block`].
#[derive(Debug, Clone)]
pub(crate) struct PLine<E> {
    pub text: String,
    /// The original line it was copied from.
    pub orig: Option<usize>,
    /// A property of the block's own component (not of a nested one).
    pub own: bool,
    /// The calcard entry of the original line, kept for lookups after a
    /// parameter edit; `None` for new lines.
    pub entry: Option<E>,
}

impl<E> PLine<E> {
    fn removed(&self) -> bool {
        self.text.is_empty()
    }

    pub fn name(&self) -> String {
        property_name(&self.text)
    }
}

/// An editable copy of one component's lines.
#[derive(Debug, Clone)]
pub(crate) struct Block<E> {
    pub lines: Vec<PLine<E>>,
}

impl<E: Clone> Block<E> {
    /// Indices of the live own properties named `name` (upper case, no group).
    pub fn all(&self, name: &str) -> Vec<usize> {
        (0..self.lines.len())
            .filter(|&i| {
                let l = &self.lines[i];
                l.own && !l.removed() && l.name() == name
            })
            .collect()
    }

    pub fn first(&self, name: &str) -> Option<usize> {
        self.all(name).into_iter().next()
    }

    pub fn text(&self, i: usize) -> &str {
        &self.lines[i].text
    }

    /// Replaces the value of line `i`, keeping its name and parameters.
    pub fn set_value(&mut self, i: usize, value: &str) -> Res<()> {
        self.lines[i].text = with_value(&self.lines[i].text, value)?;
        Ok(())
    }

    /// Sets (`Some`) or removes (`None`) parameter `name` of line `i`.
    pub fn set_param(&mut self, i: usize, name: &str, value: Option<&str>) -> Res<()> {
        self.lines[i].text = with_param(&self.lines[i].text, name, value)?;
        Ok(())
    }

    pub fn remove(&mut self, i: usize) {
        self.lines[i].text.clear();
    }

    /// Inserts a new own property after line `i`.
    pub fn insert_after(&mut self, i: usize, text: String) {
        self.lines.insert(
            i + 1,
            PLine {
                text,
                orig: None,
                own: true,
                entry: None,
            },
        );
    }

    /// Inserts a new own property after the last own property, before any
    /// nested component.
    pub fn insert(&mut self, text: String) {
        let last = (0..self.lines.len().saturating_sub(1))
            .take_while(|&i| i == 0 || self.lines[i].own || self.lines[i].removed())
            .last()
            .unwrap_or(0);
        self.insert_after(last, text);
    }

    /// Sets the value of the first `name`, or inserts `name:value`; `None`
    /// removes every `name`.
    pub fn put(&mut self, name: &str, value: Option<&str>) -> Res<()> {
        let lines = self.all(name);
        match (value, lines.first()) {
            (None, _) => lines.into_iter().for_each(|i| self.remove(i)),
            (Some(v), Some(&i)) => self.set_value(i, v)?,
            (Some(v), None) => self.insert(format!("{name}:{v}")),
        }
        Ok(())
    }

    /// The lines as one fresh component (a copy, for a new exception).
    pub fn fresh(&self) -> Block<E> {
        let mut b = self.clone();
        for l in &mut b.lines {
            l.orig = None;
        }
        b.lines.retain(|l| !l.removed());
        b
    }
}

/// Splits `text` into logical lines: (start, end, unfolded text). Folding
/// is CRLF or LF followed by one space or tab (RFC 5545 3.1, RFC 6350 3.2);
/// empty lines are skipped.
///
/// shortcut: vCard 2.1 quoted-printable soft breaks and bare CR line ends are
/// not unfolded, so such a body fails alignment and is refused; upgrade if a
/// CardDAV server stores vCard 2.1.
fn logical_lines(text: &str) -> Vec<(usize, usize, String)> {
    let mut out: Vec<(usize, usize, String)> = Vec::new();
    let mut pos = 0;
    let body = text.strip_prefix('\u{feff}').map_or(text, |_| &text[3..]);
    pos += text.len() - body.len();
    for phys in body.split_inclusive('\n') {
        let content = phys.trim_end_matches(['\r', '\n']);
        match out.last_mut() {
            Some(last) if content.starts_with([' ', '\t']) => {
                last.2.push_str(&content[1..]);
                last.1 = pos + phys.len();
            }
            _ if !content.trim().is_empty() => {
                out.push((pos, pos + phys.len(), content.to_owned()));
            }
            _ => {}
        }
        pos += phys.len();
    }
    out
}

/// `BEGIN:X` → `(true, X)`, `END:X` → `(false, X)`, upper case.
fn begin_end(line: &str) -> Option<(bool, String)> {
    let (head, value) = line.split_at(value_colon(line)?);
    let value = value[1..].trim().to_ascii_uppercase();
    match head.trim().to_ascii_uppercase().as_str() {
        "BEGIN" => Some((true, value)),
        "END" => Some((false, value)),
        _ => None,
    }
}

/// Property name without vCard group, upper case (`item1.TEL;…` → `TEL`).
pub(crate) fn property_name(line: &str) -> String {
    let head = line.split([':', ';']).next().unwrap_or("");
    head.rsplit('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase()
}

/// Byte index of the first `:` outside double quotes.
fn value_colon(line: &str) -> Option<usize> {
    let mut quoted = false;
    line.char_indices().find_map(|(i, c)| {
        quoted ^= c == '"';
        (c == ':' && !quoted).then_some(i)
    })
}

/// Name and parameters, split at `;` outside quotes.
fn head_parts(head: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut quoted, mut from) = (false, 0);
    for (i, c) in head.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                out.push(&head[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(&head[from..]);
    out
}

fn param_name(p: &str) -> String {
    p.split('=')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase()
}

/// The part of `line` before the value: name and parameters.
pub(crate) fn head(line: &str) -> &str {
    value_colon(line).map_or(line, |i| &line[..i])
}

/// The raw value of `line`.
pub(crate) fn raw_value(line: &str) -> &str {
    value_colon(line).map_or("", |i| &line[i + 1..])
}

/// The parameters of `line` as written (`;TZID=…`), without the name.
pub(crate) fn params(line: &str) -> &str {
    let head = head(line);
    head_parts(head)
        .first()
        .map_or("", |name| &head[name.len()..])
}

fn encoded(head: &str) -> bool {
    head_parts(head).iter().skip(1).any(|p| {
        matches!(
            param_name(p).as_str(),
            "ENCODING" | "CHARSET" | "QUOTED-PRINTABLE" | "BASE64"
        )
    })
}

/// `line` with its value replaced, name and parameters kept verbatim.
fn with_value(line: &str, value: &str) -> Res<String> {
    let Some(colon) = value_colon(line) else {
        return refuse("line without value");
    };
    if encoded(&line[..colon]) {
        return refuse("encoded value (ENCODING or CHARSET)");
    }
    Ok(format!("{}:{value}", &line[..colon]))
}

/// `line` with parameter `name` set or removed; the other parameters and
/// the value stay verbatim.
fn with_param(line: &str, name: &str, value: Option<&str>) -> Res<String> {
    let Some(colon) = value_colon(line) else {
        return refuse("line without value");
    };
    let head = &line[..colon];
    let mut parts: Vec<String> = Vec::new();
    let mut set = false;
    for (i, p) in head_parts(head).into_iter().enumerate() {
        if i > 0 && param_name(p) == name {
            if let (Some(v), false) = (value, set) {
                parts.push(format!("{name}={}", param_value(v)));
                set = true;
            }
        } else {
            parts.push(p.to_owned());
        }
    }
    if let (Some(v), false) = (value, set) {
        parts.push(format!("{name}={}", param_value(v)));
    }
    Ok(format!("{}{}", parts.join(";"), &line[colon..]))
}

fn param_value(v: &str) -> String {
    if v.contains([':', ';', ',']) {
        format!("\"{}\"", v.replace('"', "'"))
    } else {
        v.to_owned()
    }
}

/// A TEXT value escaped (RFC 5545 3.3.11, RFC 6350 3.4).
pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Folds `line` at 75 octets on char boundaries and ends it with `eol`.
fn fold(line: &str, eol: &str) -> String {
    let (mut out, mut len) = (String::with_capacity(line.len() + 8), 0);
    for c in line.chars() {
        if len + c.len_utf8() > 75 {
            out.push_str(eol);
            out.push(' ');
            len = 1;
        }
        out.push(c);
        len += c.len_utf8();
    }
    out.push_str(eol);
    out
}

/// Applies a JSCalendar/JSContact `PatchObject` to `doc` (RFC 8984 1.4.9):
/// each key is a JSON pointer without the leading `/`, `null` removes.
/// Missing intermediate objects are created, so `recurrenceOverrides/<id>/excluded`
/// works without the override.
pub(crate) fn apply(doc: &mut Value, patch: &PatchObject) -> Res<()> {
    for (pointer, value) in patch {
        let tokens: Vec<String> = pointer
            .split('/')
            .map(|t| t.replace("~1", "/").replace("~0", "~"))
            .collect();
        let Some((last, path)) = tokens.split_last() else {
            continue;
        };
        let mut at = &mut *doc;
        for t in path {
            at = match at {
                Value::Object(m) => m
                    .entry(t.clone())
                    .or_insert_with(|| Value::Object(serde_json::Map::new())),
                Value::Array(a) => match t.parse::<usize>().ok().and_then(|i| a.get_mut(i)) {
                    Some(v) => v,
                    None => return refuse_fields(vec![pointer.clone()], "no such array item"),
                },
                _ => return refuse_fields(vec![pointer.clone()], "pointer into a scalar"),
            };
        }
        match (at, value) {
            (Value::Object(m), Value::Null) => {
                m.remove(last);
            }
            (Value::Object(m), v) => {
                m.insert(last.clone(), v.clone());
            }
            (Value::Array(a), v) => match last.parse::<usize>() {
                Ok(i) if i < a.len() && v.is_null() => {
                    a.remove(i);
                }
                Ok(i) if i < a.len() => a[i] = v.clone(),
                Ok(i) if i == a.len() && !v.is_null() => a.push(v.clone()),
                _ => return refuse_fields(vec![pointer.clone()], "no such array item"),
            },
            _ => return refuse_fields(vec![pointer.clone()], "pointer into a scalar"),
        }
    }
    Ok(())
}

/// The patch from `base` to `current`: top-level members, and one pointer
/// per entry below the members in `deep` (objects keyed by id), so that a
/// three-way merge sees per-entry changes.
pub(crate) fn diff(
    base: &serde_json::Map<String, Value>,
    current: &serde_json::Map<String, Value>,
    deep: &[&str],
) -> PatchObject {
    let mut patch = PatchObject::new();
    let keys: std::collections::BTreeSet<&String> = base.keys().chain(current.keys()).collect();
    for k in keys {
        let (b, c) = (base.get(k), current.get(k));
        if b == c {
            continue;
        }
        if let (true, Some(Value::Object(b)), Some(Value::Object(c))) =
            (deep.contains(&k.as_str()), b, c)
        {
            for (id, v) in diff(b, c, &[]) {
                patch.insert(
                    format!("{k}/{}", id.replace('~', "~0").replace('/', "~1")),
                    v,
                );
            }
        } else {
            patch.insert(k.clone(), c.cloned().unwrap_or(Value::Null));
        }
    }
    patch
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAL: &str = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nX-A;X-P=\"a,b\":1\r\nSUMMARY:old\r\n  folded\r\nUID:u\r\nDTSTART:20261110T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn splice_touches_only_target_line() {
        let doc = Doc::<ICalendar>::parse(CAL.as_bytes()).unwrap();
        let mut b = doc.block(1);
        let i = b.first("SUMMARY").unwrap();
        b.set_value(i, "new").unwrap();
        let (c, n) = (doc.comps[1].begin, doc.comps[1].end + 1);
        let out = doc.render(vec![(c, n, b.lines)]).unwrap();
        assert_eq!(
            out,
            CAL.replace("SUMMARY:old\r\n  folded\r\n", "SUMMARY:new\r\n")
        );
    }

    #[test]
    fn single_line_qp_is_refused_not_corrupted() {
        // Regression from the spike: a value-only splice kept
        // ENCODING=QUOTED-PRINTABLE over a plain value, so "ext=12 café" was
        // read back by clients as "ext\x12 cafÃ©".
        for line in [
            "TEL;CELL;ENCODING=QUOTED-PRINTABLE:+420=20123",
            "TEL;CELL;QUOTED-PRINTABLE:+420=20123",
            "TEL;CELL;CHARSET=UTF-8:+420 123",
            "TEL;CELL;ENCODING=b:KzQyMA==",
        ] {
            let body =
                format!("BEGIN:VCARD\r\nVERSION:3.0\r\nN:Doe;Jan\r\n{line}\r\nEND:VCARD\r\n");
            let doc = Doc::<VCard>::parse(body.as_bytes()).unwrap();
            let mut b = doc.block(0);
            let i = b.first("TEL").unwrap();
            let err = b.set_value(i, "ext=12 café").unwrap_err();
            assert!(err.reason.contains("encoded"), "{line}: {err}");
        }
    }

    #[test]
    fn a_broken_line_is_caught_by_the_reparse() {
        let doc = Doc::<ICalendar>::parse(CAL.as_bytes()).unwrap();
        let mut b = doc.block(1);
        let i = b.first("X-A").unwrap();
        // A new line with a raw line break that ends the component early.
        b.lines[i].text = "X-A:1\r\nEND:VEVENT".into();
        let (c, n) = (doc.comps[1].begin, doc.comps[1].end + 1);
        assert!(doc.render(vec![(c, n, b.lines)]).is_err());
    }

    #[test]
    fn params_are_set_and_removed_verbatim() {
        let line = "ATTENDEE;CN=\"Doe; Jan\";PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:a@b";
        assert_eq!(
            with_param(line, "PARTSTAT", Some("ACCEPTED")).unwrap(),
            "ATTENDEE;CN=\"Doe; Jan\";PARTSTAT=ACCEPTED;RSVP=TRUE:mailto:a@b"
        );
        assert_eq!(
            with_param(line, "RSVP", None).unwrap(),
            "ATTENDEE;CN=\"Doe; Jan\";PARTSTAT=NEEDS-ACTION:mailto:a@b"
        );
        assert_eq!(
            with_param("ATTENDEE:mailto:a@b", "PARTSTAT", Some("DECLINED")).unwrap(),
            "ATTENDEE;PARTSTAT=DECLINED:mailto:a@b"
        );
        assert_eq!(params("DTSTART;TZID=\"A:B\":2026"), ";TZID=\"A:B\"");
    }

    #[test]
    fn folds_on_octets_and_keeps_the_eol() {
        let line = format!("SUMMARY:{}", "ž".repeat(60));
        let f = fold(&line, "\n");
        assert!(f.split('\n').all(|l| l.len() <= 75));
        assert!(!f.contains('\r'));
        assert_eq!(logical_lines(&f)[0].2, line);
    }

    #[test]
    fn pointers() {
        let mut doc = serde_json::json!({"title": "a", "list": [1, 2], "m": {}});
        let patch: PatchObject = serde_json::from_str(
            r#"{"title": null, "list/1": 3, "list/2": 4, "m/x~1y/excluded": true}"#,
        )
        .unwrap();
        apply(&mut doc, &patch).unwrap();
        assert_eq!(
            doc,
            serde_json::json!({"list": [1, 3, 4], "m": {"x/y": {"excluded": true}}})
        );
        let back = diff(
            serde_json::json!({"title": "a", "m": {}})
                .as_object()
                .unwrap(),
            doc.as_object().unwrap(),
            &["m"],
        );
        assert_eq!(
            Value::Object(back),
            serde_json::json!({"title": null, "list": [1, 3, 4], "m/x~1y": {"excluded": true}})
        );
    }
}
