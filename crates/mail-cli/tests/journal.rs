//! `RUST_LOG=trace mail …` ne laisse écrire que nos crates sous `info` — `docs/PRIVACY.md` §8,
//! `mailcore::journal`.
//!
//! L'indexation lit chaque corps et fait travailler une bibliothèque tierce bavarde. L'analyseur HTML,
//! qui écrirait les caractères du message, n'est sur le chemin d'aucune commande aujourd'hui : c'est la
//! règle qui est vérifiée, pas ce seul cas.

#![allow(clippy::unwrap_used)]

use camino::Utf8Path;
use mailcore::{NewMessage, Store};

const BODY: &str = "SENTINELLECORPS7f3a";

#[test]
fn no_level_puts_a_body_on_the_terminal() {
    let raw = format!(
        "From: jean@exemple.invalid\r\nSubject: bonjour\r\n\
         Content-Type: text/html; charset=utf-8\r\n\r\n<table><p>{BODY}</p></table>\r\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap();
    {
        let store = Store::open(root).unwrap();
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let writer = store.writer().unwrap();
        writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: None,
                date: 1_700_000_000,
                from_addr: "jean@exemple.invalid",
                from_name: None,
                subject: "bonjour",
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer.commit().unwrap();
    }
    let mail = |arguments: &[&str]| {
        let done = std::process::Command::new(env!("CARGO_BIN_EXE_mail"))
            .args(["--store", root.as_str()])
            .args(arguments)
            .env("RUST_LOG", "trace")
            // Sans quoi les codes de couleur séparent le niveau de ce qui l'entoure, et rien ne se lit.
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        (
            String::from_utf8(done.stdout).unwrap(),
            String::from_utf8(done.stderr).unwrap(),
        )
    };
    let (_, said) = mail(&["index"]);
    let leaks: Vec<&str> = said
        .lines()
        .filter(|line| {
            let low = line.contains(" DEBUG ") || line.contains(" TRACE ");
            line.contains(BODY) || (low && !line.contains(" mail"))
        })
        .take(3)
        .collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
    // La variable règle toujours notre code, et le corps a bien été lu : il se trouve.
    assert!(said.contains("mailcore::store"), "{said}");
    let (found, _) = mail(&["search", BODY]);
    assert!(found.contains("bonjour"), "{found}");
}
