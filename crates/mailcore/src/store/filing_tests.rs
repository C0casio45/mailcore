//! Les gestes d'une interface, contre un store jetable. Les scénarios avec un serveur sont dans
//! `crates/mailsync/tests/gestes.rs`.

use super::*;
use crate::model::{BlobHash, MessageFlags, RemoteCopy, SyncState};
use crate::store::moves::{CopiedAs, Witness};
use crate::store::write::NewMessage;

const NOW: i64 = 1_700_000_000;

/// Deux comptes. « a » : une boîte de réception, une corbeille, une archive, des lettres. « b » :
/// une boîte de réception et une corbeille, **pas d'archive**.
struct World {
    _dir: tempfile::TempDir,
    store: Store,
    a: AccountId,
    b: AccountId,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(root(&dir)).unwrap();
        let writer = store.writer().unwrap();
        let a = writer.upsert_account("imap", "a").unwrap();
        let b = writer.upsert_account("imap", "b").unwrap();
        writer.commit().unwrap();
        let world = Self {
            _dir: dir,
            store,
            a,
            b,
        };
        for (path, kind) in [
            ("INBOX", FolderKind::Inbox),
            ("Trash", FolderKind::Trash),
            ("Archives", FolderKind::Archive),
            ("Lettres", FolderKind::Other),
        ] {
            world.add_folder(a, path, kind);
        }
        for (path, kind) in [("INBOX", FolderKind::Inbox), ("Trash", FolderKind::Trash)] {
            world.add_folder(b, path, kind);
        }
        world
    }

    fn add_folder(&self, account: AccountId, path: &str, kind: FolderKind) -> FolderId {
        let writer = self.store.writer().unwrap();
        let id = writer.upsert_folder(account, path, kind).unwrap();
        writer
            .set_sync_state(
                id,
                &SyncState {
                    remote_name: path.as_bytes().to_vec(),
                    uidvalidity: Some(1_000 + u32::try_from(id.0).unwrap()),
                    synced_at: Some(NOW),
                    ..SyncState::default()
                },
            )
            .unwrap();
        writer.commit().unwrap();
        id
    }

    fn folder(&self, account: AccountId, path: &str) -> FolderId {
        self.store
            .folders()
            .unwrap()
            .into_iter()
            .find(|it| it.account == account && it.path == path)
            .unwrap()
            .id
    }

    /// Un message, à un UID dans chacun de ces dossiers. Le même sujet est le même message.
    fn message(&self, subject: &str, at: &[(FolderId, u32)]) -> MessageId {
        let writer = self.store.writer().unwrap();
        let (message, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(subject.as_bytes()),
                rfc822_id: None,
                date: NOW,
                from_addr: "a@b.c",
                from_name: None,
                subject,
                size: 10,
                has_attachments: false,
            })
            .unwrap();
        for &(folder, uid) in at {
            writer
                .insert_ref(message, folder, NOW, MessageFlags::empty())
                .unwrap();
            writer
                .record_copy(&RemoteCopy {
                    folder,
                    uid,
                    message,
                    flags: MessageFlags::empty(),
                    modseq: None,
                })
                .unwrap();
        }
        writer.commit().unwrap();
        message
    }

    fn file(&self, items: &[(MessageId, Origin)], to: &Target) -> Filed {
        self.store.file_messages(items, to, NOW, HOLD).unwrap()
    }

    fn listed(&self, folder: FolderId) -> Vec<MessageId> {
        let mut out: Vec<MessageId> = self
            .store
            .page(folder, None, 100)
            .unwrap()
            .into_iter()
            .map(|it| it.id)
            .collect();
        out.sort_by_key(|it| it.0);
        out
    }

    fn filtered(&self, message: MessageId) -> bool {
        self.store
            .connection()
            .query_row(
                "SELECT filtered FROM messages WHERE id = ?1",
                params![message.0],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Fait la poussée d'une ligne comme `mailsync` : prise, exécutée, terminée, copie connue.
    fn push(&self, folder: FolderId, now: i64, copied_uid: u32) -> usize {
        let rows = self.store.moves_in(folder, now).unwrap();
        let taken = self
            .store
            .claim_moves(&rows, MoveState::Moving, None, now)
            .unwrap();
        let mut copied = HashMap::new();
        for (rank, row) in taken.iter().enumerate() {
            let MoveTarget::Folder(target) = row.target else {
                panic!("une cible connue")
            };
            let validity = self.store.sync_state(target).unwrap().uidvalidity.unwrap();
            copied.insert(
                row.uid,
                CopiedAs {
                    uid: copied_uid + u32::try_from(rank).unwrap(),
                    uidvalidity: validity,
                },
            );
        }
        self.store.finish_moves(folder, &taken, &copied).unwrap()
    }
}

fn root(dir: &tempfile::TempDir) -> &camino::Utf8Path {
    camino::Utf8Path::from_path(dir.path()).unwrap()
}

fn codes(filed: &Filed) -> Vec<RefusalCode> {
    filed.refused.iter().map(|it| it.code).collect()
}

// --- la retenue -------------------------------------------------------------------------------

#[test]
fn a_held_row_leaves_the_list_and_is_invisible_to_the_push_until_its_hour() {
    let w = World::new();
    let inbox = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(inbox, 1)]);
    let filed = w.file(&[(m, Origin::Folder(inbox))], &Target::Role(Role::Archive));
    assert_eq!(filed.receipt.len(), 1, "{filed:?}");
    assert!(w.listed(inbox).is_empty(), "la ligne est encore listée");

    let row = w.store.all_moves().unwrap()[0].clone();
    assert_eq!(row.asked_at, NOW + HOLD);
    // Le SQL et `Move::held` disent la même chose, seconde par seconde — autour de l'heure, et
    // autour de la borne d'une horloge qui recule.
    for now in (NOW - 70..=NOW + 20).chain([i64::MIN / 2, 0, NOW + 10_000]) {
        let visible = !w.store.moves_in(inbox, now).unwrap().is_empty();
        assert_eq!(visible, !row.held(now), "désaccord à {}", now - NOW);
        assert_eq!(visible, w.store.has_moves(inbox, now).unwrap());
    }
    assert!(row.held(NOW) && row.held(NOW + HOLD - 1));
    assert!(!row.held(NOW + HOLD), "à l'heure dite, elle part");
    assert!(
        !row.held(NOW - 51),
        "une horloge qui a reculé ne la bloque pas"
    );
}

