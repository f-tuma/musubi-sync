//! The XML of the fake DAV server: a small element tree, the parts of a
//! multistatus, and percent-coded hrefs.

use std::fmt::Write as _;

use quick_xml::NsReader;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;

use super::{NS_CALDAV, NS_CARDDAV, NS_CS, NS_DAV};

pub(super) fn multistatus_open() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"{NS_DAV}\" xmlns:C=\"{NS_CALDAV}\" xmlns:CR=\"{NS_CARDDAV}\" xmlns:CS=\"{NS_CS}\">\n"
    )
}

pub(super) fn response(out: &mut String, href: &str, found: &str, missing: &str) {
    let _ = write!(
        out,
        "<D:response><D:href>{}</D:href>",
        esc(&pct_encode(href))
    );
    // A response needs a propstat or a status (RFC 4918 14.24), also when no prop was asked.
    if !found.is_empty() || missing.is_empty() {
        let _ = write!(
            out,
            "<D:propstat><D:prop>{found}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"
        );
    }
    if !missing.is_empty() {
        let _ = write!(
            out,
            "<D:propstat><D:prop>{missing}</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>"
        );
    }
    out.push_str("</D:response>\n");
}

pub(super) fn status_response(out: &mut String, href: &str, line: &str) {
    let _ = writeln!(
        out,
        "<D:response><D:href>{}</D:href><D:status>HTTP/1.1 {line}</D:status></D:response>",
        esc(&pct_encode(href))
    );
}

pub(super) fn empty_el(ns: &str, name: &str) -> String {
    match ns {
        NS_DAV => format!("<D:{name}/>"),
        NS_CALDAV => format!("<C:{name}/>"),
        NS_CARDDAV => format!("<CR:{name}/>"),
        NS_CS => format!("<CS:{name}/>"),
        _ => format!("<X:{name} xmlns:X=\"{}\"/>", esc(ns)),
    }
}

pub(super) fn esc(s: &str) -> String {
    quick_xml::escape::escape(s).into_owned()
}

/// The decoded path of an href that may be an absolute URL.
pub(super) fn href_path(href: &str) -> String {
    pct_decode(match href.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => href,
    })
}

/// Percent-decodes a path; a `%` not followed by two hex digits stays as is.
pub(super) fn pct_decode(path: &str) -> String {
    let b = path.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = path
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encodes everything but unreserved characters and `/`, as Radicale
/// does (`a@b c.ics` → `a%40b%20c.ics`).
fn pct_encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &c in path.as_bytes() {
        if c.is_ascii_alphanumeric() || b"-._~/".contains(&c) {
            out.push(c as char);
        } else {
            let _ = write!(out, "%{c:02X}");
        }
    }
    out
}

/// One XML element with resolved namespace.
#[derive(Debug, Default)]
pub struct El {
    /// Namespace URI (empty when unbound).
    pub ns: String,
    /// Local name.
    pub name: String,
    /// Attributes by local name.
    pub attrs: Vec<(String, String)>,
    /// Text content, entities resolved (child text concatenated).
    pub text: String,
    /// Child elements.
    pub kids: Vec<El>,
}

impl El {
    /// The element is `{ns}name`.
    pub fn is(&self, ns: &str, name: &str) -> bool {
        self.ns == ns && self.name == name
    }

    /// The first child `{ns}name`.
    pub fn kid(&self, ns: &str, name: &str) -> Option<&El> {
        self.kids.iter().find(|k| k.is(ns, name))
    }

    /// Every child `{ns}name`.
    pub fn all<'a>(&'a self, ns: &'a str, name: &'a str) -> impl Iterator<Item = &'a El> {
        self.kids.iter().filter(move |k| k.is(ns, name))
    }

    /// An attribute by local name.
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Parses an XML document into its root element. No DTD processing, so no
/// external entities.
pub fn parse(xml: &str) -> Result<El, String> {
    let mut r = NsReader::from_str(xml);
    let mut stack = vec![El::default()];
    loop {
        let (res, ev) = r.read_resolved_event().map_err(|e| e.to_string())?;
        let ns = match res {
            ResolveResult::Bound(n) => n.as_ref().to_owned(),
            _ => String::new(),
        };
        let open = |e: &quick_xml::events::BytesStart<'_>| -> Result<El, String> {
            let mut attrs = Vec::new();
            for a in e.attributes() {
                let a = a.map_err(|e| e.to_string())?;
                let v = a
                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_err(|e| e.to_string())?;
                attrs.push((a.key.local_name().as_ref().to_owned(), v.into_owned()));
            }
            Ok(El {
                ns: ns.clone(),
                name: e.local_name().as_ref().to_owned(),
                attrs,
                ..El::default()
            })
        };
        let top = stack.len() - 1;
        match ev {
            Event::Start(e) => {
                let el = open(&e)?;
                stack.push(el);
            }
            Event::Empty(e) => {
                let el = open(&e)?;
                stack[top].kids.push(el);
            }
            Event::End(_) => {
                let el = stack.pop().ok_or("unbalanced end tag")?;
                stack.last_mut().ok_or("unbalanced end tag")?.kids.push(el);
            }
            Event::Text(t) => stack[top].text.push_str(&t.xml10_content()),
            Event::CData(t) => stack[top].text.push_str(&t.xml10_content()),
            Event::GeneralRef(g) => {
                if let Some(c) = g.resolve_char_ref().map_err(|e| e.to_string())? {
                    stack[top].text.push(c);
                } else {
                    let v = resolve_predefined_entity(&g).ok_or("unknown entity")?;
                    stack[top].text.push_str(v);
                }
            }
            Event::DocType(_) => return Err("DTD not allowed".into()),
            Event::Eof => break,
            _ => {}
        }
    }
    let mut root = stack
        .pop()
        .filter(|_| stack.is_empty())
        .ok_or("unclosed element")?;
    root.kids
        .pop()
        .filter(|_| root.kids.is_empty())
        .ok_or_else(|| "expected one root element".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_namespaces_and_entities() {
        let el = parse(
            "<?xml version=\"1.0\"?><d:sync-collection xmlns:d=\"DAV:\"><d:sync-token>a&amp;b&#33;</d:sync-token><d:prop><x:y xmlns:x=\"urn:x\"/></d:prop></d:sync-collection>",
        )
        .expect("parse");
        assert!(el.is(NS_DAV, "sync-collection"));
        assert_eq!(el.kid(NS_DAV, "sync-token").expect("token").text, "a&b!");
        assert!(el.kid(NS_DAV, "prop").expect("prop").kids[0].is("urn:x", "y"));
        assert!(parse("<a><b></a>").is_err());
        assert!(
            parse("<!DOCTYPE a [<!ENTITY e SYSTEM \"file:///etc/passwd\">]><a>&e;</a>").is_err()
        );
    }

    #[test]
    fn percent_coding_round_trips() {
        assert_eq!(pct_encode("/c/a@b c.ics"), "/c/a%40b%20c.ics");
        assert_eq!(pct_decode("/c/a%40b%20c.ics"), "/c/a@b c.ics");
        assert_eq!(pct_decode("/c/%C3%A9%zz%4"), "/c/é%zz%4");
        assert_eq!(
            pct_decode(&pct_encode("/c/žluť 100%.vcf")),
            "/c/žluť 100%.vcf"
        );
    }
}
