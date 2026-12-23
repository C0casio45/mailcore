//! Tests de l'index vus de bout en bout : un vrai store, un vrai index, une vraie boîte.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use camino::Utf8Path;

use crate::index;
use crate::model::{FolderId, FolderKind, MessageFlags, MessageId};
use crate::store::Store;
use crate::store::write::NewMessage;
use crate::{Mailbox, Progress};

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
    let store = Store::open(&root).unwrap();
    (dir, store)
}

fn folder(store: &Store, path: &str, kind: FolderKind) -> FolderId {
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("imap", "compte").unwrap();
    let id = writer.upsert_folder(account, path, kind).unwrap();
    writer.commit().unwrap();
    id
}

/// Range un message comme une moisson : son blob, sa ligne, sa référence.
fn add(
    store: &Store,
    folder: FolderId,
    from: &str,
    to: &str,
    subject: &str,
    date: i64,
) -> MessageId {
    let raw =
        format!("From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\n\r\ncorps {subject} {date}\r\n");
    let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
    let writer = store.writer().unwrap();
    let (id, _) = writer
        .insert_message(&NewMessage {
            blob,
            rfc822_id: None,
            date,
            from_addr: from,
            from_name: None,
            subject,
            size: raw.len() as u64,
            has_attachments: false,
        })
        .unwrap();
    writer
        .insert_ref(id, folder, date, MessageFlags::empty())
        .unwrap();
    writer.commit().unwrap();
    id
}

/// Remplace le fichier du blob d'un message par des octets qui ne se décompressent pas.
fn spoil(store: &Store, id: MessageId) {
    let blob = store.message(id).unwrap().unwrap().blob;
    let path = store.root().join("blobs").join(blob.shard_path());
    std::fs::write(path, b"ceci n'est pas du zstd").unwrap();
}

/// Les messages qu'une recherche rend, triés.
fn found(store: &Store, query: &str) -> Vec<MessageId> {
    let mailbox = Mailbox::open(store.root()).unwrap();
    let mut ids: Vec<MessageId> = mailbox
        .search(query, 50)
        .unwrap()
        .into_iter()
        .map(|hit| hit.item.id)
        .collect();
    ids.sort();
    ids
}

// ------------------------------------------------------------------- blobs illisibles

#[test]
fn an_unreadable_blob_does_not_stop_the_messages_behind_it() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let spoiled = add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot", 1);
    let second = add(&store, inbox, "b@x.fr", "moi@x.fr", "banane", 2);
    let third = add(&store, inbox, "c@x.fr", "moi@x.fr", "cerise", 3);
    spoil(&store, spoiled);

    index::update(&store, &Progress::new()).unwrap();

    assert_eq!(found(&store, "banane"), [second]);
    assert_eq!(found(&store, "cerise"), [third]);
    // Il reste trouvable par ce que SQLite sait de lui, et l'index est complet.
    assert_eq!(found(&store, "abricot"), [spoiled]);
    let coverage = Mailbox::open(store.root())
        .unwrap()
        .index_coverage()
        .unwrap();
    assert!(coverage.unwrap().is_complete());

    // Et il n'est pas relu à chaque passe.
    assert_eq!(store.unindexed_total().unwrap(), 0);
}

#[test]
fn a_rebuild_goes_past_an_unreadable_blob() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let spoiled = add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot", 1);
    let second = add(&store, inbox, "b@x.fr", "moi@x.fr", "banane", 2);
    index::update(&store, &Progress::new()).unwrap();
    spoil(&store, spoiled);

    index::rebuild(&store, &Progress::new()).unwrap();
    assert_eq!(found(&store, "banane"), [second]);
}

#[test]
fn a_rebuild_that_fails_keeps_the_old_index() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let first = add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot", 1);
    index::update(&store, &Progress::new()).unwrap();
    assert_eq!(found(&store, "abricot"), [first]);

    // Une panne que l'indexation propage : la table que chaque message consulte a disparu.
    store
        .connection()
        .execute_batch("ALTER TABLE message_pdfs RENAME TO ailleurs")
        .unwrap();
    assert!(index::rebuild(&store, &Progress::new()).is_err());

    assert_eq!(
        found(&store, "abricot"),
        [first],
        "l'ancien index est perdu"
    );
    assert_eq!(store.unindexed_total().unwrap(), 0, "et ses drapeaux aussi");
}

#[test]
fn a_cancelled_rebuild_keeps_the_old_index() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let first = add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot", 1);
    index::update(&store, &Progress::new()).unwrap();

    let progress = Progress::new();
    progress.cancel();
    index::rebuild(&store, &progress).unwrap();
    assert_eq!(found(&store, "abricot"), [first]);
}

