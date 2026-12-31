//! `PROPFIND` and the properties of a resource.

use std::fmt::Write as _;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::serve::{content_type, status, xml};
use super::state::{Res, resolve};
use super::xml::{El, empty_el, esc, multistatus_open, response};
use super::{
    Collection, Cx, Host, Inner, Kind, NS_CALDAV, NS_CARDDAV, NS_CS, NS_DAV, Profile, Quirk,
    SYNC_TOKEN_PREFIX, State,
};

/// Properties `allprop` returns (where the resource has them).
const ALLPROP: [(&str, &str); 4] = [
    (NS_DAV, "resourcetype"),
    (NS_DAV, "displayname"),
    (NS_DAV, "getetag"),
    (NS_DAV, "getcontenttype"),
];

pub(super) fn propfind(
    cx: &Cx<'_>,
    s: &State,
    path: &str,
    depth1: bool,
    doc: Option<&El>,
) -> Response {
    let Some(res) = resolve(cx.inner, s, path) else {
        return status(StatusCode::NOT_FOUND);
    };
    if let Some(d) = doc
        && !d.is(NS_DAV, "propfind")
    {
        return (StatusCode::BAD_REQUEST, "expected D:propfind").into_response();
    }
    // `None` = allprop (also an empty body and `propname`).
    let wanted: Option<Vec<(String, String)>> = doc.and_then(|d| d.kid(NS_DAV, "prop")).map(|p| {
        p.kids
            .iter()
            .map(|k| (k.ns.clone(), k.name.clone()))
            .collect()
    });
    let mut targets = vec![(path_of(cx.inner, &res), res.clone())];
    if depth1 {
        match &res {
            Res::Home(cal) => {
                let home = cx.inner.home(*cal);
                for p in s.collections.keys().filter(|p| p.starts_with(&home)) {
                    targets.push((p.clone(), Res::Collection(p.clone())));
                }
            }
            Res::Collection(col) => {
                for (name, o) in &s.collections[col].objects {
                    if o.body.is_some() {
                        targets.push((
                            format!("{col}{name}"),
                            Res::Object(col.clone(), name.clone()),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = multistatus_open();
    for (href, res) in &targets {
        let (found, missing) = match &wanted {
            Some(w) => {
                let mut found = String::new();
                let mut missing = String::new();
                for (ns, name) in w {
                    match prop(cx, s, res, ns, name) {
                        Some(v) => found.push_str(&v),
                        None => missing.push_str(&empty_el(ns, name)),
                    }
                }
                (found, missing)
            }
            None => (
                ALLPROP
                    .iter()
                    .filter_map(|(ns, n)| prop(cx, s, res, ns, n))
                    .collect(),
                String::new(),
            ),
        };
        response(&mut out, href, &found, &missing);
    }
    out.push_str("</D:multistatus>\n");
    xml(StatusCode::MULTI_STATUS, out)
}

fn path_of(inner: &Inner, res: &Res) -> String {
    match res {
        Res::Root => "/".into(),
        Res::Principal => inner.principal(),
        Res::Home(cal) => inner.home(*cal),
        Res::Collection(p) => p.clone(),
        Res::Object(c, n) => format!("{c}{n}"),
    }
}

/// One property of a resource as a complete element, or `None` (a `404` propstat).
fn prop(cx: &Cx<'_>, s: &State, res: &Res, ns: &str, name: &str) -> Option<String> {
    let inner = cx.inner;
    let icloud = inner.config.profile == Profile::Icloud;
    let col = match res {
        Res::Collection(p) | Res::Object(p, _) => s.collections.get(p),
        _ => None,
    };
    let obj = match res {
        Res::Object(p, n) => s.collections[p].objects.get(n),
        _ => None,
    };
    // Which home sets the principal on this host reports.
    let (cal_here, card_here) = if inner.split() {
        let card = matches!(cx.host, Host::Carddav | Host::CarddavPartition);
        (!card, card)
    } else {
        (true, true)
    };
    let v = match (ns, name) {
        (NS_DAV, "resourcetype") => {
            let inside = resource_type(res, col)?;
            format!("<D:resourcetype>{inside}</D:resourcetype>")
        }
        (NS_DAV, "displayname") => match res {
            Res::Collection(_) => format!("<D:displayname>{}</D:displayname>", esc(&col?.name)),
            Res::Principal => format!("<D:displayname>{}</D:displayname>", esc(&inner.config.user)),
            _ => return None,
        },
        (NS_DAV, "owner") if obj.is_none() => {
            let c = col?;
            let href = if c.has(Quirk::OwnedByUser) {
                inner.principal()
            } else if c.has(Quirk::OwnedByOther) {
                format!(
                    "{}-of-somebody-else/",
                    inner.principal().trim_end_matches('/')
                )
            } else {
                return None;
            };
            format!("<D:owner><D:href>{href}</D:href></D:owner>")
        }
        (NS_DAV, "current-user-principal") => {
            format!(
                "<D:current-user-principal><D:href>{}</D:href></D:current-user-principal>",
                inner.principal()
            )
        }
        (NS_DAV, "principal-URL") if matches!(res, Res::Principal) => {
            format!(
                "<D:principal-URL><D:href>{}</D:href></D:principal-URL>",
                inner.principal()
            )
        }
        (NS_CALDAV, "calendar-home-set") if matches!(res, Res::Principal) && cal_here => format!(
            "<C:calendar-home-set><D:href>{}</D:href></C:calendar-home-set>",
            esc(&inner.home_href(true))
        ),
        (NS_CARDDAV, "addressbook-home-set") if matches!(res, Res::Principal) && card_here => {
            format!(
                "<CR:addressbook-home-set><D:href>{}</D:href></CR:addressbook-home-set>",
                esc(&inner.home_href(false))
            )
        }
        (NS_CALDAV, "supported-calendar-component-set") if obj.is_none() => match col?.kind {
            Kind::Calendar(comps) if !comps.is_empty() => {
                let mut v = String::from("<C:supported-calendar-component-set>");
                for c in comps {
                    let _ = write!(v, "<C:comp name=\"{c}\"/>");
                }
                v + "</C:supported-calendar-component-set>"
            }
            _ => return None,
        },
        (NS_DAV, "supported-report-set") if obj.is_none() => report_set(col?)?,
        ("http://apple.com/ns/ical/", "calendar-color") if obj.is_none() => {
            if !col?.has(Quirk::Colored) {
                return None;
            }
            "<A:calendar-color xmlns:A=\"http://apple.com/ns/ical/\">#FF2968FF</A:calendar-color>"
                .into()
        }
        (NS_CS, "getctag") if obj.is_none() => {
            let c = col.filter(|c| matches!(c.kind, Kind::Calendar(_) | Kind::AddressBook))?;
            if c.has(Quirk::NoCtag) {
                return None;
            }
            format!("<CS:getctag>ctag-{}</CS:getctag>", c.changed)
        }
        (NS_DAV, "sync-token") if obj.is_none() => {
            let Res::Collection(p) = res else { return None };
            if !col?.syncs() {
                return None;
            }
            format!(
                "<D:sync-token>{SYNC_TOKEN_PREFIX}{p}{}</D:sync-token>",
                s.version
            )
        }
        (NS_DAV, "current-user-privilege-set") if obj.is_none() => privilege_set(col?, icloud),
        // T11: iCloud answers 404 for it.
        (NS_CARDDAV, "supported-address-data")
            if !icloud && obj.is_none() && col?.kind == Kind::AddressBook =>
        {
            "<CR:supported-address-data>\
             <CR:address-data-type content-type=\"text/vcard\" version=\"3.0\"/>\
             <CR:address-data-type content-type=\"text/vcard\" version=\"4.0\"/>\
             </CR:supported-address-data>"
                .into()
        }
        (NS_DAV, "getetag") => format!("<D:getetag>{}</D:getetag>", esc(&col?.etag(obj?)?)),
        (NS_DAV, "getcontenttype") => {
            obj?;
            format!(
                "<D:getcontenttype>{}</D:getcontenttype>",
                content_type(col?)
            )
        }
        (NS_CALDAV, "calendar-data") | (NS_CARDDAV, "address-data") => {
            let c = col?;
            if c.data_prop() != (ns, name) {
                return None;
            }
            let tag = if ns == NS_CALDAV {
                "C:calendar-data"
            } else {
                "CR:address-data"
            };
            format!("<{tag}>{}</{tag}>", esc(obj?.body.as_ref()?))
        }
        _ => return None,
    };
    Some(v)
}

/// The children of `resourcetype`.
fn resource_type(res: &Res, col: Option<&Collection>) -> Option<&'static str> {
    Some(match res {
        Res::Root | Res::Home(_) => "<D:collection/>",
        Res::Principal => "<D:collection/><D:principal/>",
        Res::Object(..) => "",
        Res::Collection(_) => match col?.kind {
            Kind::Calendar(_) if col?.has(Quirk::SharedToUser) => {
                "<D:collection/><C:calendar/><CS:shared/>"
            }
            Kind::Calendar(_) => "<D:collection/><C:calendar/>",
            Kind::AddressBook => "<D:collection/><CR:addressbook/>",
            Kind::ScheduleInbox => "<D:collection/><C:schedule-inbox/>",
            Kind::ScheduleOutbox => "<D:collection/><C:schedule-outbox/>",
            Kind::Notifications => "<D:collection/><CS:notification/>",
            Kind::Subscribed => "<D:collection/><CS:subscribed/>",
        },
    })
}

fn report_set(c: &Collection) -> Option<String> {
    let mut reports: Vec<(&str, &str)> = match c.kind {
        Kind::Calendar(_) => vec![("C", "calendar-query"), ("C", "calendar-multiget")],
        Kind::AddressBook => vec![("CR", "addressbook-multiget")],
        _ => return None,
    };
    if c.syncs() {
        reports.push(("D", "sync-collection"));
    }
    let mut v = String::from("<D:supported-report-set>");
    for (p, r) in reports {
        let _ = write!(
            v,
            "<D:supported-report><D:report><{p}:{r}/></D:report></D:supported-report>"
        );
    }
    Some(v + "</D:supported-report-set>")
}

fn privilege_set(c: &Collection, icloud: bool) -> String {
    let privs: &[&str] = if c.has(Quirk::ReadOnly) {
        &["read", "read-current-user-privilege-set"]
    } else if icloud {
        // T11's sets.
        match c.kind {
            Kind::AddressBook => &[
                "read",
                "write",
                "bind",
                "read-acl",
                "read-current-user-privilege-set",
            ],
            Kind::Notifications => &["read", "unbind", "read-current-user-privilege-set"],
            _ => &[
                "read",
                "write",
                "write-content",
                "write-properties",
                "bind",
                "unbind",
                "read-free-busy",
                "read-current-user-privilege-set",
            ],
        }
    } else {
        &[
            "read",
            "write",
            "write-properties",
            "write-content",
            "bind",
            "unbind",
            "read-current-user-privilege-set",
        ]
    };
    let mut v = String::from("<D:current-user-privilege-set>");
    for p in privs {
        let _ = write!(v, "<D:privilege><D:{p}/></D:privilege>");
    }
    v + "</D:current-user-privilege-set>"
}

pub(super) fn props_of(
    cx: &Cx<'_>,
    s: &State,
    res: &Res,
    props: &[(String, String)],
) -> (String, String) {
    let mut found = String::new();
    let mut missing = String::new();
    for (ns, n) in props {
        match prop(cx, s, res, ns, n) {
            Some(v) => found.push_str(&v),
            None => missing.push_str(&empty_el(ns, n)),
        }
    }
    (found, missing)
}
