//! Contacts whose `N` holds the components past vCard 3.0 (surname2 and
//! generation, RFC 9554): the fake DAV server and Radicale serve the same
//! cards and expect the same. A write keeps what the server stores of them,
//! and only setting or changing one is refused, before anything is sent.

use serde_json::{Value, json};

use super::keys::Keys;

/// The cards, as `(file name, body)`: one of vCard 3.0 and one of 4.0, each
/// with seven `N` components.
pub const CARDS: [(&str, &str); 2] = [
    (
        "parts-3.vcf",
        "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:parts-3\r\nFN:Ada Lovelace\r\n\
         N:Lovelace;Ada;;;;Byron;III\r\nEND:VCARD\r\n",
    ),
    (
        "parts-4.vcf",
        "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:parts-4\r\nFN:Ada Lovelace\r\n\
         N:Lovelace;Ada;;;;Byron;III\r\nEND:VCARD\r\n",
    ),
];

/// The `N` line of a stored card.
fn n_line(body: &str) -> String {
    let line = body
        .lines()
        .find(|l| l.starts_with("N:") || l.starts_with("N;"));
    line.unwrap_or_else(|| panic!("no N in {body}")).to_owned()
}

/// `name` with the component of `kind` set to `value`, added if absent.
fn with(name: &Value, kind: &str, value: &str) -> Value {
    let mut name = name.clone();
    let parts = name["components"].as_array_mut().expect("components");
    match parts.iter_mut().find(|p| p["kind"] == kind) {
        Some(p) => p["value"] = json!(value),
        None => parts.push(json!({ "kind": kind, "value": value })),
    }
    name
}

/// For each of [`CARDS`], once the server holds it: an edit of another
/// field and of another name part is written with the server's `N` kept
/// apart from that part, and setting generation or surname2 is refused
/// naming the part (its value where the server kept it), with the stored
/// body as it was. `stored(file)` reads
/// the body the server holds.
pub async fn check(k: &Keys<'_>, stored: impl AsyncFn(&str) -> String) {
    for (file, _) in CARDS {
        let uid = file.trim_end_matches(".vcf");
        let (id, e) = k.entity("contact", uid).await;
        let body = stored(file).await;
        let n = n_line(&body);
        let update = |rev: &Value, patch: Value| json!({ "op": "update", "kind": "contact", "entity": id, "base_rev": rev, "patch": patch });
        let (s, v) = k
            .post(
                &format!("{uid}-nick"),
                &update(&e["rev"], json!({ "nicknames": ["Countess"] })),
            )
            .await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{uid}: {v}");
        let after = stored(file).await;
        assert!(after.contains("Countess"), "{uid}: {after}");
        assert_eq!(n_line(&after), n, "{uid}: {after}");

        let (_, e) = k.entity("contact", uid).await;
        let name = &e["canonical"]["name"];
        let given = with(name, "given", "Augusta Ada");
        let (s, v) = k
            .post(
                &format!("{uid}-given"),
                &update(&e["rev"], json!({ "name": given })),
            )
            .await;
        assert_eq!((s, &v["state"]), (200, &json!("synced")), "{uid}: {v}");
        let after = stored(file).await;
        assert_eq!(n_line(&after), n.replace(";Ada;", ";Augusta Ada;"), "{uid}");

        let (_, e) = k.entity("contact", uid).await;
        let name = &e["canonical"]["name"];
        for kind in ["generation", "surname2"] {
            let set = with(name, kind, "IV");
            let at = set["components"].as_array().expect("components");
            let at = at.iter().position(|p| p["kind"] == kind).expect("set");
            let (s, v) = k
                .post(
                    &format!("{uid}-{kind}"),
                    &update(&e["rev"], json!({ "name": set })),
                )
                .await;
            // A part the server kept is changed, one it dropped added.
            let kept = name["components"].as_array().expect("components");
            let field = match kept.iter().any(|p| p["kind"] == kind) {
                true => format!("name/components/{at}/value"),
                false => format!("name/components/{at}"),
            };
            let field = json!([field]);
            let refused = (s, &v["error"], &v["fields"]);
            assert_eq!(
                refused,
                (422, &json!("unsupported_field"), &field),
                "{uid}: {v}"
            );
            assert_eq!(stored(file).await, after, "{uid} {kind}");
        }
    }
}