#[test]
fn a_rebuild_drops_the_documents_the_store_no_longer_has() {
    // Le contrôle de la reconstruction en une validation : repartir de zéro veut toujours dire
    // repartir de zéro.
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let first = add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot", 1);
    let second = add(&store, inbox, "b@x.fr", "moi@x.fr", "banane", 2);
    index::update(&store, &Progress::new()).unwrap();
    store
        .connection()
        .execute("DELETE FROM messages WHERE id = ?1", [first.0])
        .unwrap();

    index::rebuild(&store, &Progress::new()).unwrap();
    let mailbox = Mailbox::open(store.root()).unwrap();
    assert_eq!(mailbox.indexed_documents(), Some(1));
    assert_eq!(found(&store, "banane"), [second]);
}

// ------------------------------------------------------------- messages coûteux à analyser

/// Un en-tête qui coûte cher à analyser ne ralentit ni l'index, ni les fils, ni le carnet, ni la
/// lecture des pièces — et ce que ses autres en-têtes disent sert quand même.
#[test]
fn a_header_too_costly_to_parse_slows_no_pass_down() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let pieces: String = (0..60_000).map(|i| format!(" a{i}*1=b;\r\n")).collect();
    let costly = format!(
        "From: marie@x.fr\r\nCc: paul@x.fr\r\nIn-Reply-To: <parent@x.fr>\r\n\
         Content-Type: text/plain;\r\n{pieces} x=y\r\nSubject: devis\r\n\r\ncorps\r\n"
    );
    let parent = "From: luc@x.fr\r\nMessage-ID: <parent@x.fr>\r\nSubject: autre\r\n\r\nx\r\n";
    let mut ids = Vec::new();
    for (raw, id, subject) in [
        (parent, Some("parent@x.fr"), "autre"),
        (costly.as_str(), None, "devis"),
    ] {
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let writer = store.writer().unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: id,
                date: 1,
                from_addr: "marie@x.fr",
                from_name: None,
                subject,
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(id, inbox, 1, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        ids.push(id);
    }

    let quick = |what: &str, work: &dyn Fn()| {
        let started = mailbound::ThreadClock::start();
        work();
        assert!(
            started.elapsed().as_secs() < 5,
            "{what} : {:?}",
            started.elapsed()
        );
    };
    let progress = Progress::new();
    // Deux fois l'index : une reconstruction ne passe pas par la même boucle qu'une mise à jour.
    for _ in 0..2 {
        quick("index", &|| {
            index::rebuild(&store, &progress).unwrap();
        });
    }
    quick("fils", &|| {
        crate::thread::rebuild(&store, &progress).unwrap();
    });
    quick("carnet", &|| {
        crate::contacts::rebuild(&store, &progress).unwrap();
    });
    quick("pièces", &|| {
        let read = crate::query::attachments_bytes(costly.as_bytes(), &[0], 1_000);
        assert_eq!(read, [None]);
    });

    assert_eq!(found(&store, "devis"), [ids[1]]);
    assert_eq!(
        store.thread_of(ids[0]).unwrap(),
        store.thread_of(ids[1]).unwrap(),
        "la réponse n'a pas rejoint son fil"
    );
    assert_eq!(store.complete("paul", 5).unwrap().len(), 1);
}

// ------------------------------------------------------------------------- apostrophes

#[test]
fn a_word_between_two_apostrophes_is_still_searched() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let anna = add(&store, inbox, "a@x.fr", "moi@x.fr", "Anna", 1);
    index::update(&store, &Progress::new()).unwrap();

    assert_eq!(found(&store, "facture d'Anna pour l'eau"), [anna]);
    assert_eq!(found(&store, "l'achat d'Anna"), [anna]);
}

#[test]
fn a_quoted_phrase_stays_a_phrase() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let phrase = add(&store, inbox, "a@x.fr", "moi@x.fr", "devis toiture", 1);
    add(&store, inbox, "a@x.fr", "moi@x.fr", "toiture sans devis", 2);
    let water = add(&store, inbox, "a@x.fr", "moi@x.fr", "la facture d'eau", 3);
    add(&store, inbox, "a@x.fr", "moi@x.fr", "eau de facture", 4);
    index::update(&store, &Progress::new()).unwrap();

    assert_eq!(found(&store, "subject:'devis toiture'"), [phrase]);
    assert_eq!(found(&store, "subject:\"facture d'eau\""), [water]);
}

// ------------------------------------------------------------------------ parenthèses

/// La requête à analyser, pour l'enfant de [`hostile_nesting_is_refused_quickly`].
const NESTING: &str = "MAILCORE_TEST_IMBRICATION";

