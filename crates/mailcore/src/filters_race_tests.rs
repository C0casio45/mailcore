//! Ce que l'utilisateur fait **entre** la lecture d'une passe et son écriture. Une passe lit les
//! en-têtes de chaque arrivée : ça peut durer des secondes, et son geste gagne.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::model::{FolderKind, MessageFlags, RemoteCopy, SyncState};
use crate::store::filing::{HOLD, Origin, Role, Target};
use crate::store::filters::Condition;
use crate::store::moves::MoveTarget;
use crate::store::write::NewMessage;

const NOW: i64 = 1_700_000_000;

/// Ce que devient le geste avant que la passe n'écrive.
#[derive(Clone, Copy, PartialEq)]
enum After {
    Held,
    Undone,
    Cancelled,
}

/// Un geste vers la corbeille passe entre la lecture et l'écriture d'une passe qui veut ranger les
/// deux arrivées dans « Lettres ». Rend la cible en file de chacune : celle du geste, le témoin.
fn a_gesture_during_the_pass(by_hand: bool, after: After) -> (Option<String>, Option<String>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("imap", "a").unwrap();
    let [inbox, trash, letters] = [
        ("INBOX", FolderKind::Inbox),
        ("Trash", FolderKind::Trash),
        ("Lettres", FolderKind::Other),
    ]
    .map(|(path, kind)| {
        let id = writer.upsert_folder(account, path, kind).unwrap();
        let state = SyncState {
            remote_name: path.as_bytes().to_vec(),
            uidvalidity: Some(1_000),
            ..SyncState::default()
        };
        writer.set_sync_state(id, &state).unwrap();
        id
    });
    let [touched, witness] = [1_u32, 2].map(|uid| {
        let subject = format!("arrivée {uid}");
        let (message, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(subject.as_bytes()),
                rfc822_id: None,
                date: NOW,
                from_addr: "a@b.c",
                from_name: None,
                subject: &subject,
                size: 10,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(message, inbox, NOW, MessageFlags::empty())
            .unwrap();
        writer
            .record_copy(&RemoteCopy {
                folder: inbox,
                uid,
                message,
                flags: MessageFlags::empty(),
                modseq: None,
            })
            .unwrap();
        message
    });
    writer.commit().unwrap();
    let filter = store
        .save_filter(
            None,
            &FilterSpec {
                account,
                name: "f".to_owned(),
                enabled: true,
                match_all: true,
                conditions: vec![Condition {
                    field: Field::From,
                    operator: Operator::Is,
                    value: "a@b.c".to_owned(),
                }],
                target: letters,
            },
            NOW,
        )
        .unwrap();

    let gesture = |message| {
        store
            .file_messages(
                &[(message, Origin::Folder(inbox))],
                &Target::Role(Role::Trash),
                NOW,
                HOLD,
            )
            .unwrap()
    };
    let undo = |filed: &crate::store::filing::Filed| {
        let undone = store.undo_moves(&filed.receipt, NOW + 1).unwrap();
        assert_eq!(undone.restored.len(), 1);
    };
    let interfere = || {
        let filed = gesture(touched);
        match after {
            After::Held => {}
            After::Undone => undo(&filed),
            After::Cancelled => {
                let row = store.all_moves().unwrap()[0].id;
                assert!(store.cancel_move(row).unwrap());
            }
        }
    };
    let taken = if by_hand {
        // Le filtre appliqué à la main vise aussi ce qui a été examiné, et ce qui a été gardé
        // **avant** : les deux messages ont déjà eu un geste annulé.
        for message in [touched, witness] {
            undo(&gesture(message));
        }
        let found = matching(&store, &filter, &crate::Progress::new())
            .unwrap()
            .unwrap();
        assert_eq!(found.messages, [touched, witness]);
        interfere();
        let applied = stage_matched(&store, &filter, &found, NOW + 2, false).unwrap();
        (applied.staged, applied.refused.len() as u64)
    } else {
        let read = read_arrivals(&store, std::slice::from_ref(&filter), inbox, 0, 2).unwrap();
        assert_eq!(read.wanted[&filter.id], [touched, witness]);
        interfere();
        let outcomes = stage_arrivals(&store, &[filter], inbox, &read, NOW + 2).unwrap();
        (outcomes[0].moved, outcomes[0].refused)
    };
    assert_eq!(taken, (1, 0));

    let rows = store.all_moves().unwrap();
    let target = |message| {
        let row = rows.iter().find(|it| it.message == message)?;
        Some(if row.target == MoveTarget::Folder(trash) {
            format!("corbeille, retenue {}", row.held(NOW + 2))
        } else {
            assert_eq!(row.target, MoveTarget::Folder(letters));
            "lettres".to_owned()
        })
    };
    (target(touched), target(witness))
}

fn wins(by_hand: bool) {
    assert_eq!(
        a_gesture_during_the_pass(by_hand, After::Held),
        (
            Some("corbeille, retenue true".to_owned()),
            Some("lettres".to_owned())
        )
    );
}

fn keeps(by_hand: bool) {
    for after in [After::Undone, After::Cancelled] {
        assert_eq!(
            a_gesture_during_the_pass(by_hand, after),
            (None, Some("lettres".to_owned()))
        );
    }
}

#[test]
fn a_gesture_made_during_the_pass_wins() {
    wins(false);
}

#[test]
fn a_gesture_undone_during_the_pass_keeps_the_message_in_the_inbox() {
    keeps(false);
}

#[test]
fn a_gesture_made_while_a_filter_is_applied_by_hand_wins() {
    wins(true);
}

#[test]
fn a_gesture_undone_while_a_filter_is_applied_by_hand_keeps_the_message_in_the_inbox() {
    keeps(true);
}
