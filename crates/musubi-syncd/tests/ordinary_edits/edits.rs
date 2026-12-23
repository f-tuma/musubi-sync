//! The edits a user makes in the forms of the Musubi app, as patches of a
//! canonical document (`EventFormValues` and `TaskEditorModal` of the app:
//! one member, or the members one control sets together), and the plain
//! edits of a contact: every list entry changed and removed, one added.
//!
//! The app's link of an event or a task and its "Musubi attendees" are not
//! here: contract v0.1 has no member for them.

use jiff::civil::DateTime;
use jiff::{Span, ToSpan};
use musubi_model::patch::Map;
use serde_json::{Value, json};

/// An edit: what the user does, and the patch it makes.
pub type Edit = (String, Map);

struct Edits<'a> {
    doc: &'a Map,
    out: Vec<Edit>,
}

impl Edits<'_> {
    /// Adds an edit unless it changes nothing.
    fn add(&mut self, name: impl Into<String>, patch: Value) {
        let Value::Object(patch) = patch else {
            panic!("a patch is an object");
        };
        let same = |(k, v): (&String, &Value)| {
            musubi_model::patch::at(self.doc, k).unwrap_or(&Value::Null) == v
        };
        if !patch.iter().all(same) {
            self.out.push((name.into(), patch));
        }
    }

    fn has(&self, member: &str) -> bool {
        self.doc.get(member).is_some_and(|v| match v {
            Value::Null => false,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
            _ => true,
        })
    }

    /// Text put into a member, and taken out of one that has some.
    fn text(&mut self, member: &str) {
        self.add(format!("set {member}"), json!({ member: "Edited" }));
        if self.has(member) {
            self.add(format!("clear {member}"), json!({ member: null }));
        }
    }

    fn time(&self, member: &str) -> Option<DateTime> {
        self.doc.get(member)?.as_str()?.parse().ok()
    }

    fn list(&self, member: &str) -> Vec<Value> {
        let list = self.doc.get(member).and_then(Value::as_array);
        list.cloned().unwrap_or_default()
    }

    fn keys(&self, member: &str) -> Vec<(String, Value)> {
        let map = self.doc.get(member).and_then(Value::as_object);
        let step = |k: &String| k.replace('~', "~0").replace('/', "~1");
        map.into_iter()
            .flatten()
            .map(|(k, v)| (step(k), v.clone()))
            .collect()
    }
}

fn later(t: DateTime, by: Span) -> Value {
    json!(t.checked_add(by).expect("in range"))
}

/// The rules of the series, ended on the day of its first occurrence.
fn ended(e: &Edits<'_>) -> Value {
    let day = e.time("start").expect("an event starts").strftime("%Y%m%d");
    let rules = e.list("recurrenceRules").into_iter().map(|r| {
        let r = r.as_str().expect("a rule").to_owned();
        let open = r
            .split(';')
            .filter(|p| !p.starts_with("COUNT=") && !p.starts_with("UNTIL="));
        let open: String = open.map(|p| format!("{p};")).collect();
        format!("{open}UNTIL={day}")
    });
    rules.collect()
}

fn midnight(t: DateTime) -> DateTime {
    t.date().to_datetime(jiff::civil::Time::midnight())
}

/// `own`: the address the account answers invitations under.
pub fn event(doc: &Map, own: Option<&str>) -> Vec<Edit> {
    let mut e = Edits {
        doc,
        out: Vec::new(),
    };
    e.add("rename", json!({ "title": "Edited" }));
    e.text("description");
    match e.keys("locations").first() {
        None => e.add(
            "set location",
            json!({ "locations": { "location": { "name": "Room 9" } } }),
        ),
        Some((k, _)) => {
            let name = format!("locations/{k}/name");
            e.add("change location", json!({ name: "Room 9" }));
            e.add("clear location", json!({ "locations": null }));
        }
    }
    times(&mut e);
    recurrence(&mut e);
    if e.has("recurrenceRules") {
        e.add("cancel the series", json!({ "status": "cancelled" }));
    }
    for (k, p) in e.keys("participants") {
        let attends = p["roles"]
            .as_object()
            .is_some_and(|r| r.keys().any(|r| r != "owner"));
        if attends {
            let to = match p["participationStatus"] == "accepted" {
                true => "declined",
                false => "accepted",
            };
            let status = format!("participants/{k}/participationStatus");
            let is_own = own.is_some_and(|o| p["email"] == o);
            let name = match is_own {
                true => "reply",
                false => "reply for another",
            };
            e.add(name, json!({ status: to }));
        }
    }
    let alert = |offset: &str| {
        json!({ "trigger": { "@type": "OffsetTrigger", "offset": offset, "relativeTo": "start" },
                "action": "display" })
    };
    e.add(
        "set the only reminder",
        json!({ "alerts": { "1": alert("-PT45M") }, "useDefaultAlerts": false }),
    );
    let alerts = e.keys("alerts");
    if !alerts.is_empty() {
        e.add("add a reminder", json!({ "alerts/new": alert("-PT50M") }));
        e.add("clear reminders", json!({ "alerts": null }));
    }
    for (k, _) in alerts {
        e.add("remove a reminder", json!({ format!("alerts/{k}"): null }));
    }
    e.out
}