#[test]
fn a_row_asked_again_while_the_push_was_reading_is_not_taken() {
    // La poussée a lu la ligne échue ; l'utilisateur refait le geste vers la même cible, qui est de
    // nouveau annulable. Prise quand même, elle partirait pendant que « Annuler » est affiché.
    let w = World::new();
    let inbox = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(inbox, 1)]);
    let item = [(m, Origin::Folder(inbox))];
    let to = Target::Role(Role::Archive);
    w.file(&item, &to);
    let read = w.store.moves_in(inbox, NOW + HOLD).unwrap();
    assert_eq!(read.len(), 1);
    w.store.file_messages(&item, &to, NOW + HOLD, HOLD).unwrap();
    assert!(
        w.store
            .claim_moves(&read, MoveState::Moving, None, NOW + HOLD)
            .unwrap()
            .is_empty(),
        "une ligne de nouveau retenue est partie"
    );
    // Contrôle : lue telle qu'elle est, elle se prend.
    let read = w.store.moves_in(inbox, NOW + 2 * HOLD).unwrap();
    assert_eq!(
        w.store
            .claim_moves(&read, MoveState::Moving, None, NOW + 2 * HOLD)
            .unwrap()
            .len(),
        1
    );
}

// --- désigner ---------------------------------------------------------------------------------

#[test]
fn a_batch_across_accounts_moves_what_it_can_and_asks_for_the_account_without_archive() {
    let w = World::new();
    let (ia, ib) = (w.folder(w.a, "INBOX"), w.folder(w.b, "INBOX"));
    let one = w.message("un", &[(ia, 1)]);
    let two = w.message("deux", &[(ib, 1)]);
    let filed = w.file(
        &[(one, Origin::Folder(ia)), (two, Origin::Folder(ib))],
        &Target::Role(Role::Archive),
    );
    assert_eq!(filed.receipt.len(), 1);
    assert_eq!(
        filed.receipt[0].to,
        MoveTarget::Folder(w.folder(w.a, "Archives"))
    );
    assert_eq!(
        filed.undecided,
        [Undecided {
            account: w.b,
            role: Role::Archive,
            candidates: Vec::new(),
            messages: vec![two],
            reason: "Ce compte n'a pas de dossier d'archive : choisissez où ranger. Rien n'a été déplacé."
                .to_owned(),
        }]
    );
    assert_eq!(filed.accounts, [w.a]);
    assert_eq!(w.listed(ib), [two], "rien ne bouge sans dossier");

    // Et deux archives : on demande laquelle, on ne devine pas.
    let first = w.add_folder(w.b, "Archives", FolderKind::Archive);
    let second = w.add_folder(w.b, "Archive 2", FolderKind::Archive);
    let filed = w.file(&[(two, Origin::Folder(ib))], &Target::Role(Role::Archive));
    assert_eq!(filed.undecided[0].candidates, [first, second]);
    assert!(
        filed.undecided[0]
            .reason
            .contains("plusieurs dossiers d'archive")
    );
    assert!(filed.receipt.is_empty());
    assert_eq!(w.listed(ib), [two]);
}

