// The edits random runs make, and the facts of a document they compare.

/// One change of a document. Indices are taken modulo what is there.
#[derive(Debug, Clone)]
enum Edit {
    /// Sets a member, or removes it (`Null`).
    Set(&'static str, Value),
    /// Adds an entry to a list.
    Add(&'static str, usize, Value),
    /// Sets a member of an entry of a list or map, or removes it.
    Within(&'static str, usize, &'static str, Value),
    Drop(&'static str, usize),
    Move(&'static str, usize, usize),
    /// Adds an entry to a map.
    Put(&'static str, &'static str, Value),
    /// The account answers the invitation, if it is a guest.
    Reply(&'static str),
}

impl Edit {
    fn apply(&self, doc: &mut Value) {
        let doc = doc.as_object_mut().unwrap();
        let set = |m: &mut serde_json::Map<String, Value>, k: &str, v: &Value| match v {
            Value::Null => drop(m.remove(k)),
            v => drop(m.insert(k.to_owned(), v.clone())),
        };
        match self {
            Edit::Set(k, v) => set(doc, k, v),
            Edit::Add(k, i, v) => {
                let l = doc
                    .entry(*k)
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .unwrap();
                let id = |v: &Value| v.get("address").or(v.get("number")).cloned();
                if !l.iter().any(|e| id(e) == id(v)) {
                    l.insert(i % (l.len() + 1), v.clone());
                }
            }
            Edit::Put(k, key, v) => {
                let m = doc
                    .entry(*k)
                    .or_insert_with(|| json!({}))
                    .as_object_mut()
                    .unwrap();
                // An entry is itself, not one of these twice.
                let id = |e: &Value| [e["email"].clone(), e["trigger"]["offset"].clone()];
                let same = |e: &Value| e == v || (v.get("name").is_none() && id(e) == id(v));
                if !m.values().any(same) {
                    m.insert((*key).to_owned(), v.clone());
                }
            }
            Edit::Within(k, i, member, v) => match doc.get_mut(*k) {
                Some(Value::Array(l)) if !l.is_empty() => {
                    let i = i % l.len();
                    set(l[i].as_object_mut().unwrap(), member, v);
                }
                Some(Value::Object(m)) if !m.is_empty() => {
                    let i = i % m.len();
                    set(
                        m.values_mut().nth(i).unwrap().as_object_mut().unwrap(),
                        member,
                        v,
                    );
                }
                _ => {}
            },
            Edit::Reply(status) => {
                let guests = doc.get_mut("participants").and_then(Value::as_object_mut);
                let mut guests = guests.into_iter().flat_map(|m| m.values_mut());
                if let Some(own) = guests.find(|p| p["email"] == "ann@x.test") {
                    own["participationStatus"] = json!(status);
                }
            }
            Edit::Drop(k, i) => match doc.get_mut(*k) {
                Some(Value::Array(l)) if !l.is_empty() => drop(l.remove(i % l.len())),
                Some(Value::Object(m)) if !m.is_empty() => {
                    let key = m.keys().nth(i % m.len()).unwrap().clone();
                    m.remove(&key);
                }
                _ => {}
            },
            Edit::Move(k, i, j) => {
                if let Some(Value::Array(l)) = doc.get_mut(*k)
                    && !l.is_empty()
                {
                    let e = l.remove(i % l.len());
                    l.insert(j % (l.len() + 1), e);
                }
            }
        }
        // An empty list or map is an absent one.
        doc.retain(|_, v| !matches!(v, Value::Array(l) if l.is_empty()));
        doc.retain(|k, v| k == "roles" || !matches!(v, Value::Object(m) if m.is_empty()));
    }
}

fn entry(list: &'static str) -> impl Strategy<Value = Value> {
    let (key, values): (_, &[&str]) = match list {
        "emails" => ("address", &["a@x.test", "b@x.test", "c@x.test", "d@x.test"]),
        _ => (
            "number",
            &["+420111111111", "+420222222222", "+420333333333"],
        ),
    };
    let label = option::of(Just("boat"));
    let pref = option::weighted(0.4, 1..=2u8);
    (proptest::sample::select(values), label, pref).prop_map(move |(v, label, pref)| {
        let mut e = json!({ key: v });
        if let Some(l) = label {
            e["label"] = json!(l);
        }
        if let Some(p) = pref {
            e["pref"] = json!(p);
        }
        e
    })
}

fn contact_edit() -> impl Strategy<Value = Edit> {
    let list = || prop_oneof![Just("emails"), Just("phones")];
    prop_oneof![
        4 => (list(), any::<u8>()).prop_flat_map(|(l, i)| {
            entry(l).prop_map(move |e| Edit::Add(l, i.into(), e))
        }),
        2 => (list(), any::<u8>()).prop_map(|(l, i)| Edit::Drop(l, i.into())),
        3 => (list(), any::<u8>(), any::<u8>())
            .prop_map(|(l, i, j)| Edit::Move(l, i.into(), j.into())),
        2 => (list(), any::<u8>(), option::of(1..=3u8))
            .prop_map(|(l, i, p)| Edit::Within(l, i.into(), "pref", json!(p))),
        2 => (list(), any::<u8>(), option::of(prop_oneof![Just("boat"), Just("car")]))
            .prop_map(|(l, i, v)| Edit::Within(l, i.into(), "label", json!(v))),
        1 => option::of(vec("[a-z]{1,6}", 1..3)).prop_map(|v| Edit::Set("nicknames", json!(v))),
        1 => option::of("[a-z]{1,9}").prop_map(|v| Edit::Set("notes", json!(v.map(|v| [v])))),
        1 => Just(Edit::Set("titles", json!(["Countess"]))),
        // A vCard has no line for a wedding of which only the year is known.
        3 => prop_oneof![
            Just(json!({ "year": 1835, "month": 7, "day": 8 })),
            Just(json!({ "year": 1835 })),
        ]
        .prop_map(|date| Edit::Set("anniversaries", json!([{ "kind": "wedding", "date": date }]))),
    ]
}

fn event_edit() -> impl Strategy<Value = Edit> {
    let guest = (0..4usize, any::<bool>(), 0..5usize).prop_map(|(who, reply, role)| {
        let who = ["ann", "bob", "cat", "dan"][who];
        let role = ["attendee", "optional", "chair", "owner", "informational"][role];
        let mut p =
            json!({ "email": format!("{who}@x.test"), "roles": { "attendee": true, role: true } });
        if reply {
            p["expectReply"] = json!(true);
        }
        Edit::Put("participants", who, p)
    });
    let alert = (0..3usize, any::<bool>()).prop_map(|(i, whole)| {
        let offset = if whole { "-PT10M" } else { "-PT90S" };
        let alert = json!({ "trigger": { "@type": "OffsetTrigger", "offset": offset, "relativeTo": "start" }, "action": "display" });
        Edit::Put("alerts", ["1", "2", "x"][i], alert)
    });
    prop_oneof![
        6 => guest,
        5 => any::<u8>().prop_map(|i| Edit::Drop("participants", i.into())),
        2 => (any::<u8>(), any::<bool>())
            .prop_map(|(i, v)| Edit::Within("participants", i.into(), "expectReply", json!(v))),
        2 => (any::<u8>(), option::of("[a-z]{1,6}"))
            .prop_map(|(i, v)| Edit::Within("participants", i.into(), "name", json!(v))),
        1 => (any::<u8>(), any::<bool>()).prop_map(|(i, v)| {
            let roles = if v { json!({ "attendee": true, "optional": true }) } else { json!({ "attendee": true }) };
            Edit::Within("participants", i.into(), "roles", roles)
        }),
        2 => prop_oneof![Just("accepted"), Just("declined")].prop_map(Edit::Reply),
        2 => alert,
        1 => any::<u8>().prop_map(|i| Edit::Drop("alerts", i.into())),
        2 => (0..2usize, "[a-z]{1,6}").prop_map(|(i, name)| {
            Edit::Put("locations", ["location", "b"][i], json!({ "name": name }))
        }),
        1 => any::<u8>().prop_map(|i| Edit::Drop("locations", i.into())),
        2 => "[a-z]{1,9}".prop_map(|v| Edit::Set("title", json!(v))),
        2 => option::of("[a-z]{1,9}").prop_map(|v| Edit::Set("description", json!(v))),
        1 => prop_oneof![Just("public"), Just("private"), Just("secret")]
            .prop_map(|v| Edit::Set("privacy", json!(v))),
        1 => prop_oneof![Just("free"), Just("busy")]
            .prop_map(|v| Edit::Set("freeBusyStatus", json!(v))),
        1 => (0..9u8).prop_map(|v| Edit::Set("sequence", json!(v))),
        1 => prop_oneof![Just("PT60M"), Just("PT2H")].prop_map(|v| Edit::Set("duration", json!(v))),
        1 => any::<bool>().prop_map(|v| Edit::Set("useDefaultAlerts", json!(v))),
    ]
}

fn task_edit() -> impl Strategy<Value = Edit> {
    let maybe = |k: &'static str, v: Value| {
        any::<bool>().prop_map(move |set| Edit::Set(k, if set { v.clone() } else { Value::Null }))
    };
    prop_oneof![
        2 => "[a-z]{1,9}".prop_map(|v| Edit::Set("title", json!(v))),
        2 => option::of("[a-z]{1,9}").prop_map(|v| Edit::Set("description", json!(v))),
        4 => prop_oneof![Just(Value::Null), Just(json!("2026-12-01T00:00:00")), Just(json!("2026-12-02T10:30:00"))]
            .prop_map(|v| Edit::Set("due", v)),
        3 => prop_oneof![Just(Value::Null), Just(json!(true)), Just(json!(false))]
            .prop_map(|v| Edit::Set("showWithoutTime", v)),
        2 => prop_oneof![Just("needs-action"), Just("completed"), Just("in-process")]
            .prop_map(|v| Edit::Set("progress", json!(v))),
        1 => (0..9u8).prop_map(|v| Edit::Set("priority", json!(v))),
        1 => (0..=100u8).prop_map(|v| Edit::Set("percentComplete", json!(v))),
        1 => maybe("keywords", json!(["a"])),
        1 => any::<bool>().prop_map(|v| Edit::Set("hidden", json!(v))),
    ]
}

/// A document said as facts a person would check, whatever keys, order or
/// spelling the provider gives it: an entry of a list or map is called by
/// what it is. A default is a fact like any other.
fn facts(doc: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut add = |at: String, v: &Value| {
        if v.is_object() || v.is_array() {
            let mut open = vec![(at, v)];
            while let Some((at, v)) = open.pop() {
                match v {
                    Value::Object(m) => {
                        open.extend(m.iter().map(|(k, v)| (format!("{at}/{k}"), v)))
                    }
                    Value::Array(l) => {
                        open.extend(l.iter().enumerate().map(|(i, v)| (format!("{at}/{i}"), v)));
                    }
                    v => drop(out.insert(at, v.to_string())),
                }
            }
        } else {
            out.insert(at, v.to_string());
        }
    };
    for (k, v) in doc.as_object().unwrap() {
        // The time of the last change is the engine's.
        if k == "updated" {
            continue;
        }
        let name = |e: &Value| match k.as_str() {
            "emails" => e["address"].clone(),
            "phones" => e["number"].clone(),
            "participants" => e["email"].clone(),
            "locations" => e["name"].clone(),
            "alerts" => e["trigger"]["offset"].clone(),
            _ => Value::Null,
        };
        let entries: Vec<&Value> = match (k.as_str(), v) {
            ("emails" | "phones", Value::Array(l)) => l.iter().collect(),
            ("participants" | "locations" | "alerts", Value::Object(m)) => m.values().collect(),
            _ => {
                add(k.clone(), v);
                continue;
            }
        };
        for e in entries {
            let at = format!("{k}/{}", name(e));
            // Absent they say the same (RFC 8984, 4.4.6).
            if k == "participants" {
                add(format!("{at}/expectReply"), &json!(false));
                add(format!("{at}/participationStatus"), &json!("needs-action"));
            }
            add(at, e);
        }
    }
    let hour = |v: &mut String| *v = v.replace("PT60M", "PT1H");
    out.get_mut("duration").map(hour);
    out
}

/// What the roles of `facts` imply: who is `optional` or `chair` is an
/// `attendee` too, a provider has one role for both.
fn implied(facts: &BTreeMap<String, String>) -> Vec<String> {
    let set = facts.iter().filter(|(_, v)| *v == "true");
    set.filter_map(|(k, _)| k.strip_suffix("/optional").or(k.strip_suffix("/chair")))
        .map(|k| format!("{k}/attendee"))
        .collect()
}

/// [`facts`] with what they imply: whether a provider still says one of them.
fn told(doc: &Value) -> BTreeMap<String, String> {
    let mut out = facts(doc);
    let implied = implied(&out);
    out.extend(implied.into_iter().map(|k| (k, "true".to_owned())));
    out
}

/// [`facts`] without what they imply: equal only if a provider says the same
/// role, so a plain `attendee` is not one who is `optional`.
fn told_apart(doc: &Value) -> BTreeMap<String, String> {
    let mut out = facts(doc);
    let implied = implied(&out);
    out.retain(|k, _| !implied.contains(k));
    out
}

/// What `after` says that `before` does not, and `then` does not say either;
/// with `all` also what an entry may only repeat.
fn unmet(before: &Value, after: &Value, then: &Value, all: bool) -> Vec<String> {
    let (was, now) = (facts(before), facts(after));
    let (want, then) = (told_apart(after), told_apart(then));
    let keys: BTreeSet<&String> = was.keys().chain(now.keys()).collect();
    // An address corrected in place keeps the rest of its entry, which the
    // edit then only repeats: `pref` is the provider's.
    let entry = |k: &str| -> Option<(String, String)> {
        let (list, member) = (k.split('/').next()?, k.rsplit('/').next()?);
        let id = k.strip_prefix(list)?.strip_suffix(member)?;
        let gone = |f: &BTreeMap<String, String>| !f.keys().any(|k| k.contains(id));
        (list == "emails" || list == "phones").then_some(())?;
        (gone(&was) || gone(&now)).then(|| (list.to_owned(), member.to_owned()))
    };
    let repeated = |k: &str| {
        let Some((list, member)) = entry(k) else {
            return false;
        };
        let same = |(b, v): (&String, &String)| {
            entry(b).as_ref() == Some(&(list.clone(), member.clone())) && now.get(k) == Some(v)
        };
        was.iter().any(same)
    };
    keys.into_iter()
        .filter(|k| was.get(*k) != now.get(*k) && want.get(*k) != then.get(*k))
        .filter(|k| all || !repeated(k))
        // Absent is `false` (RFC 8984, 4.1.3), and of no date it says nothing
        // that it has a time.
        .filter(|k| {
            let whole = |f: &BTreeMap<String, String>| f.get(*k).is_some_and(|v| v == "true");
            *k != "showWithoutTime"
                || (whole(&was) != whole(&now)
                    && whole(&want) != whole(&then)
                    && (after.get("due").is_some() || whole(&now)))
        })
        .map(|k| format!("{k}: {:?}, not {:?}", then.get(k), want.get(k)))
        .collect()
}

/// What the provider `had`, `after` keeps and `then` has no more: the one
/// location of an iCalendar event gives way to another.
fn displaced(had: &Value, after: &Value, then: &Value) -> Vec<String> {
    let (had, want, then) = (told(had), told(after), told(then));
    let kept = want.iter().filter(|(k, v)| had.get(*k) == Some(*v));
    kept.filter(|(k, v)| then.get(*k) != Some(*v))
        .map(|(k, v)| format!("{k}: no more {v:?}"))
        .collect()
}

/// The lists of entries, each with the member that tells them apart.
const LISTS: [(&str, &str); 2] = [("emails", "address"), ("phones", "number")];

/// The entries of `list` that two documents share, in the order of `a`.
fn order(list: &str, id: &str, a: &Value, b: &Value) -> Vec<String> {
    let ids = |doc: &Value| -> Vec<String> {
        let l = doc[list].as_array();
        l.iter()
            .flat_map(|l| l.iter())
            .map(|e| e[id].to_string())
            .collect()
    };
    let other = ids(b);
    ids(a).into_iter().filter(|x| other.contains(x)).collect()
}

/// `patch` of `before` for a provider that has `theirs`: the entries only it
/// has stay in every list and map that the patch replaces.
fn beside(before: &Value, patch: &Members, theirs: &Value) -> Members {
    let mut out = patch.clone();
    let id = |k: &str, e: &Value| match k {
        "emails" => e["address"].clone(),
        "phones" => e["number"].clone(),
        "participants" => e["email"].clone(),
        _ => e["trigger"]["offset"].clone(),
    };
    let has = |k: &str, v: Option<&Value>, e: &Value| match v {
        Some(Value::Array(l)) => l.iter().any(|o| id(k, o) == id(k, e)),
        Some(Value::Object(m)) => m.values().any(|o| id(k, o) == id(k, e)),
        _ => false,
    };
    for k in ["emails", "phones", "participants", "alerts"] {
        let (Some(new), Some(theirs)) = (patch.get(k), theirs.get(k)) else {
            continue;
        };
        let own = |e: &&Value| !has(k, before.get(k), e) && !has(k, Some(new), e);
        let all = match theirs {
            Value::Array(l) => {
                let new = new.as_array().into_iter().flatten();
                Value::Array(new.chain(l.iter().filter(own)).cloned().collect())
            }
            theirs => {
                let mut all = new.as_object().cloned().unwrap_or_default();
                let theirs = theirs.as_object().into_iter().flatten();
                for (key, e) in theirs.filter(|(_, e)| own(e)) {
                    // Our entry can have the key of another one of theirs.
                    let free = !all.contains_key(key);
                    let key = if free { key.clone() } else { format!("{key}-theirs") };
                    all.insert(key, e.clone());
                }
                Value::Object(all)
            }
        };
        out.insert(k.to_owned(), all);
    }
    out
}