fn times(e: &mut Edits<'_>) {
    let start = e.time("start").expect("an event starts");
    let all_day = e.doc.get("showWithoutTime") == Some(&json!(true));
    e.add("a day later", json!({ "start": later(start, 1.day()) }));
    if e.has("recurrenceRules") {
        // The form moves the weekday of the rule along with the start.
        let on = |t: DateTime| {
            let day = t.strftime("%a").to_string().to_uppercase();
            let day = &day[..2];
            json!([format!("FREQ=WEEKLY;COUNT=30;BYDAY={day}")])
        };
        let next = start.checked_add(1.day()).expect("in range");
        e.add(
            "a day later by its weekday",
            json!({ "start": next, "recurrenceRules": on(next) }),
        );
    }
    if all_day {
        e.add("two days long", json!({ "duration": "P2D" }));
        e.add(
            "at a time",
            json!({ "showWithoutTime": false, "start": later(midnight(start), 9.hours()),
                    "timeZone": "Europe/Prague", "duration": "PT1H" }),
        );
        return;
    }
    e.add("an hour later", json!({ "start": later(start, 1.hour()) }));
    e.add("another length", json!({ "duration": "PT1H35M" }));
    e.add(
        "all day",
        json!({ "showWithoutTime": true, "start": midnight(start), "timeZone": null,
                "duration": "P1D" }),
    );
    for (name, zone) in [
        ("in another zone", json!("America/New_York")),
        ("in UTC", json!("Etc/UTC")),
        ("floating", Value::Null),
    ] {
        e.add(name, json!({ "timeZone": zone }));
    }
}

fn recurrence(e: &mut Edits<'_>) {
    let start = e.time("start").expect("an event starts");
    let overrides = e.keys("recurrenceOverrides");
    // The first exception of a series brings the member along.
    let none = overrides.is_empty();
    let except = |t: Value, o: Value| {
        let t = t.as_str().expect("a time");
        match none {
            true => json!({ "recurrenceOverrides": { t: o } }),
            false => json!({ format!("recurrenceOverrides/{t}"): o }),
        }
    };
    if !e.has("recurrenceRules") {
        if overrides.is_empty() && !e.has("recurrenceId") {
            e.add("repeat", json!({ "recurrenceRules": ["FREQ=WEEKLY"] }));
            e.add(
                "repeat ten times",
                json!({ "recurrenceRules": ["FREQ=DAILY;INTERVAL=2;COUNT=10"] }),
            );
        }
        return;
    }
    e.add(
        "another rule",
        json!({ "recurrenceRules": ["FREQ=DAILY;COUNT=400"] }),
    );
    // The changed occurrences after it go with it.
    e.add("end the series", json!({ "recurrenceRules": ended(e) }));
    e.add(
        "stop repeating",
        json!({ "recurrenceRules": null, "recurrenceOverrides": null }),
    );
    let first = start.to_string();
    if overrides.iter().all(|o| o.0 != first) {
        let one = |o| except(json!(start), o);
        e.add("cancel one", one(json!({ "excluded": true })));
        e.add("rename one", one(json!({ "title": "Edited" })));
        e.add("move one", one(json!({ "start": later(start, 1.day()) })));
    }
    // Five days on is no occurrence of a weekly or a monthly rule.
    let extra = later(start, 5.days());
    if overrides.iter().all(|o| json!(o.0) != extra) {
        e.add("an extra date", except(extra, json!({})));
    }
    for (k, o) in overrides {
        let one = format!("recurrenceOverrides/{k}");
        if o["excluded"] == true {
            e.add("restore one", json!({ one: null }));
        } else {
            e.add(
                "rename a changed one",
                json!({ format!("{one}/title"): "Edited" }),
            );
            e.add("cancel a changed one", json!({ one: { "excluded": true } }));
        }
    }
}

