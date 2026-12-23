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
