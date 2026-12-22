//! The untouched law on cards as real clients write them (Apple, iCloud,
//! Google's export, Nextcloud, Thunderbird, the RFC examples and this
//! repo's fixtures): one patch changes, adds, removes and reorders the
//! items of one list, and an accepted edit must leave every line of an
//! item it keeps byte for byte, with the lines of its group; a changed
//! item keeps its line's own parameters, its property and its group lines;
//! every line outside the list stays. A refusal names its fields.

use musubi_ical::VCardCodec;
use musubi_model::patch::Map;
use musubi_model::provider::{Codec, Decoded};
use musubi_model::remote::MediaType;
use musubi_model::write::{CodecWrite, ContactPatch};
use musubi_model::{Contact, Raw};
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::{Value, json};

const CARDS: &[&str] = &[
    "tests/fixtures/contacts/vcard3_apple.vcf",
    "tests/fixtures/contacts/vcard4.vcf",
    "tests/fixtures/contacts/org.vcf",
    "../../spikes/calcard-fidelity/corpus/synth/google_contacts_export.vcf",
    "../../spikes/calcard-fidelity/corpus/synth/icloud_contact_items.vcf",
    "../../spikes/calcard-fidelity/corpus/synth/nextcloud_contact.vcf",
    "../../spikes/calcard-fidelity/corpus/synth/thunderbird_v4.vcf",
    "../../spikes/calcard-fidelity/corpus/synth/rfc2426_v3_example.vcf",
    "../../spikes/calcard-fidelity/corpus/synth/rfc6350_v4_example.vcf",
    "../../spikes/calcard-fidelity/corpus/synth/rfc6350_v4_groups_related.vcf",
];

/// Shapes the files above lack: a foreign parameter on a note, a second
/// address in an Apple group, a profile under a property of its own.
const SHAPES: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:shapes\r\nFN:Ann Shape\r\nN:Shape;Ann;;;\r\n\
    EMAIL;X-A=1:a@example.com\r\nEMAIL;TYPE=INTERNET;TYPE=WORK:b@example.com\r\n\
    item1.EMAIL;TYPE=INTERNET:c@example.com\r\nitem1.X-ABLabel:Club\r\n\
    TEL;TYPE=CELL;X-SIM=2:+1 555 0100\r\nTEL;TYPE=WORK:+1 555 0101\r\n\
    item2.ADR;TYPE=HOME:;;Long Street 1;Prague;;110 00;CZ\r\nitem2.X-ABADR:cz\r\n\
    item3.ADR;TYPE=WORK:PO Box 5;Floor 2;Short Street 2;Brno;;602 00;CZ\r\nitem3.X-ABADR:cz\r\n\
    NOTE;LANGUAGE=cs;X-A=1:ahoj\r\nNOTE:second\r\nTITLE:Engineer\r\nTITLE;LANGUAGE=en:Lead\r\n\
    ORG:Acme;R&D\r\nORG;X-ID=7:Globex\r\nURL;X-KIND=blog:https://example.org/blog\r\nURL:https://example.org\r\n\
    X-SOCIALPROFILE;TYPE=mastodon;X-USER=ann:https://example.social/@ann\r\nIMPP;X-SERVICE-TYPE=Jabber:xmpp:ann@example.org\r\n\
    BDAY;X-B=1:19850412\r\nANNIVERSARY:20100506\r\nX-FOREIGN:keep\r\nEND:VCARD\r\n";

fn card(i: usize) -> String {
    if i == CARDS.len() {
        return SHAPES.to_owned();
    }
    let path = format!("{}/{}", env!("CARGO_MANIFEST_DIR"), CARDS[i]);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// The logical (unfolded) lines of a body.
fn lines(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in body.split("\r\n").filter(|l| !l.is_empty()) {
        match (l.strip_prefix(' ').or(l.strip_prefix('\t')), out.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => out.push(l.to_owned()),
        }
    }
    out
}

fn head(line: &str) -> &str {
    line.split(':').next().unwrap_or("")
}

fn group(line: &str) -> Option<String> {
    let name = head(line).split(';').next().unwrap_or("");
    name.rsplit_once('.').map(|(g, _)| g.to_ascii_lowercase())
}

fn name(line: &str) -> String {
    let name = head(line).split(';').next().unwrap_or("");
    name.rsplit('.').next().unwrap_or("").to_ascii_uppercase()
}

fn decode(body: &str) -> Option<Map> {
    let raw = Raw {
        media_type: MediaType::VCard,
        body: body.as_bytes().to_vec(),
    };
    match <VCardCodec as Codec<Contact>>::decode(&raw) {
        Decoded::Canonical(c) => match serde_json::to_value(&c) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        },
        _ => None,
    }
}