#[test]
fn from_home_every_inbox_copy_goes_each_in_its_account() {
    let w = World::new();
    let (ia, ib) = (w.folder(w.a, "INBOX"), w.folder(w.b, "INBOX"));
    let m = w.message("un", &[(ia, 1), (ib, 4)]);
    let filed = w.file(&[(m, Origin::Inboxes)], &Target::Role(Role::Trash));
    assert_eq!(filed.receipt.len(), 2, "{filed:?}");
    assert_eq!(filed.accounts, [w.a, w.b]);
    assert!(w.listed(ia).is_empty() && w.listed(ib).is_empty());

    // Vers un dossier précis, l'exemplaire de l'autre compte reste, et c'est dit.
    let n = w.message("deux", &[(ia, 2), (ib, 5)]);
    let filed = w.file(
        &[(n, Origin::Inboxes)],
        &Target::Folder(w.folder(w.a, "Lettres")),
    );
    assert_eq!(filed.receipt.len(), 1);
    assert_eq!(
        filed.elsewhere,
        [Place {
            message: n,
            folder: ib
        }]
    );
    assert_eq!(w.listed(ib), [n]);
}

#[test]
fn from_a_search_the_inbox_first_then_the_only_folder_never_a_guess() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let letters = w.folder(w.a, "Lettres");
    let archives = w.folder(w.a, "Archives");
    let to = Target::Role(Role::Trash);

    let both = w.message("reçu et rangé", &[(ia, 1), (letters, 1)]);
    let filed = w.file(&[(both, Origin::Anywhere)], &to);
    assert_eq!(filed.receipt[0].place.folder, ia);
    assert_eq!(filed.receipt.len(), 1);

    let only = w.message("rangé", &[(letters, 2)]);
    let filed = w.file(&[(only, Origin::Anywhere)], &to);
    assert_eq!(filed.receipt[0].place.folder, letters);

    let twice = w.message("deux dossiers", &[(letters, 3), (archives, 3)]);
    assert_eq!(
        codes(&w.file(&[(twice, Origin::Anywhere)], &to)),
        [RefusalCode::Ambiguous]
    );
    assert_eq!(w.listed(archives), [twice]);
}

#[test]
fn a_gmail_message_is_not_ambiguous_because_of_all_mail_and_archiving_stays_refused() {
    let w = World::new();
    let all = w.add_folder(w.b, "[Gmail]/Tous les messages", FolderKind::Archive);
    let label = w.add_folder(w.b, "Projet", FolderKind::Other);
    let ib = w.folder(w.b, "INBOX");
    let m = w.message("un", &[(all, 1), (label, 1)]);
    let filed = w.file(&[(m, Origin::Anywhere)], &Target::Role(Role::Trash));
    assert_eq!(filed.receipt[0].place.folder, label);

    let n = w.message("deux", &[(all, 2), (ib, 2)]);
    for to in [Target::Role(Role::Archive), Target::Folder(all)] {
        let filed = w.file(&[(n, Origin::Folder(ib))], &to);
        assert_eq!(codes(&filed), [RefusalCode::GmailArchive]);
        assert!(filed.refused[0].reason.contains("Gmail"));
        assert!(filed.receipt.is_empty());
    }
    assert_eq!(w.listed(ib), [n], "le message est resté");
}

