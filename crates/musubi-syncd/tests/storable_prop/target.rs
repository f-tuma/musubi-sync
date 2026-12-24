// The codecs a run writes with and the provider's side of its objects.

/// One provider's codec of one kind.
#[derive(Clone, Copy)]
struct Target {
    kind: EntityKind,
    google: bool,
}

impl Target {
    fn codecs(self) -> Codecs {
        // The account is one of the guests: only its own reply can change.
        let c = Codecs {
            own_address: Some(|_| Some("ann@x.test".into())),
            ..Codecs::default()
        };
        match self.google {
            true => Codecs {
                event: Some(DecodeFn::of::<GoogleCodec>()),
                task: Some(DecodeFn::of::<TasksCodec>()),
                contact: Some(DecodeFn::of::<PeopleCodec>()),
                event_write: Some(WriteFn::of::<Event, GoogleCodec>()),
                task_write: Some(WriteFn::of::<Task, TasksCodec>()),
                contact_write: Some(WriteFn::of::<Contact, PeopleCodec>()),
                excerpt: Some(musubi_google::excerpt),
                ..c
            },
            false => Codecs {
                event: Some(DecodeFn::of::<IcalCodec>()),
                task: Some(DecodeFn::of::<IcalCodec>()),
                contact: Some(DecodeFn::of::<VCardCodec>()),
                event_write: Some(WriteFn::of::<Event, IcalCodec>()),
                task_write: Some(WriteFn::of::<Task, IcalCodec>()),
                contact_write: Some(WriteFn::of::<Contact, VCardCodec>()),
                excerpt: Some(musubi_ical::excerpt),
                ..c
            },
        }
    }

    /// The same as an older build had them: they drop without a word what
    /// the provider does not store. With `GROW` the provider also adds
    /// members of its own to what it is sent ([`grown`]).
    fn silent<const GROW: bool>(self) -> Codecs {
        let c = self.codecs();
        match self.google {
            true => Codecs {
                event_write: Some(silent::<Event, GoogleCodec, GROW>()),
                task_write: Some(silent::<Task, TasksCodec, GROW>()),
                contact_write: Some(silent::<Contact, PeopleCodec, GROW>()),
                ..c
            },
            false => Codecs {
                event_write: Some(silent::<Event, IcalCodec, GROW>()),
                task_write: Some(silent::<Task, IcalCodec, GROW>()),
                contact_write: Some(silent::<Contact, VCardCodec, GROW>()),
                ..c
            },
        }
    }

    fn decode(self, raw: &Raw) -> Value {
        match (self.kind, self.google) {
            (EntityKind::Contact, true) => decoded::<Contact, PeopleCodec>(raw),
            (EntityKind::Contact, _) => decoded::<Contact, VCardCodec>(raw),
            (EntityKind::Task, true) => decoded::<Task, TasksCodec>(raw),
            (EntityKind::Task, _) => decoded::<Task, IcalCodec>(raw),
            (_, true) => decoded::<Event, GoogleCodec>(raw),
            (_, false) => decoded::<Event, IcalCodec>(raw),
        }
    }