pub fn task(doc: &Map) -> Vec<Edit> {
    let mut e = Edits {
        doc,
        out: Vec::new(),
    };
    e.add("rename", json!({ "title": "Edited" }));
    e.text("description");
    for to in ["needs-action", "in-process", "completed", "cancelled"] {
        e.add(format!("status {to}"), json!({ "progress": to }));
    }
    for to in [0, 1, 5, 9] {
        e.add("set priority", json!({ "priority": to }));
    }
    let (start, due) = (e.time("start"), e.time("due"));
    let all_day = e.doc.get("showWithoutTime") == Some(&json!(true));
    // A date of the form is all-day; the first one brings the flag along.
    let first = |member: &str, at: &str| json!({ member: at, "showWithoutTime": true });
    match (start, due) {
        (None, None) => {
            e.add("set start", first("start", "2027-01-15T00:00:00"));
            e.add("set due", first("due", "2027-01-15T00:00:00"));
        }
        (Some(s), None) => e.add("set due", json!({ "due": later(s, 1.day()) })),
        (None, Some(d)) => e.add("set start", json!({ "start": later(d, -1.day()) })),
        _ => {}
    }
    for (member, at) in [("start", start), ("due", due)] {
        let Some(at) = at else { continue };
        // The start goes back and the due on, so that they stay in order.
        let by = if member == "start" { -1 } else { 1 };
        let mut day = json!({ member: later(at, by.days()) });
        if let Some(due) = due.filter(|_| member == "start" && e.has("recurrenceRules")) {
            day["due"] = later(due, by.days());
        }
        e.add(format!("another day of {member}"), day);
        if !all_day {
            let time = json!({ member: later(at, by.hours()) });
            e.add(format!("another time of {member}"), time);
        }
        e.add(format!("clear {member}"), json!({ member: null }));
    }
    if start.or(due).is_some() {
        let mut patch = json!({ "showWithoutTime": !all_day });
        for (member, at) in [("start", start), ("due", due)] {
            if let Some(at) = at {
                patch[member] = json!(midnight(at));
            }
        }
        patch["timeZone"] = if all_day {
            json!("Europe/Prague")
        } else {
            Value::Null
        };
        e.add(if all_day { "at a time" } else { "all day" }, patch);
    }
    e.out
}

pub fn contact(doc: &Map) -> Vec<Edit> {
    let mut e = Edits {
        doc,
        out: Vec::new(),
    };
    // A list, a new entry, and the members of an entry the user types.
    let lists = [
        (
            "emails",
            json!({ "address": "new@example.net" }),
            vec!["address"],
        ),
        ("phones", json!({ "number": "+420 999" }), vec!["number"]),
        (
            "addresses",
            json!({ "street": "New Street 1", "locality": "Brno" }),
            vec!["street", "locality", "postcode", "country"],
        ),
        (
            "links",
            json!({ "uri": "https://new.example" }),
            vec!["uri"],
        ),
        (
            "onlineServices",
            json!({ "uri": "https://new.example/@a" }),
            vec!["uri"],
        ),
        ("organizations", json!({ "name": "New Org" }), vec!["name"]),
        ("titles", json!("New Title"), vec![]),
        ("nicknames", json!("Newnick"), vec![]),
        ("notes", json!("New note"), vec![]),
    ];
    for (member, new, typed) in lists {
        let old = e.list(member);
        let with = |f: &dyn Fn(&mut Vec<Value>)| {
            let mut list = old.clone();
            f(&mut list);
            json!({ member: list })
        };
        e.add(format!("add to {member}"), with(&|l| l.push(new.clone())));
        for i in 0..old.len() {
            e.add(
                format!("remove from {member}"),
                with(&|l| {
                    l.remove(i);
                }),
            );
            if typed.is_empty() {
                let text = with(&|l| l[i] = json!("Edited"));
                e.add(format!("change {member}"), text);
            }
            for k in &typed {
                let text = match *k {
                    "address" => "edited@example.net",
                    "uri" => "https://edited.example",
                    _ => "Edited",
                };
                let change = with(&|l| {
                    l[i][*k] = json!(text);
                    if member == "addresses" {
                        // The form shows the parts; the whole is theirs.
                        l[i].as_object_mut().expect("an address").remove("full");
                    }
                });
                e.add(format!("change {k} in {member}"), change);
            }
            if ["emails", "phones", "addresses"].contains(&member) {
                let work = old[i]["contexts"] == json!(["work"]);
                let to = if work { "private" } else { "work" };
                // A label of its own is a type too: the new one replaces it.
                let typed = with(&|l| {
                    l[i]["contexts"] = json!([to]);
                    l[i].as_object_mut().expect("an entry").remove("label");
                });
                e.add(format!("change type in {member}"), typed);
            }
        }
    }
    for i in 0..e.list("organizations").len() {
        if e.list("titles").len() == e.list("organizations").len() {
            let without = |m: &str| {
                let mut l = e.list(m);
                l.remove(i);
                l
            };
            let job =
                json!({ "organizations": without("organizations"), "titles": without("titles") });
            e.add("remove a job", job);
        }
    }
    let birth = |d: Value| json!([{ "kind": "birth", "date": d }]);
    if e.list("anniversaries").len() <= 1 {
        e.add(
            "set birthday",
            json!({ "anniversaries": birth(json!({ "year": 2001, "month": 2, "day": 3 })) }),
        );
        e.add(
            "set birthday without year",
            json!({ "anniversaries": birth(json!({ "month": 2, "day": 3 })) }),
        );
    }
    if e.has("anniversaries") {
        e.add("clear birthday", json!({ "anniversaries": null }));
    }
    let name = json!({ "components": [{ "kind": "given", "value": "Ed" }, { "kind": "surname", "value": "Ited" }],
                       "full": "Ed Ited" });
    e.add("rename", json!({ "name": name }));
    e.out
}