/// N'est un test que relancé par l'autre : un débordement de pile tue le processus.
#[test]
fn hostile_nesting_child() {
    let Ok(kind) = std::env::var(NESTING) else {
        return;
    };
    let query = match kind.as_str() {
        "quarante" => format!("{}a{}", "(".repeat(40), ")".repeat(40)),
        "ouvrantes" => "(".repeat(100_000),
        // Des fermantes citées ne referment rien : la profondeur est bien de quarante.
        "citees" => format!("{}a{}", "(\")\" ".repeat(40), ")".repeat(40)),
        "negations" => format!("{}a", "NOT ".repeat(249)),
        _ => "a ".repeat(60_000),
    };
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot", 1);
    index::update(&store, &Progress::new()).unwrap();
    let mailbox = Mailbox::open(store.root()).unwrap();
    let started = mailbound::ThreadClock::start();
    let answer = mailbox.search(&query, 10);
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    if kind != "negations" {
        assert!(matches!(answer, Err(crate::Error::Query(_))), "{answer:?}");
    }
}

#[test]
fn hostile_nesting_is_refused_quickly() {
    let mut failures = Vec::new();
    for kind in ["quarante", "ouvrantes", "citees", "negations", "longue"] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "index::tests::hostile_nesting_child"])
            .env(NESTING, kind)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        if !status.is_some_and(|status| status.success()) {
            failures.push((kind, status));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn ordinary_groups_are_still_understood() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let first = add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot vert", 1);
    let second = add(&store, inbox, "a@x.fr", "moi@x.fr", "banane verte", 2);
    index::update(&store, &Progress::new()).unwrap();

    assert_eq!(
        found(&store, "(abricot AND vert) OR (banane AND verte)"),
        [first, second]
    );
    // Beaucoup de groupes côte à côte ne sont pas des groupes imbriqués.
    let wide = vec!["(abricot)"; 30].join(" OR ");
    assert_eq!(found(&store, &wide), [first]);
}

// ----------------------------------------------------------------------------- folder:

fn relocate(store: &Store, id: MessageId, from: FolderId, to: FolderId, date: i64) {
    let writer = store.writer().unwrap();
    writer
        .insert_ref(id, to, date, MessageFlags::empty())
        .unwrap();
    writer.remove_ref(id, from).unwrap();
    writer.commit().unwrap();
}

#[test]
fn the_folder_filter_follows_a_moved_message() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let bills = folder(&store, "Factures", FolderKind::Other);
    let moved = add(&store, inbox, "a@x.fr", "moi@x.fr", "abricot", 1);
    let kept = add(&store, inbox, "a@x.fr", "moi@x.fr", "banane", 2);
    index::update(&store, &Progress::new()).unwrap();
    assert_eq!(found(&store, "folder:INBOX"), [moved, kept]);

    relocate(&store, moved, inbox, bills, 1);
    index::update(&store, &Progress::new()).unwrap();

    assert_eq!(found(&store, "folder:INBOX"), [kept]);
    assert_eq!(found(&store, "folder:Factures"), [moved]);
    assert_eq!(found(&store, "abricot AND folder:factures"), [moved]);
    assert_eq!(found(&store, "abricot -folder:INBOX"), [moved]);
}

#[test]
fn the_folder_filter_reads_names_as_the_index_did() {
    let (_dir, store) = store();
    let sent = folder(&store, "[Gmail]/Éléments envoyés", FolderKind::Sent);
    let nested = folder(&store, "Clients/Acme", FolderKind::Other);
    let a = add(&store, sent, "moi@x.fr", "a@x.fr", "abricot", 1);
    let b = add(&store, nested, "b@x.fr", "moi@x.fr", "banane", 2);
    index::update(&store, &Progress::new()).unwrap();

    assert_eq!(found(&store, "folder:\"éléments envoyés\""), [a]);
    assert_eq!(found(&store, "folder:envoyés"), [a]);
    assert_eq!(found(&store, "folder:Clients/Acme"), [b]);
    assert_eq!(found(&store, "folder:acme OR folder:gmail"), [a, b]);
    // Ni un morceau de mot, ni des mots dans le désordre, ni un dossier inconnu.
    assert!(found(&store, "folder:env").is_empty());
    assert!(found(&store, "folder:\"envoyés éléments\"").is_empty());
    assert!(found(&store, "folder:nulle-part").is_empty());
}

// -------------------------------------------------------------- historique d'un contact

fn history(store: &Store, address: &str, limit: usize) -> Vec<MessageId> {
    let mailbox = Mailbox::open(store.root()).unwrap();
    mailbox
        .contact_history(address, limit)
        .unwrap()
        .into_iter()
        .map(|hit| hit.item.id)
        .collect()
}