#[test]
fn every_refusal_says_why_in_plain_words_and_moves_nothing() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let trash = w.folder(w.a, "Trash");
    let imported = w.message("importé", &[]);
    let m = w.message("un", &[(ia, 1)]);
    let binned = w.message("jeté", &[(trash, 1)]);
    // La question posée avant le geste a la même réponse que lui.
    assert!(!w.store.has_server_copy(imported).unwrap());
    assert!(w.store.has_server_copy(m).unwrap());
    let cases = [
        (imported, Origin::Folder(ia), RefusalCode::LocalOnly),
        (imported, Origin::Anywhere, RefusalCode::LocalOnly),
        (m, Origin::Folder(trash), RefusalCode::NotHere),
        (m, Origin::Folder(FolderId(999)), RefusalCode::FolderGone),
        (binned, Origin::Folder(trash), RefusalCode::SameFolder),
        (binned, Origin::Inboxes, RefusalCode::NotHere),
    ];
    for (message, from, code) in cases {
        let filed = w.file(&[(message, from)], &Target::Role(Role::Trash));
        assert_eq!(codes(&filed), [code], "{from:?}");
        assert!(filed.receipt.is_empty());
    }
    let filed = w.file(
        &[(m, Origin::Folder(ia))],
        &Target::Folder(w.folder(w.b, "Trash")),
    );
    assert_eq!(codes(&filed), [RefusalCode::OtherAccount]);

    // Marqué supprimé par un autre client.
    let doomed = w.message("condamné", &[(ia, 2)]);
    w.store
        .connection()
        .execute(
            "UPDATE remote_uids SET flags = ?2 WHERE message_id = ?1",
            params![doomed.0, MessageFlags::DELETED.bits()],
        )
        .unwrap();
    let filed = w.file(&[(doomed, Origin::Folder(ia))], &Target::Role(Role::Trash));
    assert_eq!(codes(&filed), [RefusalCode::MarkedDeleted]);

    assert!(w.store.all_moves().unwrap().is_empty());
    for code in [
        RefusalCode::FolderGone,
        RefusalCode::LocalOnly,
        RefusalCode::NotHere,
        RefusalCode::OtherAccount,
        RefusalCode::Ambiguous,
        RefusalCode::SameFolder,
        RefusalCode::NeverSynced,
        RefusalCode::InProgress,
        RefusalCode::MarkedDeleted,
        RefusalCode::GmailArchive,
        RefusalCode::Server,
        RefusalCode::Other,
    ] {
        assert!(!code.sentence().contains("--"), "{code:?} nomme une option");
        assert!(code.sentence().ends_with('.'));
    }
}

#[test]
fn a_folder_to_create_goes_under_the_inbox_when_everything_is_there() {
    let w = World::new();
    let c = {
        let writer = w.store.writer().unwrap();
        let c = writer.upsert_account("imap", "c").unwrap();
        writer.commit().unwrap();
        c
    };
    let inbox = w.add_folder(c, "INBOX", FolderKind::Inbox);
    w.add_folder(c, "INBOX/Trash", FolderKind::Trash);
    let m = w.message("un", &[(inbox, 1)]);
    let filed = w.file(
        &[(m, Origin::Folder(inbox))],
        &Target::Create {
            account: c,
            path: "Archives".to_owned(),
        },
    );
    assert_eq!(
        filed.receipt[0].to,
        MoveTarget::Create("INBOX/Archives".to_owned())
    );
    // Ailleurs, le nom tapé est gardé.
    let ia = w.folder(w.a, "INBOX");
    let n = w.message("deux", &[(ia, 1)]);
    let filed = w.file(
        &[(n, Origin::Folder(ia))],
        &Target::Create {
            account: w.a,
            path: "Factures".to_owned(),
        },
    );
    assert_eq!(
        filed.receipt[0].to,
        MoveTarget::Create("Factures".to_owned())
    );
}

// --- les lots ---------------------------------------------------------------------------------

fn batch(w: &World, count: u32) -> Vec<(MessageId, Origin)> {
    let ia = w.folder(w.a, "INBOX");
    (1..=count)
        .map(|uid| {
            (
                w.message(&format!("lot {uid}"), &[(ia, uid)]),
                Origin::Folder(ia),
            )
        })
        .collect()
}

#[test]
fn more_than_a_thousand_messages_are_refused_whole_and_a_repeated_item_counts_once() {
    let w = World::new();
    let items = batch(&w, 3);
    let many: Vec<_> = items.iter().copied().cycle().take(FILE_LIMIT + 1).collect();
    let refused = w
        .store
        .file_messages(&many, &Target::Role(Role::Trash), NOW, HOLD);
    assert!(
        matches!(&refused, Err(Error::MoveRefused { reason }) if reason.contains("1000")),
        "{refused:?}"
    );
    assert!(w.store.all_moves().unwrap().is_empty(), "rien n'est écrit");

    let filed = w.file(&many[..FILE_LIMIT], &Target::Role(Role::Trash));
    assert_eq!(filed.receipt.len(), 3);
    assert!(filed.receipt.iter().all(|it| it.copies == 1));
}