    /// The provider's object for `doc`, as a person made it there.
    fn native(self, doc: &Value) -> Raw {
        let list = |k: &str| doc[k].as_array().cloned().unwrap_or_default();
        let (media_type, body) = match (self.kind, self.google) {
            (EntityKind::Contact, true) => {
                // The first entry of each list is the primary one.
                let entries = |k: &str, v: &str| -> Vec<Value> {
                    let of = |(i, e): (usize, &Value)| json!({ "value": e[v], "type": e["label"], "metadata": { "primary": i == 0 } });
                    list(k).iter().enumerate().map(of).collect()
                };
                let person = json!({
                    "resourceName": format!("people/{}", doc["uid"].as_str().unwrap()),
                    "names": [{ "displayName": "Ada", "givenName": "Ada" }],
                    "emailAddresses": entries("emails", "address"),
                    "phoneNumbers": entries("phones", "number"),
                });
                (MediaType::Json, person.to_string())
            }
            (EntityKind::Contact, _) => {
                let mut s = format!(
                    "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:{}\r\nFN:Ada\r\n",
                    doc["uid"].as_str().unwrap()
                );
                for (k, name, v) in [("emails", "EMAIL", "address"), ("phones", "TEL", "number")] {
                    for (i, e) in list(k).iter().enumerate() {
                        let pref = if i == 0 { ";PREF=1" } else { "" };
                        s += &format!("{name}{pref}:{}\r\n", e[v].as_str().unwrap());
                    }
                }
                (MediaType::VCard, s + "END:VCARD\r\n")
            }
            (EntityKind::Task, true) => {
                let mut task = json!({ "id": doc["uid"], "title": doc["title"], "status": "needsAction",
                                       "updated": "2026-01-01T00:00:00Z", "position": "0001" });
                if let Some(due) = doc["due"].as_str() {
                    task["due"] = json!(format!("{}T00:00:00.000Z", &due[..10]));
                }
                (MediaType::Json, task.to_string())
            }
            (EntityKind::Task, _) => {
                let due = doc["due"].as_str().map(|d| d[..10].replace('-', ""));
                let due = due.map(|d| format!("DUE;VALUE=DATE:{d}\r\n"));
                let s = format!(
                    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VTODO\r\nUID:{}\r\n\
                     DTSTAMP:20260101T000000Z\r\nSUMMARY:{}\r\n{}X-OTHER:kept\r\nEND:VTODO\r\nEND:VCALENDAR\r\n",
                    doc["uid"].as_str().unwrap(),
                    doc["title"].as_str().unwrap(),
                    due.unwrap_or_default(),
                );
                (MediaType::Calendar, s)
            }
            (_, true) => {
                let guests = doc["participants"].as_object().cloned().unwrap_or_default();
                let guests: Vec<Value> = guests
                    .values()
                    .map(|p| json!({ "email": p["email"] }))
                    .collect();
                let event = json!({
                    "id": doc["uid"], "iCalUID": doc["uid"], "summary": doc["title"],
                    "start": { "dateTime": "2026-12-01T10:00:00Z", "timeZone": "Etc/UTC" },
                    "end": { "dateTime": "2026-12-01T11:00:00Z", "timeZone": "Etc/UTC" },
                    "sequence": 2, "created": "2026-01-01T00:00:00Z",
                    "organizer": { "email": "org@example.test" }, "attendees": guests,
                    "reminders": { "useDefault": true },
                });
                (MediaType::Json, event.to_string())
            }
            (_, false) => {
                let s = format!(
                    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VEVENT\r\nUID:{}\r\n\
                     DTSTAMP:20260101T000000Z\r\nDTSTART:20261201T100000Z\r\nDURATION:PT1H\r\n\
                     SUMMARY:{}\r\nLOCATION:Room\r\nX-OTHER:kept\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
                    doc["uid"].as_str().unwrap(),
                    doc["title"].as_str().unwrap()
                );
                (MediaType::Calendar, s)
            }
        };
        Raw {
            media_type,
            body: body.into_bytes(),
        }
    }
}

