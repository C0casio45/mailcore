//! Une panne du magasin ne dit pas où il est : ces phrases vont à tout client, et jusque dans
//! `last_error`. Le chemin porte souvent le nom de session.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;

use camino::Utf8PathBuf;
use mailcore::store::blobs::FsBlobStore;
use mailcore::{AccountId, AccountKind, Outgoing, Store};
use mailsmtp::compose::{Address, Attachment, Draft};
use mailsmtp::queue::{Transport, deliver_one, stage};

/// Lit le corps comme le vrai client, et rend la même erreur s'il ne se lit pas.
struct Reading;

impl Transport for Reading {
    fn deliver(
        &mut self,
        _: &Outgoing,
        body: &mut dyn Read,
        _: &mut dyn FnMut() -> mailsmtp::Result<()>,
    ) -> mailsmtp::Result<()> {
        let failure = std::io::copy(body, &mut std::io::sink()).unwrap_err();
        Err(mailsmtp::Error::Unsendable {
            reason: format!("le message rangé ne se relit pas : {failure}"),
        })
    }
}

fn world() -> (tempfile::TempDir, Utf8PathBuf, Store, AccountId) {
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
    let store = Store::open(&root).unwrap();
    let writer = store.writer().unwrap();
    let account = writer
        .upsert_account(AccountKind::Imap.as_str(), "compte")
        .unwrap();
    writer.commit().unwrap();
    (dir, root, store, account)
}

fn draft() -> Draft {
    Draft::new(
        Address::parse("marie@exemple.invalid", None).unwrap(),
        vec![Address::parse("jean@ailleurs.invalid", None).unwrap()],
        "Essai",
        "Bonjour.",
    )
}

/// Pas même le dernier morceau du chemin du store.
fn says_no_path(said: &str, root: &Utf8PathBuf) {
    let store = root.file_name().unwrap();
    assert!(!said.contains(store), "{said}");
}

#[test]
fn a_send_the_store_cannot_keep_does_not_say_where_the_store_is() {
    let (_dir, root, store, account) = world();
    std::fs::remove_dir_all(root.join("tmp")).unwrap();
    std::fs::write(root.join("tmp"), b"").unwrap();
    let refused = stage(&store, account, &draft(), 1_000, 10).unwrap_err();
    says_no_path(&refused.to_string(), &root);
    assert!(refused.to_string().contains("magasin"), "{refused}");
}

#[test]
fn a_piece_or_a_message_that_cannot_be_opened_does_not_say_where_it_is() {
    let (_dir, root, store, account) = world();
    let instead = |hash| {
        let path = FsBlobStore::open_reader(&root).path_of(hash);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
    };
    let piece = store.blobs().put(b"contenu").unwrap().hash;
    instead(piece);
    let mut with_piece = draft();
    with_piece.attachments.push(Attachment {
        filename: "a.bin".to_owned(),
        mime: "application/octet-stream".to_owned(),
        blob: piece,
        size: 7,
    });
    let refused = stage(&store, account, &with_piece, 1_000, 0).unwrap_err();
    says_no_path(&refused.to_string(), &root);

    let (id, _) = stage(&store, account, &draft(), 1_000, 0).unwrap();
    let line = store.outgoing(id).unwrap().unwrap();
    instead(line.blob);
    // Refusé à l'ouverture sous Windows, à la lecture ailleurs : la phrase est alors dans la ligne.
    let said = match deliver_one(&store, &mut Reading, &line, 2_000) {
        Err(refused) => refused.to_string(),
        Ok(_) => store.outgoing(id).unwrap().unwrap().last_error.unwrap(),
    };
    says_no_path(&said, &root);
}