#[test]
fn a_contact_history_holds_only_that_contact() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let from_paul = add(&store, inbox, "paul@exemple.fr", "moi@x.fr", "un", 1);
    let from_jean = add(&store, inbox, "jean-paul@exemple.fr", "moi@x.fr", "deux", 2);
    let to_paul = add(
        &store,
        inbox,
        "moi@x.fr",
        "Paul <Paul@Exemple.fr>",
        "trois",
        3,
    );
    add(&store, inbox, "moi@x.fr", "m.paul@exemple.fr", "quatre", 4);
    add(
        &store,
        inbox,
        "paul@exemple.fr.autre.tld",
        "moi@x.fr",
        "cinq",
        5,
    );
    let brien = add(&store, inbox, "o'brien@exemple.fr", "moi@x.fr", "six", 6);
    index::update(&store, &Progress::new()).unwrap();

    assert_eq!(history(&store, "paul@exemple.fr", 20), [to_paul, from_paul]);
    assert_eq!(
        history(&store, " Paul@Exemple.FR ", 20),
        [to_paul, from_paul]
    );
    assert_eq!(history(&store, "jean-paul@exemple.fr", 20), [from_jean]);
    assert_eq!(history(&store, "o'brien@exemple.fr", 20), [brien]);
    assert!(history(&store, "brien@exemple.fr", 20).is_empty());
}

/// La vérification d'un paquet lit le disque, et rien d'autre : la boîte peut être fermée.
#[test]
fn a_contact_history_checks_its_candidates_without_the_mailbox() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let to_paul = add(&store, inbox, "moi@x.fr", "paul@exemple.fr", "un", 1);
    add(&store, inbox, "moi@x.fr", "m.paul@exemple.fr", "deux", 2);
    index::update(&store, &Progress::new()).unwrap();

    let mailbox = Mailbox::open(store.root()).unwrap();
    let mut search = mailbox.contact_search("paul@exemple.fr", 20).unwrap();
    assert!(search.load(&mailbox).unwrap());
    drop(mailbox);
    search.check();
    let found: Vec<MessageId> = search.finish().iter().map(|hit| hit.item.id).collect();
    assert_eq!(found, [to_paul]);
}

/// Un nom ou un domaine seul n'est pas une adresse : aucun en-tête n'est lu pour lui.
#[test]
fn what_is_not_an_address_has_no_history_and_reads_nothing() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    add(&store, inbox, "paul@exemple.fr", "moi@x.fr", "un", 1);
    index::update(&store, &Progress::new()).unwrap();
    let mailbox = Mailbox::open(store.root()).unwrap();
    for (asked, candidates) in [
        ("exemple.fr", false),
        ("paul", false),
        ("@exemple.fr", true),
    ] {
        let mut search = mailbox.contact_search(asked, 20).unwrap();
        assert_eq!(search.load(&mailbox).unwrap(), candidates, "{asked}");
        search.check();
        assert!(search.finish().is_empty(), "{asked}");
    }
}

/// Plusieurs paquets : aucun message perdu ni rendu deux fois à la couture, l'ordre gardé.
#[test]
fn a_contact_history_goes_through_several_batches() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let mut mine = Vec::new();
    for date in 0..450 {
        let to = if date % 3 == 0 {
            "paul@exemple.fr"
        } else {
            "m.paul@exemple.fr"
        };
        let id = add(&store, inbox, "moi@x.fr", to, "un", date);
        if date % 3 == 0 {
            mine.push(id);
        }
    }
    index::update(&store, &Progress::new()).unwrap();
    mine.reverse();
    assert_eq!(history(&store, "paul@exemple.fr", 500), mine);
    assert_eq!(history(&store, "paul@exemple.fr", 90), mine[..90]);
}

#[test]
fn a_contact_history_keeps_the_latest_exchanges() {
    let (_dir, store) = store();
    let inbox = folder(&store, "INBOX", FolderKind::Inbox);
    let mut mine = Vec::new();
    for date in 1..=30 {
        mine.push(add(
            &store,
            inbox,
            "paul@exemple.fr",
            "moi@x.fr",
            "un",
            date,
        ));
    }
    // Un homonyme plus récent et plus bavard, qui ne doit pas manger les places.
    for date in 100..=160 {
        add(
            &store,
            inbox,
            "jean-paul@exemple.fr",
            "moi@x.fr",
            "deux",
            date,
        );
    }
    index::update(&store, &Progress::new()).unwrap();
    mine.reverse();
    assert_eq!(history(&store, "paul@exemple.fr", 5), mine[..5]);
    assert!(history(&store, "paul@exemple.fr", 0).is_empty());
}