/// Le coût par message ne dépend pas de la taille de la boîte : aucune lecture du dossier entier. Un
/// rapport entre deux lots dans la même boîte ne le verrait pas.
#[test]
fn planning_a_message_does_not_read_its_whole_folder() {
    let w = World::new();
    let mut statement = w
        .store
        .connection()
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            crate::store::moves::COPIES_IN_FOLDER
        ))
        .unwrap();
    let steps: Vec<String> = statement
        .query_map(params![1, 1], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let reads = steps.iter().find(|it| it.contains(" u ")).unwrap();
    assert!(
        reads.contains("message_id=?") && reads.contains("folder_id=?"),
        "{steps:?}"
    );
}

/// La borne en temps, dite comme un **rapport** : cette machine compile pendant les tests, un nombre
/// de millisecondes y mentirait. Le chiffre vient de `cargo xtask measure-gestures`.
#[test]
fn a_batch_costs_in_proportion_to_its_size() {
    let w = World::new();
    let items = batch(&w, 1_000);
    let cost = |count: usize| {
        let at = std::time::Instant::now();
        let filed = w.file(&items[..count], &Target::Role(Role::Archive));
        assert_eq!(filed.receipt.len(), count);
        let undone = w.store.undo_moves(&filed.receipt, NOW).unwrap();
        assert_eq!(undone.restored.len(), count);
        at.elapsed()
    };
    // Alternés, et le meilleur de huit : une pointe de charge ne tombe pas sur un seul des deux.
    let runs: Vec<_> = (0..8).map(|_| (cost(100), cost(1_000))).collect();
    let hundred = runs.iter().map(|it| it.0).min().unwrap();
    let thousand = runs.iter().map(|it| it.1).min().unwrap();
    assert!(
        thousand < hundred * 40,
        "mille messages coûtent {thousand:?}, cent {hundred:?} : le lot n'est plus linéaire"
    );
}

// --- annuler ----------------------------------------------------------------------------------

#[test]
fn undoing_during_the_hold_leaves_no_trace_and_replaying_it_is_harmless() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 1)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    assert!(!w.filtered(m));
    for _ in 0..2 {
        let undone = w.store.undo_moves(&filed.receipt, NOW + 3).unwrap();
        assert_eq!(undone.restored, [filed.receipt[0].place], "{undone:?}");
        assert!(undone.copy_may_exist.is_empty() && undone.accounts.is_empty());
        assert!(w.store.all_moves().unwrap().is_empty());
        assert_eq!(w.listed(ia), [m]);
    }
    assert!(
        w.filtered(m),
        "un filtre emporterait ce que l'utilisateur vient de garder"
    );
}

/// L'origine est en cours de remoisson : la réponse attend sa fin, et non une synchronisation de plus.
#[test]
fn undoing_while_the_origin_is_harvested_again_waits_for_that_harvest() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 1)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    let sql = |text: &str| w.store.connection().execute(text, params![ia.0]).unwrap();
    sql("UPDATE folders SET uidnext = NULL, synced_at = NULL WHERE id = ?1");
    sql("DELETE FROM moves WHERE folder_id = ?1");
    for _ in 0..2 {
        let undone = w.store.undo_moves(&filed.receipt, NOW + 3).unwrap();
        assert_eq!(undone.busy, [filed.receipt[0].place], "{undone:?}");
        assert_eq!(undone.remaking, [w.a]);
        assert!(undone.accounts.is_empty());
    }
    // Le contrôle : la remoisson finie, il n'y a plus rien à attendre.
    sql("UPDATE folders SET synced_at = 1 WHERE id = ?1");
    let undone = w.store.undo_moves(&filed.receipt, NOW + 3).unwrap();
    assert_eq!(undone.restored, [filed.receipt[0].place], "{undone:?}");
    assert!(undone.remaking.is_empty());
}