/// `raw` as a provider stores it that adds members of its own: an organizer
/// and a room, default reminders, another address, a note. No entity edited
/// here learns of them.
fn grown(kind: EntityKind, raw: Raw) -> Raw {
    static ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let text = String::from_utf8(raw.body).unwrap();
    let body = match raw.media_type {
        MediaType::Json => {
            let mut v: Value = serde_json::from_str(&text).unwrap();
            let mut add = |k: &str, new: Value| {
                let list = v.as_object_mut().unwrap().entry(k).or_insert(json!([]));
                let list = list.as_array_mut().unwrap();
                if !list.contains(&new) {
                    list.push(new);
                }
            };
            if kind == EntityKind::Contact {
                add("emailAddresses", json!({ "value": "srv@x.test", "type": "other" }));
                add("phoneNumbers", json!({ "value": "+420999999999" }));
                add("nicknames", json!({ "value": "srv" }));
                v["resourceName"] = json!(format!("people/{id}"));
            } else if kind == EntityKind::Event {
                add("attendees", json!({ "email": "room@x.test", "resource": true, "responseStatus": "accepted" }));
                add("attendees", json!({ "email": "boss@x.test", "organizer": true, "responseStatus": "accepted" }));
                v["organizer"] = json!({ "email": "boss@x.test" });
                v["reminders"] = json!({ "useDefault": false, "overrides": [{ "method": "popup", "minutes": 30 }] });
                v["location"] = json!("srv");
            } else {
                v["notes"] = json!("srv");
                v["parent"] = json!("srv");
            }
            if kind != EntityKind::Contact {
                v["id"] = json!(format!("srv{id}"));
            }
            v.to_string()
        }
        MediaType::VCard => {
            let own = "EMAIL;TYPE=work:srv@x.test\r\nTEL:+420999999999\r\nNICKNAME:srv\r\nEND:VCARD";
            text.replace("END:VCARD", own)
        }
        _ => {
            let own = "ORGANIZER:mailto:boss@x.test\r\nATTENDEE;CUTYPE=ROOM;PARTSTAT=ACCEPTED:mailto:room@x.test\r\n\
                       CATEGORIES:srv\r\nBEGIN:VALARM\r\nUID:srv\r\nACTION:DISPLAY\r\nDESCRIPTION:srv\r\n\
                       TRIGGER:-PT30M\r\nEND:VALARM\r\n";
            let task = "PRIORITY:5\r\nCATEGORIES:srv\r\n";
            text.replace("END:VEVENT", &format!("{own}END:VEVENT"))
                .replace("END:VTODO", &format!("{task}END:VTODO"))
        }
    };
    Raw {
        media_type: raw.media_type,
        body: body.into_bytes(),
    }
}

fn silent<K: KindWrite, C: CodecWrite<K>, const GROW: bool>() -> WriteFn
where
    K::Canonical: serde::Serialize + std::fmt::Debug,
{
    WriteFn {
        encode: |base, patch| {
            let codec = WriteFn::of::<K, C>();
            let kept = |doc: &Value| match (codec.project)(doc) {
                Some(Value::Object(m)) => m,
                _ => panic!("the document does not project: {doc}"),
            };
            let old = base.map(decoded::<K, C>);
            let mut new = old.clone().unwrap_or_else(|| json!({}));
            musubi_model::patch::apply(&mut new, patch)?;
            let old = old.map(|old| kept(&old)).unwrap_or_default();
            let mut written = musubi_model::patch::diff(&old, &kept(&new));
            let raw = loop {
                let u = match (codec.encode)(base, &written) {
                    Ok(raw) => break raw,
                    Err(u) => u,
                };
                let all = written.len();
                let member = |f: &str| f.split('/').next().unwrap().to_owned();
                let refused: Vec<String> = u.fields.iter().map(|f| member(f)).collect();
                written.retain(|k, _| !refused.contains(&member(k)));
                // Google refuses own alerts for the default ones beside them.
                if written.len() == all && refused == ["alerts"] {
                    written.remove("useDefaultAlerts");
                }
                if written.len() == all {
                    return Err(u);
                }
            };
            Ok(if GROW { grown(K::KIND, raw) } else { raw })
        },
        project: |v| Some(v.clone()),
    }
}

fn decoded<K: KindWrite, C: Codec<K>>(raw: &Raw) -> Value
where
    K::Canonical: serde::Serialize + std::fmt::Debug,
{
    match C::decode(raw) {
        Decoded::Canonical(c) => serde_json::to_value(c).unwrap(),
        d => panic!("the provider's copy does not decode: {d:?}"),
    }
}

/// The iCalendar codec, wrong about a role in the same way when it writes and
/// when it projects: a plain attendee becomes an optional one. The engine
/// compares the one with the other and cannot see it.
fn misnames_attendees() -> WriteFn {
    fn misname(v: &mut Value) {
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    if k.ends_with("roles") && *v == json!({ "attendee": true }) {
                        *v = json!({ "optional": true });
                    }
                    misname(v);
                }
            }
            Value::Array(l) => l.iter_mut().for_each(misname),
            _ => {}
        }
    }
    WriteFn {
        encode: |base, patch| {
            let mut patch = Value::Object(patch.clone());
            misname(&mut patch);
            let patch = patch.as_object().unwrap();
            (WriteFn::of::<Event, IcalCodec>().encode)(base, patch)
        },
        project: |doc| {
            let mut doc = (WriteFn::of::<Event, IcalCodec>().project)(doc)?;
            misname(&mut doc);
            Some(doc)
        },
    }
}