/// The members of a list, the properties their items are read from, and
/// the member of an item that a plain change of it replaces.
const LISTS: [(&str, &[&str], &str); 8] = [
    ("emails", &["EMAIL"], "address"),
    ("phones", &["TEL"], "number"),
    ("addresses", &["ADR"], "locality"),
    ("links", &["URL"], "uri"),
    (
        "onlineServices",
        &["IMPP", "SOCIALPROFILE", "X-SOCIALPROFILE"],
        "uri",
    ),
    ("notes", &["NOTE"], ""),
    ("titles", &["TITLE"], ""),
    ("organizations", &["ORG"], "name"),
];

/// The lines of each item of `member`: its line and the lines of its group.
/// A line is an item's when it reads as one alone.
fn blocks(all: &[String], member: &str, props: &[&str]) -> Vec<Vec<String>> {
    let version = all
        .iter()
        .find(|l| name(l) == "VERSION")
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for l in all.iter().filter(|l| props.contains(&name(l).as_str())) {
        let block: Vec<String> = match group(l) {
            None => vec![l.clone()],
            Some(g) => all
                .iter()
                .filter(|x| group(x).as_ref() == Some(&g))
                .cloned()
                .collect(),
        };
        let alone = format!(
            "BEGIN:VCARD\r\n{version}\r\nUID:u\r\nFN:x\r\n{}\r\nEND:VCARD\r\n",
            block.join("\r\n")
        );
        let reads = decode(&alone).is_some_and(|d| {
            d.get(member)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        });
        if reads {
            // The item's own line first.
            let mut block = block;
            block.retain(|x| x != l);
            block.insert(0, l.clone());
            out.push(block);
        }
    }
    out
}

#[derive(Debug, Clone)]
enum Fate {
    Keep,
    /// Another value of the item's own.
    Value,
    /// Another label, preference or context.
    Dress(u8),
    Remove,
}

fn fates() -> impl Strategy<Value = (Vec<Fate>, Vec<Index>, Option<(Index, Index)>)> {
    let fate = prop_oneof![
        4 => Just(Fate::Keep),
        2 => Just(Fate::Value),
        1 => (0..3u8).prop_map(Fate::Dress),
        2 => Just(Fate::Remove),
    ];
    (
        prop::collection::vec(fate, 6),
        prop::collection::vec(any::<Index>(), 0..3),
        prop::option::weighted(0.3, (any::<Index>(), any::<Index>())),
    )
}

/// `item` changed as `fate` says; `None` when the item has no such member.
fn changed(item: &Value, fate: &Fate, primary: &str, n: usize) -> Option<Value> {
    let mut v = item.clone();
    match fate {
        Fate::Value if primary.is_empty() => Some(json!(format!("changed text {n}"))),
        Fate::Value => {
            let new = match primary {
                "address" => format!("changed{n}@example.net"),
                "number" => format!("+99 {n}"),
                "uri" => format!("https://changed.example/{n}"),
                _ => format!("Changed {n}"),
            };
            v.as_object_mut()?.insert(primary.to_owned(), json!(new));
            Some(v)
        }
        Fate::Dress(kind) => {
            let m = v.as_object_mut()?;
            match kind {
                0 => m.insert("pref".into(), json!(1)),
                1 => m.insert("contexts".into(), json!(["work"])),
                _ => m.insert("label".into(), json!("Other one")),
            };
            Some(v)
        }
        _ => None,
    }
}