#[test]
fn undoing_after_the_push_asks_for_the_inverse_move_once() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let archives = w.folder(w.a, "Archives");
    let m = w.message("un", &[(ia, 1)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    assert_eq!(w.push(ia, NOW + HOLD, 50), 1);
    assert_eq!(w.listed(archives), [m]);

    for _ in 0..2 {
        let undone = w.store.undo_moves(&filed.receipt, NOW + 20).unwrap();
        assert_eq!(undone.returning, [filed.receipt[0].place], "{undone:?}");
        let rows = w.store.all_moves().unwrap();
        assert_eq!(rows.len(), 1, "le reçu rejoué a demandé deux retours");
        assert_eq!((rows[0].folder, rows[0].uid), (archives, 50));
        assert_eq!(rows[0].target, MoveTarget::Folder(ia));
        assert!(!rows[0].held(NOW + 20), "un retour n'est pas retenu");
    }
    assert!(w.filtered(m));
    // Le retour fait, le même reçu dit « restauré », et ne demande plus rien.
    assert_eq!(w.push(archives, NOW + 20, 9), 1);
    let undone = w.store.undo_moves(&filed.receipt, NOW + 30).unwrap();
    assert_eq!(undone.restored, [filed.receipt[0].place]);
    assert!(w.store.all_moves().unwrap().is_empty());
    assert_eq!(w.listed(ia), [m]);
    assert!(w.listed(archives).is_empty());
}

#[test]
fn a_copy_that_was_already_in_the_target_is_not_brought_back() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let archives = w.folder(w.a, "Archives");
    let m = w.message("un", &[(ia, 1), (archives, 7)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    w.push(ia, NOW + HOLD, 50);
    w.store.undo_moves(&filed.receipt, NOW + 20).unwrap();
    let uids: Vec<u32> = w
        .store
        .all_moves()
        .unwrap()
        .iter()
        .map(|it| it.uid)
        .collect();
    assert_eq!(uids, [50], "la copie qui était là avant doit rester");
}

#[test]
fn undoing_what_the_push_holds_waits_and_touches_nothing() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 1)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    let rows = w.store.moves_in(ia, NOW + HOLD).unwrap();
    for state in [MoveState::Moving, MoveState::Copying] {
        let rows = if state == MoveState::Moving {
            rows.clone()
        } else {
            w.store
                .connection()
                .execute("UPDATE moves SET state = 'pending'", [])
                .unwrap();
            w.store.moves_in(ia, NOW + HOLD).unwrap()
        };
        let witness = Witness {
            uidvalidity: 1,
            uidnext: 1,
        };
        let taken = w
            .store
            .claim_moves(&rows, state, Some(witness), NOW + HOLD)
            .unwrap();
        assert_eq!(taken.len(), 1);
        let undone = w.store.undo_moves(&filed.receipt, NOW + HOLD).unwrap();
        assert_eq!(undone.busy, [filed.receipt[0].place]);
        assert_eq!(w.store.all_moves().unwrap(), taken, "la ligne a changé");
    }
}

#[test]
fn a_finished_move_whose_copy_is_not_seen_yet_is_unseen_never_restored() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 1)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    let rows = w.store.moves_in(ia, NOW + HOLD).unwrap();
    let taken = w
        .store
        .claim_moves(&rows, MoveState::Moving, None, NOW + HOLD)
        .unwrap();
    w.store.finish_moves(ia, &taken, &HashMap::new()).unwrap();
    let undone = w.store.undo_moves(&filed.receipt, NOW + 20).unwrap();
    assert_eq!(undone.unseen, [filed.receipt[0].place], "{undone:?}");
    assert!(undone.restored.is_empty());
}

#[test]
fn a_newer_gesture_makes_the_old_receipt_harmless() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 1)]);
    let item = [(m, Origin::Folder(ia))];
    let old = w.file(&item, &Target::Role(Role::Archive));
    let new = w.file(&item, &Target::Role(Role::Trash));
    let undone = w.store.undo_moves(&old.receipt, NOW + 1).unwrap();
    assert_eq!(undone.superseded, [old.receipt[0].place]);
    assert_eq!(
        w.store.all_moves().unwrap().len(),
        1,
        "le second geste tient"
    );

    // Parti à la corbeille, puis de là ailleurs : le premier reçu n'y touche pas non plus.
    w.push(ia, NOW + HOLD, 50);
    let trash = w.folder(w.a, "Trash");
    w.file(
        &[(m, Origin::Folder(trash))],
        &Target::Folder(w.folder(w.a, "Lettres")),
    );
    let undone = w.store.undo_moves(&new.receipt, NOW + 20).unwrap();
    assert_eq!(undone.superseded, [new.receipt[0].place]);
}

