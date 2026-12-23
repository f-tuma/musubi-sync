//! The real shapes: every fixture and corpus body a codec reads as an item.

use std::path::Path;

use musubi_engine::{Apart, Attendance};
use musubi_google::{GoogleCodec, PeopleCodec, TasksCodec};
use musubi_ical::{IcalCodec, VCardCodec};
use musubi_model::patch::Map;
use musubi_model::provider::Decoded;
use musubi_model::remote::MediaType;
use musubi_model::write::{
    CodecWrite, ContactPatch, EventPatch, KindWrite, TaskPatch, Unsupported,
};
use musubi_model::{Contact, EntityKind, Event, Raw, Task};
use serde_json::Value;

use crate::edits::{self, Edit};

/// A body as a provider has it, and how its codec reads and writes it.
pub struct Shape {
    pub name: String,
    pub provider: &'static str,
    pub kind: EntityKind,
    pub raw: Raw,
    /// The canonical document of `raw`.
    pub doc: Map,
    pub read: fn(&Raw) -> Option<Map>,
    pub encode: fn(&Raw, Map) -> Result<Raw, Unsupported>,
    /// What the provider stores of a document (`CodecWrite::project`).
    pub stored: fn(Value) -> Map,
}

/// The address the account answers invitations under: a Google calendar's
/// is the one Google marks as `self`. CalDAV gives none.
fn own_address(provider: &str, raw: &Raw) -> Option<String> {
    if provider != "Google Calendar" {
        return None;
    }
    let body: Value = serde_json::from_slice(&raw.body).expect("JSON");
    let people = body["attendees"].as_array().into_iter().flatten();
    let mut own = people
        .chain([&body["organizer"], &body["creator"]])
        .filter(|p| p["self"] == true);
    Some(own.next()?["email"].as_str()?.to_owned())
}

impl Shape {
    pub fn edits(&self) -> Vec<Edit> {
        match self.kind {
            EntityKind::Event => edits::event(&self.doc, self.own().as_deref()),
            EntityKind::Task => edits::task(&self.doc),
            _ => edits::contact(&self.doc),
        }
    }

    /// The shape once `edit` is written.
    pub fn after(&self, edit: Map) -> Result<Shape, Unsupported> {
        let raw = (self.encode)(&self.raw, edit)?;
        let doc = (self.read)(&raw).expect("the written body reads");
        Ok(Shape {
            name: self.name.clone(),
            raw,
            doc,
            ..*self
        })
    }

    fn own(&self) -> Option<String> {
        own_address(self.provider, &self.raw)
    }

    /// What the account may write of participants. Only Google delivers the
    /// invitations of the calendars it has.
    pub fn attendance(&self) -> Attendance {
        Attendance {
            own: self.own().into_iter().collect(),
            channel: self.provider == "Google Calendar",
        }
    }

    /// Where the provider keeps the exceptions of the series. A body is a
    /// series without any at Google, where each is an object of its own.
    pub fn apart(&self) -> Apart {
        match self.provider {
            "Google Calendar" => Apart::Objects { held: false },
            _ => Apart::No,
        }
    }
}

fn map<T: serde::Serialize>(t: &T) -> Map {
    match serde_json::to_value(t) {
        Ok(Value::Object(m)) => m,
        other => panic!("an item is an object: {other:?}"),
    }
}

fn read<C: CodecWrite<K>, K: KindWrite>(raw: &Raw) -> Option<Map>
where
    K::Canonical: serde::Serialize,
{
    match C::decode(raw) {
        Decoded::Canonical(c) => Some(map(&c)),
        _ => None,
    }
}

fn stored<C: CodecWrite<K>, K: KindWrite>(doc: Value) -> Map
where
    K::Canonical: serde::Serialize + serde::de::DeserializeOwned,
{
    let item: K::Canonical = serde_json::from_value(doc).expect("an item");
    map(&C::project(&item))
}