proptest! {
    #[test]
    fn a_list_edit_on_a_real_card_leaves_the_rest_alone(
        which in 0..=CARDS.len(),
        list in 0..LISTS.len(),
        (fates, adds, swap) in fates(),
    ) {
        let before = card(which);
        let Some(d) = decode(&before) else {
            return Ok(());
        };
        let (member, props, primary) = LISTS[list];
        let old: Vec<Value> = d.get(member).and_then(Value::as_array).cloned().unwrap_or_default();
        let all = lines(&before);
        let blocks = blocks(&all, member, props);
        prop_assume!(blocks.len() == old.len());
        // One patch: keep, change and remove the old items, add new ones,
        // and move one.
        let mut new: Vec<(Option<usize>, Value)> = Vec::new();
        let mut fate_of = Vec::new();
        for (i, item) in old.iter().enumerate() {
            let fate = fates[i % fates.len()].clone();
            let fate = match changed(item, &fate, primary, i) {
                Some(v) if v != *item => {
                    new.push((Some(i), v));
                    fate
                }
                _ if matches!(fate, Fate::Remove) => fate,
                _ => {
                    new.push((Some(i), item.clone()));
                    Fate::Keep
                }
            };
            fate_of.push(fate);
        }
        for (k, at) in adds.iter().enumerate() {
            let item = match (member, primary) {
                (_, "") => json!(format!("added text {k}")),
                ("addresses", _) => json!({"street": format!("Added Street {k}")}),
                ("organizations", _) => json!({"name": format!("Added Org {k}")}),
                (_, p) => json!({p: format!("https://added.example/{k}")}),
            };
            let _ = at;
            new.push((None, item));
        }
        // A reorder alone: with a change beside it, which item changed is
        // told by its place.
        let still = fate_of.iter().all(|f| matches!(f, Fate::Keep)) && adds.is_empty();
        if let (Some((a, b)), true) = (&swap, new.len() > 1 && still) {
            let (a, b) = (a.index(new.len()), b.index(new.len()));
            new.swap(a, b);
        }
        let list_now: Vec<Value> = new.iter().map(|n| n.1.clone()).collect();
        prop_assume!(list_now != old);
        let patch = Map::from_iter([(member.to_owned(), Value::Array(list_now))]);
        let raw = Raw { media_type: MediaType::VCard, body: before.clone().into_bytes() };
        let out = match VCardCodec::encode(Some(&raw), &ContactPatch(patch)) {
            Err(e) => {
                prop_assert!(!e.fields.is_empty(), "a refusal names no field: {e}");
                return Ok(());
            }
            Ok(out) => String::from_utf8_lossy(&out.body).into_owned(),
        };
        let now = lines(&out);
        let show = || format!("{fate_of:?}\n{out}");
        // Every line outside the list is as it was.
        let inside: Vec<&String> = blocks.iter().flatten().collect();
        let rest = |all: &[String], skip: &dyn Fn(&String) -> bool| -> Vec<String> {
            let mut v: Vec<String> = all.iter().filter(|l| !skip(l)).cloned().collect();
            v.sort();
            v
        };
        let was_rest = rest(&all, &|l| inside.contains(&l));
        let mut left = now.clone();
        for l in &was_rest {
            let at = left.iter().position(|x| x == l);
            prop_assert!(at.is_some(), "a line outside the list is gone: {l}\n{}", show());
            left.remove(at.unwrap_or(0));
        }
        for (i, block) in blocks.iter().enumerate() {
            let own = &block[0];
            let siblings: Vec<&String> = block[1..].iter().filter(|l| name(l) != "X-ABLABEL").collect();
            match fate_of[i] {
                Fate::Keep => {
                    for l in block {
                        prop_assert!(now.contains(l), "a line of a kept item changed: {l}\n{}", show());
                    }
                }
                Fate::Value | Fate::Dress(_) => {
                    // Its group lines stay, and its line keeps its property
                    // and the parameters no member carries.
                    for l in siblings {
                        prop_assert!(now.contains(l), "a group line of a changed item is gone: {l}\n{}", show());
                    }
                    let known = ["TYPE", "PREF", "VALUE", "LABEL", "X-SERVICE-TYPE"];
                    let foreign: Vec<&str> = head(own)
                        .split(';')
                        .skip(1)
                        .filter(|p| !known.contains(&p.split('=').next().unwrap_or("").to_ascii_uppercase().as_str()))
                        .collect();
                    let kept = now.iter().any(|l| {
                        name(l) == name(own) && foreign.iter().all(|p| head(l).split(';').any(|q| q == *p))
                    });
                    prop_assert!(kept, "a changed item lost its property or a parameter: {own}\n{}", show());
                }
                Fate::Remove => {}
            }
        }
    }
}