#[test]
fn an_unfinished_copy_is_given_up_and_says_a_duplicate_may_remain() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 1)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    w.store
        .connection()
        .execute("UPDATE moves SET state = 'copied'", [])
        .unwrap();
    let undone = w.store.undo_moves(&filed.receipt, NOW + 20).unwrap();
    assert_eq!(undone.restored, [filed.receipt[0].place]);
    assert_eq!(undone.copy_may_exist, undone.restored);
    assert_eq!(w.listed(ia), [m]);
}

#[test]
fn a_refused_return_is_reported_with_its_reason_not_asked_again() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let archives = w.folder(w.a, "Archives");
    let m = w.message("un", &[(ia, 1)]);
    let filed = w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Archive));
    w.push(ia, NOW + HOLD, 50);
    w.store.undo_moves(&filed.receipt, NOW + 20).unwrap();
    let rows = w.store.moves_in(archives, NOW + 20).unwrap();
    w.store
        .refuse_moves(&rows, "quota plein", NOW + 21)
        .unwrap();
    let undone = w.store.undo_moves(&filed.receipt, NOW + 22).unwrap();
    assert_eq!(undone.refused[0].code, RefusalCode::Server);
    assert_eq!(undone.refused[0].reason, "quota plein");
    assert_eq!(
        w.store.all_moves().unwrap()[0].state,
        MoveState::Refused,
        "le retour refusé a été relancé tout seul"
    );
}

// --- les filtres ------------------------------------------------------------------------------

#[test]
fn a_gesture_wins_over_a_filter_and_a_held_message_is_not_an_arrival() {
    // « Un filtre ne remplace pas le geste » est l'affaire de l'écriture de `stage` (branche
    // `corr-store`) ; ici, les deux autres sens.
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 5)]);
    let filter = w
        .store
        .save_filter(
            None,
            &crate::store::filters::FilterSpec {
                account: w.a,
                name: "f".to_owned(),
                enabled: true,
                match_all: true,
                conditions: vec![crate::store::filters::Condition {
                    field: crate::store::filters::Field::From,
                    operator: crate::store::filters::Operator::Is,
                    value: "a@b.c".to_owned(),
                }],
                target: w.folder(w.a, "Lettres"),
            },
            NOW,
        )
        .unwrap();
    let messages = [m];
    w.store
        .request_moves(
            &MoveRequest {
                account: w.a,
                from: Some(ia),
                messages: &messages,
                to: Destination::Folder(w.folder(w.a, "Lettres")),
                filter: Some(filter.id),
            },
            NOW,
            false,
        )
        .unwrap();
    w.file(&[(m, Origin::Folder(ia))], &Target::Role(Role::Trash));
    let rows = w.store.all_moves().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].target,
        MoveTarget::Folder(w.folder(w.a, "Trash")),
        "le geste n'a pas remplacé la cible du filtre"
    );

    // Retenu, le message est encore dans la boîte chez le serveur : une passe de filtres ne le prend
    // pas pour une arrivée. Un autre, arrivé en même temps, est le témoin que la passe travaille.
    let other = w.message("arrivé", &[(ia, 6)]);
    w.store
        .connection()
        .execute("UPDATE messages SET filtered = 0", [])
        .unwrap();
    let candidates: Vec<MessageId> = w
        .store
        .filter_candidates(ia, 0, 100, 10, true)
        .unwrap()
        .iter()
        .map(|it| it.message)
        .collect();
    assert_eq!(
        candidates,
        [other],
        "une ligne retenue passe pour une arrivée"
    );
    assert_eq!(w.store.all_moves().unwrap(), rows);

    // Annulé avant de partir : le filtre ne le reprend pas.
    let place = Place {
        message: m,
        folder: ia,
    };
    let undone = w
        .store
        .undo_moves(
            &[Receipt {
                place,
                to: rows[0].target.clone(),
                copies: 1,
            }],
            NOW + 1,
        )
        .unwrap();
    assert_eq!(undone.restored, [place]);
    assert!(w.filtered(m));
}

/// Pendant qu'une autre connexion tient le verrou d'écriture, `gesture` attend son tour.
fn while_busy<T>(w: &World, gesture: impl FnOnce() -> Result<T>) -> T {
    let root = w.store.root().to_owned();
    let (held, wait) = std::sync::mpsc::channel();
    let other = std::thread::spawn(move || {
        let other = Store::open(&root).unwrap();
        other.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
        // Une vraie écriture : sans elle, une transaction différée passerait sans rien perdre.
        other
            .connection()
            .execute("UPDATE messages SET size = size + 1", [])
            .unwrap();
        held.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        other.connection().execute_batch("COMMIT").unwrap();
    });
    wait.recv().unwrap();
    let outcome = gesture();
    other.join().unwrap();
    outcome.unwrap()
}

