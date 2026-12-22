//! Ranger et annuler ne laissent au journal que des nombres — `docs/PRIVACY.md` §8.
//!
//! Un seul test, et un abonné global : voir `deplacement_journal.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use mailcore::store::filing::{Origin, Target};
use mailcore::store::write::NewMessage;
use mailcore::{BlobHash, FolderKind, MessageFlags, RemoteCopy, Store, SyncState};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn filing_and_undoing_log_numbers_only() {
    let captured = Captured::default();
    let writer = captured.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("imap", "Compte-Secret").unwrap();
    let inbox = writer
        .upsert_folder(account, "INBOX", FolderKind::Inbox)
        .unwrap();
    writer
        .set_sync_state(
            inbox,
            &SyncState {
                remote_name: b"INBOX".to_vec(),
                uidvalidity: Some(7),
                ..SyncState::default()
            },
        )
        .unwrap();
    let (message, _) = writer
        .insert_message(&NewMessage {
            blob: BlobHash::of(b"un"),
            rfc822_id: None,
            date: 1,
            from_addr: "secret@exemple.invalid",
            from_name: Some("Nom-Secret"),
            subject: "Sujet-Secret",
            size: 2,
            has_attachments: false,
        })
        .unwrap();
    writer
        .insert_ref(message, inbox, 1, MessageFlags::empty())
        .unwrap();
    writer
        .record_copy(&RemoteCopy {
            folder: inbox,
            uid: 1,
            message,
            flags: MessageFlags::empty(),
            modseq: None,
        })
        .unwrap();
    writer.commit().unwrap();

    let filed = store
        .file_messages(
            &[(message, Origin::Inboxes)],
            &Target::Create {
                account,
                path: "Dossier-Secret".to_owned(),
            },
            1_000,
            10,
        )
        .unwrap();
    assert_eq!(filed.receipt.len(), 1);
    store.undo_moves(&filed.receipt, 1_001).unwrap();

    let journal = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        journal.contains("rangement mis en file") && journal.contains("rangement annulé"),
        "rien n'est capturé, le test ne prouve rien :\n{journal}"
    );
    assert!(
        !journal.to_lowercase().contains("secret"),
        "un nom est au journal :\n{journal}"
    );
}