/// The changed occurrences of a Google series are written as events of
/// their own; the body carries them for the writer.
fn read_event(raw: &Raw) -> Option<Map> {
    let mut doc = read::<GoogleCodec, Event>(raw)?;
    let body: Value = serde_json::from_slice(&raw.body).expect("JSON");
    for i in body["musubi.instances"].as_array().into_iter().flatten() {
        let at = i["recurrenceId"].as_str().expect("a time").to_owned();
        let all = doc
            .entry("recurrenceOverrides")
            .or_insert_with(|| serde_json::json!({}));
        all[at] = i["override"].clone();
    }
    Some(doc)
}

/// The files of `dir` (from the repository root) with the extension `ext`.
fn files(dir: &str, ext: &str) -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(dir);
    let list = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    let mut paths: Vec<_> = list.map(|f| f.expect("an entry").path()).collect();
    paths.retain(|p| p.extension().is_some_and(|e| e == ext));
    paths.sort();
    let name = |p: &Path| {
        p.file_name()
            .expect("a file")
            .to_string_lossy()
            .into_owned()
    };
    let body = |p: &Path| std::fs::read(p).expect("a readable file");
    paths.iter().map(|p| (name(p), body(p))).collect()
}

const GOOGLE: &str = "crates/musubi-google/tests/fixtures";
const ICAL: &str = "crates/musubi-ical/tests/fixtures";
const SYNTH: &str = "spikes/calcard-fidelity/corpus/synth";
const MUSUBI: &str = "spikes/calcard-fidelity/corpus/musubi";

pub fn all() -> Vec<Shape> {
    let google = |d: &str| format!("{GOOGLE}/{d}");
    let ical = |d: &str| format!("{ICAL}/{d}");
    let live = ["documented", "live", "live/t10", "live/t13"].map(google);
    let calendars = [ical("shapes"), SYNTH.to_owned(), MUSUBI.to_owned()];
    let with = |own: String, rest: &[String]| -> Vec<String> {
        std::iter::once(own).chain(rest.iter().cloned()).collect()
    };
    let mut out = Vec::new();
    let mut add = |dirs: Vec<String>, ext: &str, like: Shape| {
        for (name, body) in dirs.iter().flat_map(|d| files(d, ext)) {
            let raw = Raw {
                media_type: like.raw.media_type,
                body,
            };
            if let Some(doc) = (like.read)(&raw) {
                out.push(Shape {
                    name,
                    raw,
                    doc,
                    ..like
                });
            }
        }
    };
    macro_rules! like {
        ($provider:literal, $media:ident, $kind:ident, $codec:ty, $patch:ident, $read:expr) => {
            Shape {
                name: String::new(),
                provider: $provider,
                kind: EntityKind::$kind,
                raw: Raw {
                    media_type: MediaType::$media,
                    body: Vec::new(),
                },
                doc: Map::new(),
                read: $read,
                encode: |raw, p| <$codec as CodecWrite<$kind>>::encode(Some(raw), &$patch(p)),
                stored: stored::<$codec, $kind>,
            }
        };
    }
    add(
        with(google("events"), &live),
        "json",
        like!(
            "Google Calendar",
            Json,
            Event,
            GoogleCodec,
            EventPatch,
            read_event
        ),
    );
    add(
        with(google("tasks"), &live),
        "json",
        like!(
            "Google Tasks",
            Json,
            Task,
            TasksCodec,
            TaskPatch,
            read::<TasksCodec, Task>
        ),
    );
    add(
        with(google("people"), &live),
        "json",
        like!(
            "Google People",
            Json,
            Contact,
            PeopleCodec,
            ContactPatch,
            read::<PeopleCodec, Contact>
        ),
    );
    add(
        with(ical("events"), &calendars),
        "ics",
        like!(
            "iCalendar event",
            Calendar,
            Event,
            IcalCodec,
            EventPatch,
            read::<IcalCodec, Event>
        ),
    );
    add(
        with(ical("tasks"), &calendars),
        "ics",
        like!(
            "iCalendar task",
            Calendar,
            Task,
            IcalCodec,
            TaskPatch,
            read::<IcalCodec, Task>
        ),
    );
    add(
        with(ical("contacts"), &calendars),
        "vcf",
        like!(
            "vCard",
            VCard,
            Contact,
            VCardCodec,
            ContactPatch,
            read::<VCardCodec, Contact>
        ),
    );
    out
}