#[test]
fn filing_and_undoing_wait_for_a_busy_writer() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let m = w.message("un", &[(ia, 1)]);
    let filed = while_busy(&w, || {
        w.store.file_messages(
            &[(m, Origin::Folder(ia))],
            &Target::Role(Role::Archive),
            NOW,
            HOLD,
        )
    });
    assert_eq!(filed.receipt.len(), 1);
    let undone = while_busy(&w, || w.store.undo_moves(&filed.receipt, NOW));
    assert_eq!(undone.restored.len(), 1);
}

// --- deux clients, et le reste ----------------------------------------------------------------

/// Deux connexions sur le même store, une qui range et annule, l'autre qui pousse. À la fin, chaque
/// message est à **un** endroit et un seul, et personne n'a échoué sur un verrou.
#[test]
fn two_clients_at_once_lose_and_duplicate_nothing() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let archives = w.folder(w.a, "Archives");
    let items = batch(&w, 40);
    let path = w.store.root().to_owned();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let gestures = scope.spawn(|| {
            let store = Store::open(&path).unwrap();
            start.wait();
            for item in &items {
                // Retenue nulle : la ligne est tout de suite à prendre, l'annulation fait la course.
                let filed = store
                    .file_messages(&[*item], &Target::Role(Role::Archive), NOW, 0)
                    .unwrap();
                store.undo_moves(&filed.receipt, NOW).unwrap();
            }
        });
        start.wait();
        let mut uid = 1_000;
        while !gestures.is_finished() {
            for source in [ia, archives] {
                let rows = w.store.moves_in(source, NOW).unwrap();
                let taken = w
                    .store
                    .claim_moves(&rows, MoveState::Moving, None, NOW)
                    .unwrap();
                let mut copied = HashMap::new();
                for row in &taken {
                    let MoveTarget::Folder(target) = row.target else {
                        unreachable!()
                    };
                    uid += 1;
                    copied.insert(
                        row.uid,
                        CopiedAs {
                            uid,
                            uidvalidity: w.store.sync_state(target).unwrap().uidvalidity.unwrap(),
                        },
                    );
                }
                // `Store::writer` ouvre encore une transaction différée : prise de vitesse par
                // l'autre client, elle échoue sans rien écrire, et la poussée recommence.
                let done = (0..1_000).any(|_| {
                    w.store.finish_moves(source, &taken, &copied).is_ok() || {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        false
                    }
                });
                assert!(done, "la poussée n'a jamais pu finir");
            }
        }
        gestures.join().unwrap();
    });
    for (message, _) in &items {
        let copies: i64 = w
            .store
            .connection()
            .query_row(
                "SELECT count(*) FROM remote_uids WHERE message_id = ?1",
                params![message.0],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(copies, 1, "un message perdu ou en double");
    }
}

#[test]
fn deadlines_attention_and_group_actions() {
    let w = World::new();
    let ia = w.folder(w.a, "INBOX");
    let items = batch(&w, 3);
    w.file(&items, &Target::Role(Role::Archive));
    assert_eq!(w.store.move_deadlines().unwrap(), [(w.a, NOW + HOLD)]);
    assert!(w.store.moves_needing_attention(NOW).unwrap().is_empty());
    // Pas parties depuis deux minutes : à montrer, avec de quoi les reconnaître.
    let late = w.store.moves_needing_attention(NOW + HOLD + LATE).unwrap();
    assert_eq!(late.len(), 3);
    assert_eq!(late[0].subject, "lot 1");

    let rows = w.store.moves_in(ia, NOW + HOLD).unwrap();
    w.store.refuse_moves(&rows[..2], "non", NOW).unwrap();
    assert_eq!(w.store.moves_needing_attention(NOW).unwrap().len(), 2);
    let ids: Vec<MoveId> = rows.iter().map(|it| it.id).collect();
    assert_eq!(
        w.store.retry_moves(&ids, NOW).unwrap(),
        [(ids[0], w.a), (ids[1], w.a)],
        "seules les refusées se relancent"
    );
    let cancelled = w.store.cancel_moves(&ids).unwrap();
    assert_eq!(cancelled.len(), 3);
    assert!(w.store.cancel_moves(&ids).unwrap().is_empty());
}
