//! Le déplacement côté serveur, **contre `mailfake` et un store jetable**.
//!
//! `docs/design-deplacement.md`, « Plan de tests ». Chaque test lit le **journal du faux serveur**
//! (`Server::commands`) et l'**état de ses boîtes** (`Server::mailbox`) : les règles portent sur ce
//! qui n'est pas envoyé — jamais `EXPUNGE`, jamais `CLOSE`, jamais un second `COPY` —, et un état
//! final correct ne le prouve pas. Et chaque test passe par [`no_mailbox_purge`], dont le contrôle
//! inverse est [`the_purge_checker_sees_a_plain_expunge_that_would_take_another_clients_message`].
//!
//! Les stores sont des répertoires temporaires : jamais `measurements/`, jamais la production.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;

use mailcore::store::moves::{Destination, MovePlan, MoveRequest, MoveState};
use mailcore::{AccountId, FolderId, MessageFlags, MessageId, Store};
use mailfake::{Config, Fault, Mailbox, Message, Server};
use mailsync::client::Client;

// --- le monde ---------------------------------------------------------------------------------

/// Un store neuf, avec un compte IMAP et rien d'autre : la découverte crée les dossiers.
fn empty_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(root(&dir)).unwrap();
    {
        let writer = store.writer().unwrap();
        writer
            .upsert_imap_account(
                "Perso",
                &mailcore::Server {
                    host: "imap.exemple.fr".to_owned(),
                    port: 993,
                    username: "marie@exemple.fr".to_owned(),
                    auth: mailcore::AuthKind::Password,
                    security: mailcore::Security::Tls,
                },
            )
            .unwrap();
        writer.commit().unwrap();
    }
    (dir, store)
}

fn root(dir: &tempfile::TempDir) -> &camino::Utf8Path {
    camino::Utf8Path::from_path(dir.path()).unwrap()
}

/// Un client connecté et authentifié.
fn connect(server: &Server) -> Client<TcpStream> {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    let mut client = Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    client
}

fn account(store: &Store) -> AccountId {
    store.full_accounts().unwrap()[0].id
}

/// Un passage de synchronisation du compte, tel que `mail sync` le fait. Rendu en `Result` : une
/// coupure provoquée doit pouvoir se lire.
fn sync(server: &Server, store: &Store) -> mailsync::Result<mailsync::AccountReport> {
    let mut client = connect(server);
    mailsync::sync_account_over(
        &mut client,
        store,
        account(store),
        &mailcore::Progress::new(),
    )
}

/// Trois boîtes : la réception, une corbeille déclarée, des archives.
fn boxes(config: Config) -> Config {
    config.with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![
                Message::simple(1, "facture"),
                Message::simple(2, "devis"),
                Message::simple(3, "relance"),
            ],
        ),
        Mailbox::new("Corbeille", 2_000, Vec::new()).with_attribute("\\Trash"),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ])
}

/// Un serveur qui annonce `MOVE` (et `UIDPLUS`, comme les vrais).
fn move_server() -> Config {
    boxes(Config::with_inbox().with_move())
}

/// Un serveur qui annonce `UIDPLUS` et pas `MOVE` : le repli.
fn copy_server() -> Config {
    boxes(Config::with_inbox())
}

/// Le serveur démarré, le store synchronisé une première fois.
fn world(config: Config) -> (Server, tempfile::TempDir, Store) {
    let server = Server::start(config).unwrap();
    let (dir, store) = empty_store();
    sync(&server, &store).unwrap();
    (server, dir, store)
}

fn folder(store: &Store, path: &str) -> FolderId {
    store
        .folders()
        .unwrap()
        .into_iter()
        .find(|it| it.path == path)
        .unwrap_or_else(|| panic!("le dossier {path} doit exister dans le store"))
        .id
}

/// Ce que la liste montre d'un dossier, par sujet.
fn listed(store: &Store, folder: FolderId) -> Vec<String> {
    let mut out: Vec<String> = store
        .page(folder, None, 100)
        .unwrap()
        .into_iter()
        .map(|it| it.subject)
        .collect();
    out.sort();
    out
}

/// Le message d'un sujet, par l'index du store — même masqué de la liste.
fn message(store: &Store, subject: &str) -> MessageId {
    for candidate in 1..=64 {
        let id = MessageId(candidate);
        if let Some(item) = store.message(id).unwrap()
            && item.subject == subject
        {
            return id;
        }
    }
    panic!("« {subject} » doit être dans le store")
}

/// Le geste, tel que `mail move` le fait.
fn gesture(store: &Store, from: &str, subjects: &[&str], to: Destination) -> MovePlan {
    let messages: Vec<MessageId> = subjects.iter().map(|it| message(store, it)).collect();
    store
        .request_moves(
            &MoveRequest {
                account: account(store),
                from: Some(folder(store, from)),
                messages: &messages,
                to,
                filter: None,
            },
            1_000,
            false,
        )
        .unwrap()
}

/// Les sujets d'une boîte **chez le serveur**, triés.
fn on_server(server: &Server, name: &str) -> Vec<String> {
    let mut out: Vec<String> = server
        .mailbox(name)
        .unwrap_or_else(|| panic!("la boîte {name} doit exister chez le serveur"))
        .messages
        .iter()
        .map(|it| subject_of(&it.body))
        .collect();
    out.sort();
    out
}

fn subject_of(body: &[u8]) -> String {
    String::from_utf8_lossy(body)
        .lines()
        .find_map(|line| line.strip_prefix("Subject: ").map(str::to_owned))
        .unwrap_or_default()
}

/// Les commandes du journal dont le nom commence ainsi.
fn sent(server: &Server, prefix: &str) -> Vec<String> {
    server
        .commands()
        .into_iter()
        .filter(|it| it.starts_with(prefix))
        .collect()
}

/// Les purges **de boîte** au journal : `EXPUNGE` nu ou `CLOSE`, sur le nom de commande. Un
/// `UID EXPUNGE` commence par `UID` et n'en est pas une.
fn mailbox_purges(commands: &[String]) -> Vec<String> {
    commands
        .iter()
        .filter(|it| {
            let word = it.split_whitespace().next().unwrap_or("");
            word.eq_ignore_ascii_case("EXPUNGE") || word.eq_ignore_ascii_case("CLOSE")
        })
        .cloned()
        .collect()
}

/// **La règle qui décide de tout** : aucune purge de boîte, jamais. Appelé par chaque test.
fn no_mailbox_purge(server: &Server) {
    let purges = mailbox_purges(&server.commands());
    assert!(
        purges.is_empty(),
        "une purge de boîte a été envoyée — elle emporterait les messages qu'un autre client a \
         marqués supprimés : {purges:?}"
    );
}

/// Les commandes qui écrivent chez le serveur, ou en demandent le droit.
fn writes(server: &Server) -> Vec<String> {
    server
        .commands()
        .into_iter()
        .filter(|it| {
            [
                "SELECT",
                "UID MOVE",
                "UID COPY",
                "UID STORE",
                "UID EXPUNGE",
                "CREATE",
            ]
            .iter()
            .any(|prefix| it.starts_with(prefix))
        })
        .collect()
}

// --- 1, 2 : les deux chemins ------------------------------------------------------------------

#[test]
fn a_move_server_moves_in_one_command_and_the_target_copy_is_known_without_download() {
    let (server, _dir, store) = world(move_server());
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));

    let plan = gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    assert_eq!(plan.staged.len(), 1, "{plan:?}");
    // Le message quitte la source au geste, et n'entre dans la cible qu'une fois fait.
    assert_eq!(listed(&store, inbox), ["facture", "relance"]);
    assert!(listed(&store, archives).is_empty());

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moved, 1);
    assert_eq!(sent(&server, "UID MOVE"), [r#"UID MOVE 2 "Archives""#]);
    assert!(sent(&server, "UID COPY").is_empty());
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    // La cible est enregistrée par `COPYUID` : sa moisson, dans le même passage, n'a rien
    // retéléchargé.
    assert_eq!(report.fetched, 0, "la copie déplacée a été retéléchargée");
    assert_eq!(listed(&store, archives), ["devis"]);
    assert_eq!(listed(&store, inbox), ["facture", "relance"]);
    assert!(
        store.all_moves().unwrap().is_empty(),
        "la ligne réussie est restée"
    );
    no_mailbox_purge(&server);
}

#[test]
fn a_server_with_uidplus_alone_copies_marks_and_expunges_only_our_uid() {
    let (server, _dir, store) = world(copy_server());
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moved, 1);
    let order: Vec<String> = server
        .commands()
        .into_iter()
        .filter(|it| {
            ["STATUS", "UID COPY", "UID STORE", "UID EXPUNGE"]
                .iter()
                .any(|prefix| it.starts_with(prefix))
        })
        .collect();
    assert_eq!(
        order,
        [
            r#"STATUS "Archives" (UIDNEXT UIDVALIDITY)"#,
            r#"UID COPY 2 "Archives""#,
            r"UID STORE 2 +FLAGS.SILENT (\Deleted)",
            "UID EXPUNGE 2",
        ],
        "le témoin, la copie, la marque et la purge de **nos** UID, dans cet ordre"
    );
    assert!(sent(&server, "UID MOVE").is_empty());
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(
        report.fetched, 0,
        "COPYUID n'a pas évité le retéléchargement"
    );
    assert_eq!(listed(&store, archives), ["devis"]);
    no_mailbox_purge(&server);
}

#[test]
fn the_trash_is_the_folder_the_server_declares() {
    let (server, _dir, store) = world(move_server());
    gesture(&store, "INBOX", &["facture", "relance"], Destination::Trash);

    sync(&server, &store).unwrap();

    assert_eq!(on_server(&server, "Corbeille"), ["facture", "relance"]);
    assert_eq!(on_server(&server, "INBOX"), ["devis"]);
    assert_eq!(
        listed(&store, folder(&store, "Corbeille")),
        ["facture", "relance"]
    );
    no_mailbox_purge(&server);
}

// --- 3, 11 ter : ni l'un ni l'autre -----------------------------------------------------------

#[test]
fn a_server_without_move_or_uidplus_is_refused_before_any_write_and_the_message_comes_back() {
    let (server, _dir, store) = world(boxes(Config::with_inbox().without_uidplus()));
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    // Le second geste demande un dossier à créer : refusé, il ne doit pas l'avoir créé.
    gesture(
        &store,
        "INBOX",
        &["facture"],
        Destination::Create("Nouveau".to_owned()),
    );
    let before = server.commands().len();

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moves_refused, 2);
    let after: Vec<String> = server.commands()[before..].to_vec();
    let written: Vec<&String> = after
        .iter()
        .filter(|it| {
            ["SELECT", "UID", "CREATE"]
                .iter()
                .any(|prefix| it.starts_with(prefix))
                && !it.starts_with("UID FETCH")
        })
        .collect();
    assert!(written.is_empty(), "une écriture est partie : {written:?}");
    let rows = store.all_moves().unwrap();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row.state, MoveState::Refused);
        let reason = row.last_error.as_deref().unwrap();
        assert!(reason.contains("ni MOVE ni UIDPLUS"), "{reason}");
        assert!(reason.contains("Rien n'a été touché"), "{reason}");
    }
    // Refusé, le message réapparaît dans la source.
    assert_eq!(listed(&store, inbox), ["devis", "facture", "relance"]);
    assert_eq!(on_server(&server, "INBOX"), ["devis", "facture", "relance"]);
    assert!(server.mailbox("Nouveau").is_none());
    no_mailbox_purge(&server);
}

// --- 4 : la renumérotation --------------------------------------------------------------------

#[test]
fn a_renumbered_source_sends_nothing_and_the_intent_follows_its_message() {
    let facture = Message::simple(1, "facture");
    let devis = Message::simple(2, "devis");
    let (_dir, store) = empty_store();
    {
        let first = Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
            Mailbox::new("INBOX", 1_000, vec![facture.clone(), devis.clone()]),
            Mailbox::new("Archives", 3_000, Vec::new()),
        ]))
        .unwrap();
        sync(&first, &store).unwrap();
    }
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    assert_eq!(store.all_moves().unwrap()[0].uid, 2);

    // Le serveur renumérote : la facture porte maintenant l'UID 2, celui de la ligne.
    let server = Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            4_242,
            vec![Message { uid: 1, ..devis }, Message { uid: 2, ..facture }],
        ),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ]))
    .unwrap();

    sync(&server, &store).unwrap();

    assert!(
        sent(&server, "UID MOVE").is_empty() && sent(&server, "UID COPY").is_empty(),
        "un déplacement est parti sous une autre validité : {:?}",
        server.commands()
    );
    // La moisson a vu la renumérotation, et reposé la ligne sur le **même** message.
    let rows = store.all_moves().unwrap();
    assert_eq!(rows.len(), 1, "le geste a été perdu");
    assert_eq!((rows[0].uid, rows[0].uidvalidity), (1, 4_242));
    assert_eq!(rows[0].message, message(&store, "devis"));

    sync(&server, &store).unwrap();

    assert_eq!(sent(&server, "UID MOVE"), [r#"UID MOVE 1 "Archives""#]);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(
        on_server(&server, "INBOX"),
        ["facture"],
        "le message qui a hérité de l'ancien UID a été touché"
    );
    no_mailbox_purge(&server);
}

// --- 5, 16 : une copie dont la réponse s'est perdue -------------------------------------------

#[test]
fn a_copy_whose_reply_was_lost_is_found_by_content_and_never_copied_twice() {
    let config = copy_server().with_fault(Fault::CutAfterExecuting {
        command: "UID COPY".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    // La copie est faite chez le serveur, la réponse perdue : le passage s'arrête.
    assert!(sync(&server, &store).is_err(), "la coupure n'a pas été vue");
    let row = &store.all_moves().unwrap()[0];
    assert_eq!(row.state, MoveState::Copying, "{row:?}");
    assert!(
        row.witness.is_some(),
        "le témoin n'a pas été écrit avant la copie"
    );
    assert_eq!(on_server(&server, "Archives"), ["devis"]);

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moved, 1);
    assert_eq!(
        sent(&server, "UID COPY").len(),
        1,
        "un second COPY est parti : {:?}",
        server.commands()
    );
    assert_eq!(
        on_server(&server, "Archives"),
        ["devis"],
        "deux copies dans la cible"
    );
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    // La vérification lit sans marquer lu (16).
    assert!(
        server
            .commands()
            .iter()
            .any(|it| it.starts_with("UID FETCH") && it.contains("BODY.PEEK[]")),
        "la reprise n'a pas lu le contenu de la cible"
    );
    assert!(
        !server
            .commands()
            .iter()
            .any(|it| it.starts_with("UID FETCH")
                && it.contains("BODY[]")
                && it.contains("Archives")),
    );
    let copy = &server.mailbox("Archives").unwrap().messages[0];
    assert!(
        !copy.flags.iter().any(|it| it == "\\Seen"),
        "la vérification a marqué lue la copie : {:?}",
        copy.flags
    );
    assert!(store.all_moves().unwrap().is_empty());
    assert_eq!(listed(&store, archives), ["devis"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_copy_that_did_not_happen_before_the_cut_is_made_once() {
    // Le cas inverse : la coupure tombe **avant** que la copie ne parte. La recherche ne trouve
    // rien, et le `COPY` est fait — une fois.
    let config = copy_server().with_fault(Fault::CutAfterExecuting {
        command: "STATUS".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    // Le premier `STATUS` de ce passage-ci est le témoin (le `LIST-STATUS` est un `LIST`).
    assert!(sync(&server, &store).is_err());
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Pending);
    sync(&server, &store).unwrap();

    assert_eq!(sent(&server, "UID COPY").len(), 1);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    no_mailbox_purge(&server);
}

// --- 6, 11 bis : la purge ---------------------------------------------------------------------

#[test]
fn a_cut_after_the_deleted_flag_resumes_at_the_purge_even_after_a_restart() {
    let config = copy_server().with_fault(Fault::CutAfterExecuting {
        command: "UID STORE".to_owned(),
    });
    let server = Server::start(config).unwrap();
    let (dir, store) = empty_store();
    sync(&server, &store).unwrap();
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    assert!(sync(&server, &store).is_err());
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);
    // Le store est fermé, puis rouvert : l'intention est dans la base, pas dans un processus.
    drop(store);
    let store = Store::open(root(&dir)).unwrap();
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Copied);
    assert!(row.copied.is_some(), "COPYUID n'a pas été retenu");

    sync(&server, &store).unwrap();

    assert_eq!(sent(&server, "UID COPY").len(), 1, "la reprise a recopié");
    assert_eq!(sent(&server, "UID EXPUNGE"), ["UID EXPUNGE 2"]);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    assert!(store.all_moves().unwrap().is_empty());
    no_mailbox_purge(&server);
}

#[test]
fn a_refused_purge_leaves_the_row_copied_and_nothing_can_send_it_back_to_copy() {
    let config = copy_server().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moves_waiting, 1);
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(
        row.state,
        MoveState::Copied,
        "un refus après la copie est devenu un refus"
    );
    // La phrase dit ce qui a été refusé : la purge, pas le déplacement — la copie est faite.
    let reason = row.last_error.clone().unwrap();
    assert!(
        reason.contains("retirer le message du dossier source")
            && reason.contains("copie est faite"),
        "{reason}"
    );
    assert!(
        !store.retry_move(row.id, 2_000).unwrap(),
        "--retry a repris une ligne copiée"
    );
    assert!(
        !store.cancel_move(row.id).unwrap(),
        "--cancel a retiré une ligne copiée"
    );
    // Le message reste masqué dans la source — sa copie y est marquée `\Deleted`, et la cible
    // l'a — et la cible le montre.
    assert_eq!(listed(&store, inbox), ["facture", "relance"]);
    assert_eq!(listed(&store, archives), ["devis"]);

    sync(&server, &store).unwrap();
    assert_eq!(sent(&server, "UID COPY").len(), 1, "un passage a recopié");
    assert_eq!(
        sent(&server, "UID EXPUNGE").len(),
        2,
        "la purge n'a pas été retentée"
    );
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_pending_intent_survives_closing_the_store() {
    let server = Server::start(move_server()).unwrap();
    let (dir, store) = empty_store();
    sync(&server, &store).unwrap();
    gesture(&store, "INBOX", &["devis"], Destination::Trash);
    drop(store);

    let store = Store::open(root(&dir)).unwrap();
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Pending);
    sync(&server, &store).unwrap();

    assert_eq!(on_server(&server, "Corbeille"), ["devis"]);
    no_mailbox_purge(&server);
}

// --- 7 : un MOVE dont la réponse s'est perdue -------------------------------------------------

#[test]
fn a_move_whose_reply_was_lost_is_not_sent_twice() {
    let config = move_server().with_fault(Fault::CutAfterExecuting {
        command: "UID MOVE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    assert!(sync(&server, &store).is_err());
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Moving);

    sync(&server, &store).unwrap();

    assert_eq!(
        sent(&server, "UID MOVE").len(),
        1,
        "un second MOVE est parti"
    );
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    // Sans `COPYUID`, la moisson de la cible a trouvé la copie comme une arrivée.
    assert_eq!(listed(&store, archives), ["devis"]);
    assert_eq!(listed(&store, inbox), ["facture", "relance"]);
    assert!(store.all_moves().unwrap().is_empty());
    no_mailbox_purge(&server);
}

// --- 8, 9 : la purge d'un autre client --------------------------------------------------------

/// Une réception où un autre client — Thunderbird, en parallèle — a marqué un message supprimé
/// sans encore purger.
fn with_anothers_deleted(config: Config) -> Config {
    let mut theirs = Message::simple(4, "le sien");
    theirs.flags.push("\\Deleted".to_owned());
    config.with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![
                Message::simple(1, "facture"),
                Message::simple(2, "devis"),
                theirs,
            ],
        ),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ])
}

#[test]
fn the_purge_checker_sees_a_plain_expunge_that_would_take_another_clients_message() {
    // **Le contrôle inverse de `no_mailbox_purge`.** Sans lui, l'utilitaire pourrait ne rien voir
    // et tous les tests passer : un `EXPUNGE` envoyé à la main doit y apparaître, **et** emporter
    // le message de l'autre client — preuve que le faux serveur purge vraiment, donc que le test
    // de survie ci-dessous peut tomber.
    let server = Server::start(with_anothers_deleted(Config::with_inbox())).unwrap();
    let mut client = connect(&server);
    client.select(b"INBOX").unwrap();
    client.command("EXPUNGE").unwrap();

    assert_eq!(mailbox_purges(&server.commands()), ["EXPUNGE"]);
    assert_eq!(on_server(&server, "INBOX"), ["devis", "facture"]);
    // Et `UID EXPUNGE` n'en est pas une.
    assert!(mailbox_purges(&["UID EXPUNGE 2".to_owned()]).is_empty());
    assert_eq!(mailbox_purges(&["CLOSE".to_owned()]), ["CLOSE"]);
}

#[test]
fn a_message_deleted_by_another_client_survives_both_paths() {
    for config in [Config::with_inbox(), Config::with_inbox().with_move()] {
        let (server, _dir, store) = world(with_anothers_deleted(config));
        let archives = folder(&store, "Archives");
        gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

        sync(&server, &store).unwrap();

        assert_eq!(on_server(&server, "Archives"), ["devis"]);
        assert_eq!(
            on_server(&server, "INBOX"),
            ["facture", "le sien"],
            "le message qu'un autre client a marqué supprimé a été purgé"
        );
        no_mailbox_purge(&server);
    }
}

// --- 12, 13 : deux pousseurs, et LIST-STATUS --------------------------------------------------

#[test]
fn a_second_pusher_skips_while_the_lock_is_held_and_the_folder_is_still_harvested() {
    let (server, _dir, store) = world(copy_server());
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    let examined_before = sent(&server, r#"EXAMINE "INBOX""#).len();

    // Un autre pousseur — la coquille, `mail move` — tient le verrou.
    let held = store.lock_moves().unwrap().expect("le verrou est libre");
    let report = sync(&server, &store).unwrap();

    assert!(writes(&server).is_empty(), "{:?}", writes(&server));
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Pending);
    assert_eq!(report.moved, 0);
    // 13 : un dossier avec une ligne en attente n'est jamais sauté par `LIST-STATUS`.
    assert_eq!(
        sent(&server, r#"EXAMINE "INBOX""#).len(),
        examined_before + 1,
        "le dossier a été sauté malgré la ligne en attente"
    );

    drop(held);
    sync(&server, &store).unwrap();
    assert_eq!(sent(&server, "UID COPY").len(), 1);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    no_mailbox_purge(&server);
}

// --- 14 : le drapeau voyage -------------------------------------------------------------------

#[test]
fn a_pending_seen_travels_with_the_moved_message() {
    for config in [move_server(), copy_server()] {
        let (server, _dir, store) = world(config);
        let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
        let devis = message(&store, "devis");
        assert_eq!(store.mark_seen(devis, inbox, 1_000).unwrap(), 1);
        gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

        sync(&server, &store).unwrap();

        let copy = &server.mailbox("Archives").unwrap().messages[0];
        assert!(
            copy.flags.iter().any(|it| it == "\\Seen"),
            "la marque de lecture est restée en route : {:?}",
            copy.flags
        );
        let shown = store.page(archives, None, 10).unwrap();
        assert!(shown[0].flags.contains(MessageFlags::SEEN));
        no_mailbox_purge(&server);
    }
}

// --- 15 : la cible --------------------------------------------------------------------------

#[test]
fn a_create_target_is_created_once_and_tolerated_when_it_already_exists() {
    // Deux sources vers le même dossier à créer : la première le crée, la seconde le reprend du
    // passage. Ce test acceptait deux `CREATE` — le second toléré grâce à `[ALREADYEXISTS]` —,
    // donc un refus chez un serveur qui ne dit pas le code : voir
    // `two_sources_to_the_same_folder_to_create_send_one_create`. La tolérance de
    // `[ALREADYEXISTS]` est vérifiée par
    // `a_folder_created_by_another_client_meanwhile_is_used_whatever_the_refusal_says`.
    let config = Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "facture")]),
        Mailbox::new("Archives", 3_000, vec![Message::simple(1, "devis")]),
    ]);
    let (server, _dir, store) = world(config);
    let target = Destination::Create("Classement/2026".to_owned());
    gesture(&store, "INBOX", &["facture"], target.clone());
    gesture(&store, "Archives", &["devis"], target);

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moved, 2);
    assert_eq!(sent(&server, "CREATE").len(), 1);
    assert_eq!(on_server(&server, "Classement/2026"), ["devis", "facture"]);
    // Le dossier créé a été découvert dans le même passage : le message est quelque part.
    assert_eq!(
        listed(&store, folder(&store, "Classement/2026")),
        ["devis", "facture"]
    );
    no_mailbox_purge(&server);
}

/// **L'ordre d'un passage, écrit à la fusion du 2026-12-10** : les déplacements, la seconde
/// découverte qu'un dossier créé demande, le dépôt dans « Envoyés », puis la moisson. Les deux
/// pré-passages viennent de deux branches, et aucun de leurs tests ne les fait tourner ensemble :
/// celui-ci a une ligne de chaque dans **le même** passage. Le dépôt doit trouver « Envoyés » dans
/// la liste refaite par la seconde découverte, et la moisson doit voir à la fois la cible créée et
/// la copie déposée.
#[test]
fn a_move_that_creates_a_folder_and_a_copy_to_file_are_both_done_in_one_pass() {
    let config = Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "facture")]),
        Mailbox::new("Sent", 2_000, Vec::new()).with_attribute("\\Sent"),
    ]);
    let (server, _dir, store) = world(config);
    gesture(
        &store,
        "INBOX",
        &["facture"],
        Destination::Create("Classement".to_owned()),
    );
    let rfc822 = b"From: Marie <marie@exemple.fr>\r\nTo: jean@ailleurs.fr\r\nSubject: parti\r\n\
                   Date: Thu, 10 Dec 2026 15:00:00 +0000\r\nMessage-ID: <fusion.1@exemple.fr>\r\n\
                   MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBonjour.\r\n";
    let blob = store.blobs().put(rfc822).unwrap().hash;
    let line = store
        .enqueue(
            account(&store),
            blob,
            "marie@exemple.fr",
            &["jean@ailleurs.fr".to_owned()],
            rfc822.len() as u64,
            1_000,
            None,
        )
        .unwrap();
    store
        .commit_outgoing(line, mailcore::SendState::Sent)
        .unwrap();

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moved, 1);
    assert_eq!(report.filed.appended, 1);
    assert_eq!(on_server(&server, "Classement"), ["facture"]);
    assert_eq!(on_server(&server, "Sent"), ["parti"]);
    assert!(on_server(&server, "INBOX").is_empty());
    // La même moisson a vu les deux : la cible créée et la copie déposée.
    assert_eq!(listed(&store, folder(&store, "Classement")), ["facture"]);
    assert_eq!(listed(&store, folder(&store, "Sent")), ["parti"]);
    assert!(listed(&store, folder(&store, "INBOX")).is_empty());
    // Les déplacements d'abord, le dépôt ensuite, sur la même session.
    let commands = server.commands();
    let at = |prefix: &str| {
        commands
            .iter()
            .position(|it| it.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix} absent du journal : {commands:?}"))
    };
    assert!(at("UID MOVE") < at("APPEND"), "{commands:?}");
    no_mailbox_purge(&server);
}

#[test]
fn a_created_folder_takes_the_server_delimiter_and_an_encoded_name() {
    let mut inbox = Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "facture")]);
    inbox.delimiter = b'.';
    let config = Config::with_inbox().with_move().with_mailboxes(vec![inbox]);
    let (server, _dir, store) = world(config);
    gesture(
        &store,
        "INBOX",
        &["facture"],
        Destination::Create("Classement/été".to_owned()),
    );

    sync(&server, &store).unwrap();

    assert_eq!(
        sent(&server, "CREATE"),
        [r#"CREATE "Classement.&AOk-t&AOk-""#]
    );
    assert_eq!(on_server(&server, "Classement.&AOk-t&AOk-"), ["facture"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_target_the_server_no_longer_lists_is_refused_and_names_create() {
    let (server, _dir, store) = world(move_server());
    // Un dossier que le store connaît et que le serveur n'annonce plus.
    let ghost = {
        let writer = store.writer().unwrap();
        let ghost = writer
            .upsert_folder(account(&store), "Fantôme", mailcore::FolderKind::Other)
            .unwrap();
        writer.set_remote_name(ghost, b"Fant&APQ-me").unwrap();
        writer.commit().unwrap();
        ghost
    };
    let plan = gesture(&store, "INBOX", &["devis"], Destination::Folder(ghost));
    assert_eq!(plan.staged.len(), 1, "{plan:?}");

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moves_refused, 1);
    assert!(sent(&server, "UID MOVE").is_empty());
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Refused);
    assert_eq!(
        row.last_error.as_deref(),
        Some(mailsync::moves::TARGET_GONE)
    );
    assert_eq!(
        listed(&store, folder(&store, "INBOX")),
        ["devis", "facture", "relance"]
    );
    no_mailbox_purge(&server);
}

// --- 17 : Gmail -------------------------------------------------------------------------------

#[test]
fn gmail_refuses_leaving_all_mail_except_for_the_trash_and_a_view_as_target() {
    let config = Config::with_inbox()
        .with_move()
        .as_gmail()
        .with_mailboxes(vec![
            Mailbox::new(
                "INBOX",
                1_000,
                vec![Message::simple(1, "facture"), Message::simple(2, "devis")],
            ),
            Mailbox::new(
                "[Gmail]/Tous les messages",
                5_000,
                vec![
                    Message::simple(1, "facture"),
                    Message::simple(2, "devis"),
                    Message::simple(3, "relance"),
                ],
            )
            .with_attribute("\\All"),
            Mailbox::new("[Gmail]/Corbeille", 6_000, Vec::new()).with_attribute("\\Trash"),
            Mailbox::new("[Gmail]/Suivis", 6_500, Vec::new()).with_attribute("\\Flagged"),
            Mailbox::new("Travail", 7_000, Vec::new()),
        ]);
    let (server, _dir, store) = world(config);
    let travail = folder(&store, "Travail");
    let flagged = folder(&store, "[Gmail]/Suivis");
    gesture(
        &store,
        "[Gmail]/Tous les messages",
        &["relance"],
        Destination::Folder(travail),
    );
    gesture(
        &store,
        "[Gmail]/Tous les messages",
        &["devis"],
        Destination::Trash,
    );
    gesture(&store, "INBOX", &["facture"], Destination::Folder(flagged));

    sync(&server, &store).unwrap();

    let rows = store.all_moves().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        assert_eq!(row.state, MoveState::Refused);
        assert!(row.last_error.as_deref().unwrap().contains("Gmail"));
    }
    assert_eq!(on_server(&server, "[Gmail]/Corbeille"), ["devis"]);
    assert!(on_server(&server, "Travail").is_empty());
    assert!(on_server(&server, "[Gmail]/Suivis").is_empty());
    assert_eq!(sent(&server, "UID MOVE").len(), 1);
    no_mailbox_purge(&server);
}

#[test]
fn a_move_refused_after_it_happened_is_finished_not_brought_back() {
    // La RFC 6851 §3.3 : un `MOVE` est atomique par message, pas par lot — chaque message est
    // déplacé ou intact, **même sous un `NO`**. Le cas extrême : tout a bougé, le serveur dit non.
    let config = move_server().with_fault(Fault::RefusesAfterExecuting {
        command: "UID MOVE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    let report = sync(&server, &store).unwrap();

    assert_eq!(
        on_server(&server, "Archives"),
        ["devis"],
        "la panne n'a pas joué"
    );
    assert_eq!(
        (report.moved, report.moves_refused),
        (1, 0),
        "un message parti a été lu comme refusé : {:?}",
        store.all_moves().unwrap()
    );
    assert!(store.all_moves().unwrap().is_empty());
    assert_eq!(sent(&server, "UID MOVE").len(), 1);
    assert_eq!(listed(&store, inbox), ["facture", "relance"]);
    assert_eq!(listed(&store, archives), ["devis"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_refused_read_during_recovery_leaves_the_row_copying_and_the_account_still_syncs() {
    // La copie est faite, la réponse perdue : la ligne reste `copying`, et rien ne l'annule.
    let config = copy_server().with_fault(Fault::CutAfterExecuting {
        command: "UID COPY".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    assert!(sync(&server, &store).is_err(), "la coupure n'a pas été vue");
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copying);

    // Le même contenu, servi par un serveur qui refuse désormais d'ouvrir une boîte en lecture :
    // la recherche de la copie perdue ne peut pas se faire.
    let snapshot = |server: &Server| -> Vec<Mailbox> {
        ["INBOX", "Corbeille", "Archives"]
            .iter()
            .map(|name| server.mailbox(name).unwrap())
            .collect()
    };
    let refusing = Server::start(
        Config::with_inbox()
            .with_mailboxes(snapshot(&server))
            .with_fault(Fault::RefusesCommand {
                command: "EXAMINE".to_owned(),
            }),
    )
    .unwrap();

    let report = sync(&refusing, &store).expect("un refus de lecture a arrêté tout le compte");

    assert_eq!(report.moves_waiting, 1);
    let row = &store.all_moves().unwrap()[0];
    assert_eq!(row.state, MoveState::Copying, "{row:?}");
    assert!(
        row.last_error.as_deref().unwrap().contains("refusé"),
        "{row:?}"
    );
    assert!(
        sent(&refusing, "UID COPY").is_empty(),
        "une copie est repartie sans que la première ait été cherchée"
    );
    assert_eq!(on_server(&refusing, "Archives"), ["devis"]);
    no_mailbox_purge(&refusing);

    // Le serveur se remet : la reprise trouve la copie et termine, sans second `COPY`.
    let healed = Server::start(Config::with_inbox().with_mailboxes(snapshot(&refusing))).unwrap();
    let report = sync(&healed, &store).unwrap();
    assert_eq!(report.moved, 1);
    assert!(sent(&healed, "UID COPY").is_empty());
    assert_eq!(on_server(&healed, "Archives"), ["devis"]);
    assert_eq!(on_server(&healed, "INBOX"), ["facture", "relance"]);
    assert!(store.all_moves().unwrap().is_empty());
    no_mailbox_purge(&healed);
}

#[test]
fn gmail_without_move_never_falls_back_to_copy_and_purge() {
    let (server, _dir, store) = world(boxes(Config::with_inbox().as_gmail()));
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    let before = server.commands().len();

    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moves_refused, 1);
    let after: Vec<String> = server.commands()[before..].to_vec();
    let written: Vec<&String> = after
        .iter()
        .filter(|it| {
            [
                "SELECT",
                "UID COPY",
                "UID MOVE",
                "UID STORE",
                "UID EXPUNGE",
                "CREATE",
            ]
            .iter()
            .any(|prefix| it.starts_with(prefix))
        })
        .collect();
    assert!(written.is_empty(), "une écriture est partie : {written:?}");
    let row = &store.all_moves().unwrap()[0];
    assert_eq!(row.state, MoveState::Refused);
    let reason = row.last_error.as_deref().unwrap();
    assert!(reason.contains("Gmail n'annonce pas MOVE"), "{reason}");
    assert_eq!(listed(&store, inbox), ["devis", "facture", "relance"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_target_the_server_does_not_have_answers_trycreate_and_the_phrase_names_create() {
    // Le `LIST` du passage annonce la cible, le serveur ne l'a plus : un autre client l'a
    // supprimée entre le `LIST` et le `MOVE`. `mailfake` ne sait pas retirer une boîte entre deux
    // commandes ; le `LIST` est donc complété à la main d'une boîte fantôme.
    let (server, _dir, store) = world(move_server());
    let account = account(&store);
    let mut client = connect(&server);
    let mut folders = mailsync::discover(&mut client, &store, account).unwrap();
    let ghost = {
        let writer = store.writer().unwrap();
        let id = writer
            .upsert_folder(account, "Fantome", mailcore::FolderKind::Other)
            .unwrap();
        writer
            .set_sync_state(
                id,
                &mailcore::SyncState {
                    remote_name: b"Fantome".to_vec(),
                    uidvalidity: Some(9_000),
                    ..mailcore::SyncState::default()
                },
            )
            .unwrap();
        writer.commit().unwrap();
        id
    };
    folders.push(mailsync::Discovered {
        folder: ghost,
        remote_name: b"Fantome".to_vec(),
        path: "Fantome".to_owned(),
        kind: mailcore::FolderKind::Other,
        delimiter: Some(b'/'),
        attributes: Vec::new(),
    });
    gesture(&store, "INBOX", &["devis"], Destination::Folder(ghost));

    let report = mailsync::push_account(&mut client, &store, account, &folders).unwrap();

    assert_eq!(
        sent(&server, "UID MOVE").len(),
        1,
        "la cible n'a pas été tentée"
    );
    assert_eq!(report.refused, 1, "{report:?}");
    let row = &store.all_moves().unwrap()[0];
    assert_eq!(row.state, MoveState::Refused);
    let reason = row.last_error.as_deref().unwrap();
    assert!(
        [mailsync::moves::NO_TARGET, mailsync::moves::TARGET_GONE].contains(&reason),
        "{reason}"
    );
    assert!(sent(&server, "CREATE").is_empty());
    assert_eq!(on_server(&server, "INBOX"), ["devis", "facture", "relance"]);
    no_mailbox_purge(&server);
}

// --- La revue du 2026-12-04 -------------------------------------------------------------------
//
// Chaque test ci-dessous reproduit un défaut trouvé en relecture, **avant** sa correction : il
// tombait sur la branche telle qu'elle était. Ce qu'ils ont en commun est un `OK` ou un état local
// cru sur parole là où le serveur pouvait être interrogé.

/// L'état des boîtes nommées chez le serveur, pour en servir une version modifiée par un autre.
fn snapshot(server: &Server, names: &[&str]) -> Vec<Mailbox> {
    names
        .iter()
        .map(|name| server.mailbox(name).unwrap())
        .collect()
}

/// Les drapeaux d'un message d'une boîte, chez le serveur.
fn flags_on_server(server: &Server, name: &str, subject: &str) -> Vec<String> {
    server
        .mailbox(name)
        .unwrap()
        .messages
        .iter()
        .find(|it| subject_of(&it.body) == subject)
        .unwrap_or_else(|| panic!("« {subject} » doit être dans {name} chez le serveur"))
        .flags
        .clone()
}

/// Les chemins des dossiers du store, triés.
fn store_paths(store: &Store) -> Vec<String> {
    let mut out: Vec<String> = store
        .folders()
        .unwrap()
        .into_iter()
        .map(|it| it.path)
        .collect();
    out.sort();
    out
}

#[test]
fn a_copied_row_whose_target_copy_vanished_is_copied_again_never_purged_blind() {
    // La purge est refusée : la ligne reste `copied`, la source porte **notre** `\Deleted`.
    let config = copy_server().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    sync(&server, &store).unwrap();
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);

    // L'utilisateur voit le message deux fois dans Thunderbird et supprime définitivement celui
    // de la cible ; le serveur cesse ensuite de refuser la purge.
    let mut boxes = snapshot(&server, &["INBOX", "Corbeille", "Archives"]);
    boxes[2].messages.clear();
    let healed = Server::start(Config::with_inbox().with_mailboxes(boxes)).unwrap();

    let report = sync(&healed, &store).unwrap();

    assert_eq!(
        on_server(&healed, "Archives"),
        ["devis"],
        "la source a été purgée sans copie dans la cible : {:?}",
        healed.commands()
    );
    assert_eq!(on_server(&healed, "INBOX"), ["facture", "relance"]);
    assert_eq!(report.moved, 1);
    assert_eq!(sent(&healed, "UID COPY").len(), 1);
    // Notre marque a été retirée **avant** la seconde copie : sinon la copie l'emportait, et la
    // première purge de la cible, par n'importe quel client, la perdait.
    assert!(
        sent(&healed, "UID STORE 2 -FLAGS.SILENT").len() == 1,
        "{:?}",
        healed.commands()
    );
    assert!(
        !flags_on_server(&healed, "Archives", "devis")
            .iter()
            .any(|it| it == "\\Deleted"),
        "la seconde copie porte \\Deleted"
    );
    assert!(store.all_moves().unwrap().is_empty());
    assert_eq!(listed(&store, archives), ["devis"]);
    no_mailbox_purge(&healed);
}

#[test]
fn a_vanished_copy_whose_source_mark_cannot_be_removed_is_held_never_purged() {
    // Écrit avec la correction, sur la remarque d'une relecture : la branche qui garde la ligne
    // quand le serveur refuse de retirer notre marque n'était couverte par aucun test.
    let config = copy_server().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    sync(&server, &store).unwrap();
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);

    // La copie disparaît de la cible ; le serveur refuse désormais tout `UID STORE`.
    let mut boxes = snapshot(&server, &["INBOX", "Corbeille", "Archives"]);
    boxes[2].messages.clear();
    let healed = Server::start(Config::with_inbox().with_mailboxes(boxes).with_fault(
        Fault::RefusesCommand {
            command: "UID STORE".to_owned(),
        },
    ))
    .unwrap();

    let report = sync(&healed, &store).unwrap();

    assert!(
        sent(&healed, "UID EXPUNGE").is_empty() && sent(&healed, "UID STORE 2 +FLAGS").is_empty(),
        "une purge est partie alors que la copie a disparu : {:?}",
        healed.commands()
    );
    assert!(sent(&healed, "UID COPY").is_empty());
    assert_eq!(report.moves_waiting, 1);
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Copied, "{row:?}");
    assert!(row.last_error.unwrap().contains("marque"));
    assert!(on_server(&healed, "INBOX").contains(&"devis".to_owned()));
    no_mailbox_purge(&healed);
}

#[test]
fn a_target_copy_marked_deleted_is_not_a_copy_and_is_made_again() {
    // Écrit avec la correction, sur la remarque d'une relecture : Thunderbird en mode « marquer
    // comme supprimé » pose `\Deleted` sur le double de la cible sans purger. Compté comme une
    // copie, il faisait purger la source ; la purge suivante de Thunderbird emportait le reste.
    let config = copy_server().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    sync(&server, &store).unwrap();
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);

    let mut boxes = snapshot(&server, &["INBOX", "Corbeille", "Archives"]);
    boxes[2].messages[0].flags.push("\\Deleted".to_owned());
    let healed = Server::start(Config::with_inbox().with_mailboxes(boxes)).unwrap();

    sync(&healed, &store).unwrap();

    let kept: Vec<Vec<String>> = healed
        .mailbox("Archives")
        .unwrap()
        .messages
        .iter()
        .filter(|it| subject_of(&it.body) == "devis")
        .map(|it| it.flags.clone())
        .collect();
    assert!(
        kept.iter()
            .any(|flags| !flags.iter().any(|it| it == "\\Deleted")),
        "la source a été purgée sur la foi d'une copie marquée supprimée : {kept:?}"
    );
    assert_eq!(sent(&healed, "UID STORE 2 -FLAGS").len(), 1);
    assert_eq!(on_server(&healed, "INBOX"), ["facture", "relance"]);
    assert!(store.all_moves().unwrap().is_empty());
    no_mailbox_purge(&healed);
}

#[test]
fn a_copied_row_whose_target_folder_vanished_comes_back_to_the_source_unmarked() {
    let config = copy_server().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    sync(&server, &store).unwrap();
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);

    // Le dossier cible a été supprimé par un autre client, copie comprise.
    let healed = Server::start(
        Config::with_inbox().with_mailboxes(snapshot(&server, &["INBOX", "Corbeille"])),
    )
    .unwrap();

    sync(&healed, &store).unwrap();

    assert_eq!(
        on_server(&healed, "INBOX"),
        ["devis", "facture", "relance"],
        "le message a été purgé alors que sa seule copie avait disparu"
    );
    assert!(
        !flags_on_server(&healed, "INBOX", "devis")
            .iter()
            .any(|it| it == "\\Deleted"),
        "notre marque est restée sur la source : la prochaine purge de Thunderbird la perdrait"
    );
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Refused, "{row:?}");
    assert!(sent(&healed, "UID EXPUNGE").is_empty());
    assert!(listed(&store, inbox).contains(&"devis".to_owned()));
    no_mailbox_purge(&healed);
}

#[test]
fn a_source_the_server_opens_read_only_is_refused_before_any_copy() {
    let config = Config::with_inbox().with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![Message::simple(1, "facture"), Message::simple(2, "devis")],
        )
        .read_only(),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ]);
    let (server, _dir, store) = world(config);
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    let report = sync(&server, &store).unwrap();

    assert!(
        sent(&server, "UID COPY").is_empty() && sent(&server, "UID STORE").is_empty(),
        "une écriture est partie d'une source en lecture seule : {:?}",
        server.commands()
    );
    assert_eq!(report.moves_refused, 1);
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Refused);
    let reason = row.last_error.unwrap();
    assert!(reason.contains("lecture seule"), "{reason}");
    assert!(reason.contains("Rien n'a été touché"), "{reason}");
    assert_eq!(listed(&store, inbox), ["devis", "facture"]);
    assert!(on_server(&server, "Archives").is_empty());
    no_mailbox_purge(&server);
}

#[test]
fn an_ok_that_did_not_remove_the_source_copy_is_not_taken_for_done() {
    for (config, command, state) in [
        (move_server(), "UID MOVE", MoveState::Moving),
        (copy_server(), "UID EXPUNGE", MoveState::Copied),
    ] {
        let config = config.with_fault(Fault::AnswersOkWithoutExecuting {
            command: command.to_owned(),
        });
        let (server, _dir, store) = world(config);
        let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
        gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

        let report = sync(&server, &store).unwrap();

        assert!(on_server(&server, "INBOX").contains(&"devis".to_owned()));
        assert_eq!(report.moved, 0, "{command} : un OK sans effet a été cru");
        let rows = store.all_moves().unwrap();
        assert_eq!(rows.len(), 1, "{command} : la ligne a été oubliée");
        assert_eq!(rows[0].state, state, "{command}");
        assert!(rows[0].last_error.is_some(), "{command}");

        // Le passage suivant termine — le serveur, lui, a encore la copie.
        sync(&server, &store).unwrap();
        assert_eq!(
            on_server(&server, "INBOX"),
            ["facture", "relance"],
            "{command}"
        );
        assert_eq!(on_server(&server, "Archives"), ["devis"], "{command}");
        assert!(store.all_moves().unwrap().is_empty(), "{command}");
        assert_eq!(listed(&store, inbox), ["facture", "relance"], "{command}");
        assert_eq!(listed(&store, archives), ["devis"], "{command}");
        no_mailbox_purge(&server);
    }
}

#[test]
fn a_message_another_client_marked_deleted_is_refused_not_carried_with_its_mark() {
    for config in [copy_server(), move_server()] {
        let (server, _dir, store) = world(config);
        let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
        // Thunderbird marque le message supprimé **après** la dernière moisson : le store ne le
        // sait pas, le serveur si.
        {
            let mut other = connect(&server);
            other.select(b"INBOX").unwrap();
            other
                .command(r"UID STORE 2 +FLAGS.SILENT (\Deleted)")
                .unwrap();
        }
        let plan = gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
        assert_eq!(
            plan.staged.len(),
            1,
            "précondition : le geste ne le sait pas"
        );

        let report = sync(&server, &store).unwrap();

        assert!(
            on_server(&server, "Archives").is_empty(),
            "le message est parti avec sa marque \\Deleted : {:?}",
            server.mailbox("Archives").unwrap().messages
        );
        assert!(sent(&server, "UID COPY").is_empty() && sent(&server, "UID MOVE").is_empty());
        assert_eq!(report.moves_refused, 1);
        let row = store.all_moves().unwrap().remove(0);
        assert_eq!(row.state, MoveState::Refused);
        assert!(
            row.last_error
                .as_deref()
                .unwrap()
                .contains("marqué supprimé"),
            "{row:?}"
        );
        assert_eq!(on_server(&server, "INBOX"), ["devis", "facture", "relance"]);
        assert!(listed(&store, inbox).contains(&"devis".to_owned()));
        no_mailbox_purge(&server);
    }
}

#[test]
fn a_message_the_store_knows_deleted_is_refused_at_the_gesture() {
    let (_server, _dir, store) = world(with_anothers_deleted(copy_server()));
    let archives = folder(&store, "Archives");

    let plan = gesture(&store, "INBOX", &["le sien"], Destination::Folder(archives));

    assert!(plan.staged.is_empty(), "{plan:?}");
    assert!(
        plan.refused[0].reason.contains("marqué supprimé"),
        "{plan:?}"
    );
    assert!(store.all_moves().unwrap().is_empty());
}

#[test]
fn a_copy_the_server_says_it_did_not_make_is_not_purged() {
    let config = copy_server().with_fault(Fault::CopiesPartOfTheSet);
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(
        &store,
        "INBOX",
        &["devis", "relance"],
        Destination::Folder(archives),
    );

    sync(&server, &store).unwrap();

    assert!(
        on_server(&server, "INBOX").contains(&"relance".to_owned()),
        "un message absent du COPYUID a été purgé : il n'a de copie nulle part"
    );
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(sent(&server, "UID EXPUNGE"), ["UID EXPUNGE 2"]);

    // Le passage suivant cherche la copie, ne la trouve pas, et la fait — une fois.
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "Archives"), ["devis", "relance"]);
    assert_eq!(on_server(&server, "INBOX"), ["facture"]);
    assert!(store.all_moves().unwrap().is_empty());
    no_mailbox_purge(&server);
}

#[test]
fn a_copy_answered_ok_without_copyuid_is_verified_before_any_purge() {
    // Écrit avec la correction, pas avant : sans `COPYUID`, l'ancienne poussée purgeait sur la
    // foi du seul `OK`. Ici l'`OK` ne copie rien — un serveur qui répond sans exécuter.
    let config = copy_server().with_fault(Fault::AnswersOkWithoutExecuting {
        command: "UID COPY".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    let report = sync(&server, &store).unwrap();

    assert!(
        sent(&server, "UID STORE").is_empty() && sent(&server, "UID EXPUNGE").is_empty(),
        "une purge est partie sur un OK sans COPYUID : {:?}",
        server.commands()
    );
    assert_eq!(report.moved, 0);
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);
    assert!(on_server(&server, "INBOX").contains(&"devis".to_owned()));

    // Le passage suivant cherche la copie et ne la trouve pas. Il **ne recopie pas** — réécrit le
    // 2026-12-04. Ce test attendait une seconde copie, avec pour motif « la recherche n'a rien
    // trouvé, donc rien n'a été copié ». Le motif ne couvre que ce serveur-ci : celui dont la
    // taille annoncée ment a la copie et ne la montre pas, et la recopie y faisait un doublon par
    // passage. Les deux ne se distinguent pas depuis le client ; la ligne attend, et c'est
    // l'utilisateur qui tranche — `a_held_copy_is_cancelled_and_the_message_comes_back_unmarked`.
    sync(&server, &store).unwrap();
    assert_eq!(
        sent(&server, "UID COPY").len(),
        1,
        "la recherche vide a recopié"
    );
    assert!(sent(&server, "UID STORE").is_empty() && sent(&server, "UID EXPUNGE").is_empty());
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Copied);
    assert!(row.cancellable(), "{row:?}");
    assert_eq!(
        row.last_error.as_deref(),
        Some(mailsync::moves::COPY_NOT_FOUND)
    );
    assert_eq!(on_server(&server, "INBOX"), ["devis", "facture", "relance"]);
    no_mailbox_purge(&server);
}

// --- 38 à 42 : une copie qu'on ne retrouve pas ------------------------------------------------
//
// La relecture du 2026-12-04, seconde partie : un `UID COPY` répondu `OK` **sans `COPYUID`**, chez
// un serveur dont le `RFC822.SIZE` ne vaut pas la longueur qu'il rend. La recherche par taille ne
// trouvait rien, la ligne était dite « copie disparue », rendue à `pending` et recopiée : un
// doublon de plus dans la cible à chaque passage, la source jamais purgée, le message masqué, et
// aucun geste pour en sortir.

/// Le serveur du défaut : il copie sans dire où, et ses tailles sont fausses de quelques octets.
fn lying_server() -> Config {
    copy_server()
        .with_fault(Fault::CopiesWithoutCopyUid)
        .with_fault(Fault::MisreportsSize { delta: 3 })
}

/// Un message sans `Message-ID` : ni la taille ni l'identifiant ne désignent sa copie.
fn without_message_id(uid: u32, subject: &str) -> Message {
    let simple = Message::simple(uid, subject);
    let body = String::from_utf8(simple.body.clone())
        .unwrap()
        .replace(&format!("Message-ID: <{uid}@exemple.fr>\r\n"), "");
    assert!(!body.contains("Message-ID"));
    Message {
        body: body.into_bytes(),
        ..simple
    }
}

/// Le nombre de copies d'un sujet dans une boîte du serveur.
fn copies_of(server: &Server, name: &str, subject: &str) -> usize {
    on_server(server, name)
        .iter()
        .filter(|it| *it == subject)
        .count()
}

#[test]
fn a_copy_that_cannot_be_found_is_never_made_a_second_time() {
    // Le scénario de la relecture, sur quatre passages, et sous les deux façons de ne pas
    // retrouver la copie : un message sans `Message-ID`, un serveur qui refuse la recherche.
    let silent = lying_server().with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![
                Message::simple(1, "facture"),
                without_message_id(2, "devis"),
            ],
        ),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ]);
    let refusing = lying_server().with_fault(Fault::RefusesCommand {
        command: "UID SEARCH".to_owned(),
    });
    for (case, config) in [("sans Message-ID", silent), ("SEARCH refusé", refusing)] {
        let (server, _dir, store) = world(config);
        let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
        gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

        for pass in 1..=4 {
            sync(&server, &store).unwrap();
            assert_eq!(
                copies_of(&server, "Archives", "devis"),
                1,
                "{case}, passage {pass} : {:?}",
                server.commands()
            );
        }

        assert_eq!(sent(&server, "UID COPY").len(), 1, "{case}");
        // Sans `Message-ID`, rien à chercher : aucune recherche ne part. Refusée, elle a été
        // tentée à chaque passage qui suit la copie.
        let searches = sent(&server, "UID SEARCH").len();
        assert_eq!(
            searches,
            if case == "sans Message-ID" { 0 } else { 3 },
            "{case}"
        );
        assert!(
            sent(&server, "UID STORE").is_empty() && sent(&server, "UID EXPUNGE").is_empty(),
            "{case} : une purge est partie sans copie établie : {:?}",
            server.commands()
        );
        let row = store.all_moves().unwrap().remove(0);
        assert_eq!(row.state, MoveState::Copied, "{case}");
        assert_eq!(row.copied, None, "{case}");
        let reason = row.last_error.unwrap();
        assert!(
            reason.contains("ni recopiée") && reason.contains("Annuler le déplacement"),
            "{case} : {reason}"
        );
        assert!(
            !listed(&store, inbox).contains(&"devis".to_owned()),
            "{case}"
        );
        assert!(on_server(&server, "INBOX").contains(&"devis".to_owned()));
        no_mailbox_purge(&server);
    }
}

#[test]
fn a_copy_the_size_hides_is_found_by_its_message_id_and_the_move_completes() {
    let (server, _dir, store) = world(lying_server());
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    sync(&server, &store).unwrap();
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);
    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moved, 1, "{:?}", server.commands());
    // Et la purge se confirme : un `FETCH` muet ne dit pas à lui seul que la source est partie.
    assert_eq!(
        sent(&server, "UID SEARCH"),
        [
            r#"UID SEARCH HEADER Message-ID "<2@exemple.fr>""#,
            "UID SEARCH UID 2"
        ]
    );
    assert_eq!(sent(&server, "UID COPY").len(), 1);
    assert_eq!(sent(&server, "UID EXPUNGE"), ["UID EXPUNGE 2"]);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    assert!(store.all_moves().unwrap().is_empty());
    assert_eq!(listed(&store, archives), ["devis"]);
    // La copie lue pour la vérifier n'a pas été marquée lue.
    assert!(!flags_on_server(&server, "Archives", "devis").contains(&"\\Seen".to_owned()));

    for pass in 3..=4 {
        sync(&server, &store).unwrap();
        assert_eq!(copies_of(&server, "Archives", "devis"), 1, "passage {pass}");
    }
    no_mailbox_purge(&server);
}

#[test]
fn a_same_message_id_with_other_bytes_or_a_deleted_mark_is_not_a_copy() {
    // La cible a déjà deux messages au `Message-ID` du nôtre : le même courrier reçu par une liste
    // — d'autres octets —, et une copie identique qu'un autre client a marquée supprimée. Le `COPY`
    // répond `OK` sans rien copier : la seule copie « trouvable » serait une de ces deux-là.
    let listed_twin = Message {
        uid: 1,
        ..Message::simple(2, "devis (liste)")
    };
    let mut deleted_twin = Message::simple(2, "devis");
    deleted_twin.flags.push("\\Deleted".to_owned());
    let config = lying_server()
        .with_fault(Fault::AnswersOkWithoutExecuting {
            command: "UID COPY".to_owned(),
        })
        .with_mailboxes(vec![
            Mailbox::new(
                "INBOX",
                1_000,
                vec![Message::simple(1, "facture"), Message::simple(2, "devis")],
            ),
            Mailbox::new("Archives", 3_000, vec![listed_twin, deleted_twin]),
        ]);
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    sync(&server, &store).unwrap();
    sync(&server, &store).unwrap();

    assert_eq!(
        sent(&server, "UID SEARCH").len(),
        1,
        "la recherche par Message-ID n'a pas été faite : {:?}",
        server.commands()
    );
    assert!(
        on_server(&server, "INBOX").contains(&"devis".to_owned()),
        "la source a été purgée sur la foi d'un homonyme : {:?}",
        server.commands()
    );
    assert!(sent(&server, "UID STORE").is_empty() && sent(&server, "UID EXPUNGE").is_empty());
    assert_eq!(sent(&server, "UID COPY").len(), 1);
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!((row.state, row.copied), (MoveState::Copied, None));
    no_mailbox_purge(&server);
}

#[test]
fn a_held_copy_is_cancelled_and_the_message_comes_back_unmarked() {
    let config = copy_server().with_fault(Fault::AnswersOkWithoutExecuting {
        command: "UID COPY".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    sync(&server, &store).unwrap();
    sync(&server, &store).unwrap();
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!((row.state, row.copied), (MoveState::Copied, None));
    assert_eq!(listed(&store, inbox), ["facture", "relance"]);

    assert!(store.cancel_move(row.id).unwrap(), "{row:?}");

    assert!(store.all_moves().unwrap().is_empty());
    assert_eq!(listed(&store, inbox), ["devis", "facture", "relance"]);
    assert!(flags_on_server(&server, "INBOX", "devis").is_empty());
    // Plus rien ne part pour lui.
    let before = writes(&server).len();
    sync(&server, &store).unwrap();
    assert_eq!(
        writes(&server)[before..]
            .iter()
            .filter(|it| !it.starts_with("SELECT"))
            .count(),
        0,
        "{:?}",
        server.commands()
    );
    no_mailbox_purge(&server);
}

#[test]
fn a_held_copy_that_had_our_mark_is_unmarked_before_it_can_be_cancelled() {
    // La purge est refusée : la ligne est `copied` avec un `COPYUID`, la source porte **notre**
    // `\Deleted`. Puis la cible est renumérotée et sa copie supprimée : sous une autre validité,
    // l'UID ne désigne plus rien, et la recherche par contenu ne trouve rien. Ce n'est pas une
    // absence décisive — la ligne attend —, mais l'UID part, donc la ligne devient annulable :
    // notre marque doit partir avant, sur notre seul UID.
    let config = copy_server().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let (inbox, archives) = (folder(&store, "INBOX"), folder(&store, "Archives"));
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    sync(&server, &store).unwrap();
    assert!(flags_on_server(&server, "INBOX", "devis").contains(&"\\Deleted".to_owned()));

    let mut boxes = snapshot(&server, &["INBOX", "Corbeille", "Archives"]);
    boxes[2].uidvalidity = 3_001;
    boxes[2].messages.clear();
    let renumbered = Server::start(Config::with_inbox().with_mailboxes(boxes)).unwrap();

    sync(&renumbered, &store).unwrap();

    assert_eq!(
        sent(&renumbered, "UID STORE"),
        [r"UID STORE 2 -FLAGS.SILENT (\Deleted)"],
        "notre marque n'a pas été retirée, ou pas seulement la nôtre"
    );
    assert!(
        sent(&renumbered, "UID COPY").is_empty(),
        "une absence supposée a recopié"
    );
    assert!(sent(&renumbered, "UID EXPUNGE").is_empty());
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!((row.state, row.copied), (MoveState::Copied, None));

    assert!(store.cancel_move(row.id).unwrap());
    assert!(listed(&store, inbox).contains(&"devis".to_owned()));
    assert!(
        flags_on_server(&renumbered, "INBOX", "devis").is_empty(),
        "le message revenu porte encore \\Deleted"
    );
    assert_eq!(
        on_server(&renumbered, "INBOX"),
        ["devis", "facture", "relance"]
    );
    no_mailbox_purge(&renumbered);
}

#[test]
fn cancel_is_still_refused_while_a_command_may_be_in_flight_or_the_copy_is_known() {
    let cases = [
        (
            "moving",
            move_server().with_fault(Fault::CutAfterExecuting {
                command: "UID MOVE".to_owned(),
            }),
            MoveState::Moving,
        ),
        (
            "copying",
            copy_server().with_fault(Fault::CutAfterExecuting {
                command: "UID COPY".to_owned(),
            }),
            MoveState::Copying,
        ),
        (
            "copied, copie connue",
            copy_server().with_fault(Fault::RefusesCommand {
                command: "UID EXPUNGE".to_owned(),
            }),
            MoveState::Copied,
        ),
    ];
    for (case, config, state) in cases {
        let (server, _dir, store) = world(config);
        let archives = folder(&store, "Archives");
        gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
        let _ = sync(&server, &store);
        let row = store.all_moves().unwrap().remove(0);
        assert_eq!(row.state, state, "{case}");
        assert!(!row.cancellable(), "{case}");

        assert!(!store.cancel_move(row.id).unwrap(), "{case} : annulée");

        assert_eq!(store.all_moves().unwrap().len(), 1, "{case}");
        no_mailbox_purge(&server);
    }
}

#[test]
fn a_held_copy_whose_mark_the_server_will_not_remove_keeps_its_uid_and_cannot_be_cancelled() {
    // Comme `a_held_copy_that_had_our_mark_is_unmarked_before_it_can_be_cancelled`, mais le
    // serveur refuse désormais tout `UID STORE`. Notre marque reste sur la source : la ligne garde
    // son UID de copie, donc **ne devient pas annulable** — annulée, elle rendrait à la liste un
    // message marqué que la prochaine purge de n'importe quel client emporterait.
    let config = copy_server().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    sync(&server, &store).unwrap();
    let before = store.all_moves().unwrap().remove(0).copied;
    assert!(before.is_some());

    let mut boxes = snapshot(&server, &["INBOX", "Corbeille", "Archives"]);
    boxes[2].uidvalidity = 3_001;
    boxes[2].messages.clear();
    let renumbered = Server::start(Config::with_inbox().with_mailboxes(boxes).with_fault(
        Fault::RefusesCommand {
            command: "UID STORE".to_owned(),
        },
    ))
    .unwrap();

    sync(&renumbered, &store).unwrap();

    assert_eq!(
        sent(&renumbered, "UID STORE").len(),
        1,
        "la marque n'a pas été demandée"
    );
    assert!(
        sent(&renumbered, "UID COPY").is_empty() && sent(&renumbered, "UID EXPUNGE").is_empty()
    );
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Copied);
    assert_eq!(
        row.copied, before,
        "l'UID est parti alors que la marque est restée"
    );
    assert!(!row.cancellable());
    assert!(
        row.last_error.clone().unwrap().contains("marque"),
        "{row:?}"
    );
    assert!(!store.cancel_move(row.id).unwrap());
    assert!(flags_on_server(&renumbered, "INBOX", "devis").contains(&"\\Deleted".to_owned()));
    no_mailbox_purge(&renumbered);
}

#[test]
fn a_copy_without_copyuid_and_honest_sizes_is_found_by_size_and_purged_on_the_next_pass() {
    // Le contrôle de la relecture : sans la taille fausse, la copie se retrouve par la taille, au
    // second passage, sans recherche par `Message-ID`.
    let config = copy_server().with_fault(Fault::CopiesWithoutCopyUid);
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    sync(&server, &store).unwrap();
    assert!(sent(&server, "UID EXPUNGE").is_empty());
    let report = sync(&server, &store).unwrap();

    assert_eq!(report.moved, 1, "{:?}", server.commands());
    assert_eq!(sent(&server, "UID COPY").len(), 1);
    assert!(sent(&server, "UID SEARCH HEADER").is_empty());
    assert_eq!(sent(&server, "UID EXPUNGE"), ["UID EXPUNGE 2"]);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);
    assert!(store.all_moves().unwrap().is_empty());
    no_mailbox_purge(&server);
}

#[test]
fn one_target_copy_found_by_message_id_counts_for_one_source_copy_only() {
    // Le même message a deux copies dans la source, donc deux lignes ; la cible n'en a qu'un
    // exemplaire, et le `COPY` n'a rien copié. Un exemplaire ne justifie qu'une purge.
    let devis = Message::simple(2, "devis");
    let config = lying_server()
        .with_fault(Fault::AnswersOkWithoutExecuting {
            command: "UID COPY".to_owned(),
        })
        .with_mailboxes(vec![
            Mailbox::new(
                "INBOX",
                1_000,
                vec![
                    Message::simple(1, "facture"),
                    devis.clone(),
                    Message {
                        uid: 4,
                        ..devis.clone()
                    },
                ],
            ),
            Mailbox::new("Archives", 3_000, vec![Message { uid: 1, ..devis }]),
        ]);
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    let plan = gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    assert_eq!(plan.staged.len(), 2, "{plan:?}");

    sync(&server, &store).unwrap();
    sync(&server, &store).unwrap();

    assert_eq!(
        copies_of(&server, "INBOX", "devis"),
        1,
        "deux copies source purgées sur la foi d'un seul exemplaire : {:?}",
        server.commands()
    );
    assert_eq!(copies_of(&server, "Archives", "devis"), 1);
    assert_eq!(sent(&server, "UID EXPUNGE").len(), 1);
    let rows = store.all_moves().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].cancellable(), "{rows:?}");
    no_mailbox_purge(&server);
}

#[test]
fn the_message_id_search_sends_nothing_it_cannot_quote_and_escapes_what_it_can() {
    // Un `Message-ID` est écrit par l'expéditeur : c'est une donnée hostile qui part dans une
    // commande. Ce qui ne tient pas dans une chaîne citée ne part pas ; le reste part échappé.
    let quoted = Message {
        uid: 9,
        body: b"From: a@b.c\r\nSubject: cite\r\nMessage-ID: <\"jean\\\"x\\\\y\"@exemple.fr>\r\n\r\n.\r\n"
            .to_vec(),
        flags: Vec::new(),
        modseq: 9,
    };
    let server = Server::start(Config::with_inbox().with_mailboxes(vec![Mailbox::new(
        "INBOX",
        1_000,
        vec![Message::simple(1, "facture"), quoted],
    )]))
    .unwrap();
    let mut client = connect(&server);
    client.select(b"INBOX").unwrap();

    for hostile in [
        "",
        "<a@b>\r\nA1 UID EXPUNGE 1:*",
        "<a@b>\n",
        "<a\u{0}@b>",
        "<a\u{1b}[2J@b>",
        "<é@exemple.fr>",
        "<a@b>\u{7f}",
    ] {
        assert_eq!(
            client.uid_search_header("Message-ID", hostile).unwrap(),
            None,
            "{hostile:?}"
        );
    }
    assert!(
        sent(&server, "UID SEARCH").is_empty(),
        "une valeur qui ne se cite pas est partie : {:?}",
        server.commands()
    );
    assert_eq!(
        client
            .uid_search_header("Message-ID", "<\"jean\\\"x\\\\y\"@exemple.fr>")
            .unwrap(),
        Some(vec![9])
    );
    assert_eq!(
        client
            .uid_search_header("Message-ID", "<1@exemple.fr>")
            .unwrap(),
        Some(vec![1])
    );
    assert_eq!(sent(&server, "UID SEARCH").len(), 2);
    no_mailbox_purge(&server);
}

#[test]
fn a_target_copy_already_harvested_keeps_its_server_flags_when_the_purge_finishes() {
    let config = copy_server().with_fault(Fault::CutAfterExecuting {
        command: "UID STORE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    assert!(sync(&server, &store).is_err());
    assert_eq!(store.all_moves().unwrap()[0].state, MoveState::Copied);

    // Thunderbird lit la copie dans la cible.
    {
        let mut other = connect(&server);
        other.select(b"Archives").unwrap();
        other
            .command(r"UID STORE 1:* +FLAGS.SILENT (\Seen)")
            .unwrap();
    }
    // Un passage pendant qu'un autre pousseur tient le verrou : la cible est moissonnée avec ses
    // vrais drapeaux, la purge attend.
    let held = store.lock_moves().unwrap().unwrap();
    sync(&server, &store).unwrap();
    drop(held);
    let seen = |store: &Store| {
        store.page(archives, None, 10).unwrap()[0]
            .flags
            .contains(MessageFlags::SEEN)
    };
    assert!(seen(&store), "précondition : la moisson a lu \\Seen");

    sync(&server, &store).unwrap();
    sync(&server, &store).unwrap();

    assert!(store.all_moves().unwrap().is_empty());
    assert!(
        seen(&store),
        "la fin de la purge a écrasé les drapeaux que le serveur a pour la copie"
    );
    no_mailbox_purge(&server);
}

#[test]
fn create_makes_again_a_folder_the_store_remembers_and_the_server_lost() {
    let (server, _dir, store) = world(move_server());
    // Un dossier que le store garde et que Thunderbird a supprimé chez le serveur.
    {
        let writer = store.writer().unwrap();
        let ghost = writer
            .upsert_folder(account(&store), "Fantôme", mailcore::FolderKind::Other)
            .unwrap();
        writer.set_remote_name(ghost, b"Fant&APQ-me").unwrap();
        writer.commit().unwrap();
    }

    let plan = gesture(
        &store,
        "INBOX",
        &["devis"],
        Destination::Create("Fantôme".to_owned()),
    );
    assert_eq!(plan.staged.len(), 1, "{plan:?}");
    sync(&server, &store).unwrap();

    assert_eq!(
        sent(&server, "CREATE"),
        [r#"CREATE "Fant&APQ-me""#],
        "--create n'a rien créé : {:?}",
        store.all_moves().unwrap()
    );
    assert_eq!(on_server(&server, "Fant&APQ-me"), ["devis"]);
    assert!(store.all_moves().unwrap().is_empty());
    assert_eq!(listed(&store, folder(&store, "Fantôme")), ["devis"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_name_to_create_that_holds_the_server_delimiter_is_refused_and_leaves_no_ghost() {
    let mut inbox = Mailbox::new(
        "INBOX",
        1_000,
        vec![Message::simple(1, "facture"), Message::simple(2, "devis")],
    );
    inbox.delimiter = b'.';
    let mut existing = Mailbox::new("Projets.2024", 4_000, Vec::new());
    existing.delimiter = b'.';
    let config = Config::with_inbox()
        .with_move()
        .with_mailboxes(vec![inbox, existing]);
    let (server, _dir, store) = world(config);
    assert_eq!(store_paths(&store), ["INBOX", "Projets/2024"]);

    gesture(
        &store,
        "INBOX",
        &["facture"],
        Destination::Create("Projet v1.2".to_owned()),
    );
    // Le nom que le store donne au dossier existant : trouvé dans le `LIST`, rien n'est créé.
    gesture(
        &store,
        "INBOX",
        &["devis"],
        Destination::Create("Projets/2024".to_owned()),
    );

    sync(&server, &store).unwrap();

    assert!(
        sent(&server, "CREATE").is_empty(),
        "{:?}",
        sent(&server, "CREATE")
    );
    assert_eq!(on_server(&server, "Projets.2024"), ["devis"]);
    let row = store.all_moves().unwrap().remove(0);
    assert_eq!(row.state, MoveState::Refused);
    let reason = row.last_error.unwrap();
    assert!(reason.contains("séparateur"), "{reason}");
    assert!(reason.contains("Rien n'a été touché"), "{reason}");
    assert_eq!(
        store_paths(&store),
        ["INBOX", "Projets/2024"],
        "un dossier fantôme est entré dans le store"
    );
    no_mailbox_purge(&server);
}

#[test]
fn two_sources_to_the_same_folder_to_create_send_one_create() {
    // Un serveur qui ne dit pas `[ALREADYEXISTS]` : un second `CREATE` y serait un refus.
    let config = Config::with_inbox()
        .with_move()
        .with_fault(Fault::CreateExistsWithoutCode)
        .with_mailboxes(vec![
            Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "facture")]),
            Mailbox::new("Archives", 3_000, vec![Message::simple(1, "devis")]),
        ]);
    let (server, _dir, store) = world(config);
    let target = Destination::Create("Classement".to_owned());
    gesture(&store, "INBOX", &["facture"], target.clone());
    gesture(&store, "Archives", &["devis"], target);

    let report = sync(&server, &store).unwrap();

    assert_eq!(sent(&server, "CREATE"), [r#"CREATE "Classement""#]);
    assert_eq!(report.moved, 2, "{:?}", store.all_moves().unwrap());
    assert_eq!(on_server(&server, "Classement"), ["devis", "facture"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_folder_created_by_another_client_meanwhile_is_used_whatever_the_refusal_says() {
    // Le `LIST` du passage est d'avant : un autre client crée la cible entre lui et le `CREATE`.
    for config in [
        move_server(),
        move_server().with_fault(Fault::CreateExistsWithoutCode),
    ] {
        let (server, _dir, store) = world(config);
        let account = account(&store);
        let mut client = connect(&server);
        let folders = mailsync::discover(&mut client, &store, account).unwrap();
        connect(&server).create(b"Classement").unwrap();
        gesture(
            &store,
            "INBOX",
            &["devis"],
            Destination::Create("Classement".to_owned()),
        );

        let report = mailsync::push_account(&mut client, &store, account, &folders).unwrap();

        assert_eq!(report.finished, 1, "{:?}", store.all_moves().unwrap());
        assert_eq!(on_server(&server, "Classement"), ["devis"]);
        no_mailbox_purge(&server);
    }
}

// --- un silence, une coupure, un exemplaire de trop ---------------------------------------------

#[test]
fn a_copy_the_server_forgot_to_mention_is_not_taken_for_gone() {
    // Conclure « déjà parti » sur une réponse incomplète oublie la copie : le message disparaît de
    // l'application alors que le serveur l'a toujours, dans la source.
    let config = move_server().with_fault(Fault::ForgetsInFetch { uid: 2 });
    let server = Server::start(config).unwrap();
    let (_dir, store) = empty_store();
    // Le premier passage se fait contre un serveur sain.
    sync(&Server::start(move_server()).unwrap(), &store).unwrap();
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    let report = sync(&server, &store).unwrap();

    assert_eq!(
        report.moved, 0,
        "un silence a été pris pour un déplacement fait"
    );
    assert_eq!(report.moves_waiting, 1);
    assert!(sent(&server, "UID MOVE").is_empty());
    assert_eq!(store.all_moves().unwrap().len(), 1);

    // Le serveur se remet à répondre : le geste s'exécute.
    let healed = Server::start(move_server()).unwrap();
    assert_eq!(sync(&healed, &store).unwrap().moved, 1);
    assert_eq!(on_server(&healed, "Archives"), ["devis"]);
    no_mailbox_purge(&healed);
}

#[test]
fn an_intent_survives_a_reharvest_cut_in_the_middle() {
    let numbered = |shift: u32| -> Vec<Message> {
        (1..=150)
            .map(|n| Message {
                uid: n + shift,
                ..Message::simple(n, &format!("m{n:03}"))
            })
            .collect()
    };
    let boxed = |uidvalidity, messages| {
        Config::with_inbox().with_move().with_mailboxes(vec![
            Mailbox::new("INBOX", uidvalidity, messages),
            Mailbox::new("Archives", 3_000, Vec::new()),
        ])
    };
    let (_dir, store) = empty_store();
    sync(&Server::start(boxed(1_000, numbered(0))).unwrap(), &store).unwrap();
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["m005"], Destination::Folder(archives));

    // Renuméroté d'un cran, et coupé dans le second lot : `m005` est déjà revenu, sous l'UID 6.
    let cut = boxed(4_242, numbered(1)).with_fault(Fault::TruncatedLiteral { uid: 121, sent: 10 });
    let report = sync(&Server::start(cut).unwrap(), &store).unwrap();
    assert!(!report.failures.is_empty(), "la coupure n'a pas eu lieu");
    let rows = store.all_moves().unwrap();
    assert_eq!(rows.len(), 1, "le geste a été perdu");
    assert_eq!((rows[0].uid, rows[0].uidvalidity), (6, 4_242));

    let server = Server::start(boxed(4_242, numbered(1))).unwrap();
    sync(&server, &store).unwrap();
    assert_eq!(sent(&server, "UID MOVE"), [r#"UID MOVE 6 "Archives""#]);
    assert_eq!(on_server(&server, "Archives"), ["m005"]);
    no_mailbox_purge(&server);
}

#[test]
fn a_target_copy_already_named_by_a_copyuid_does_not_justify_a_second_purge() {
    // Deux copies source du même message, un seul exemplaire dans la cible. Le `COPYUID` l'a donné
    // à la première ligne ; la seconde, dont la réponse s'est perdue, ne doit pas s'en servir : elle
    // refait sa copie. Deux exemplaires avant, deux après.
    let devis = Message::simple(2, "devis");
    let config = copy_server().with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![
                devis.clone(),
                Message {
                    uid: 4,
                    ..devis.clone()
                },
            ],
        ),
        Mailbox::new("Archives", 3_000, vec![Message { uid: 1, ..devis }]),
    ]);
    let (server, _dir, store) = world(config);
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));
    let rows = store.all_moves().unwrap();
    assert_eq!(rows.len(), 2);
    let claimed = store
        .claim_moves(&rows, MoveState::Copying, None, 1_000)
        .unwrap();
    assert_eq!(claimed.len(), 2);
    let named = mailcore::store::moves::CopiedAs {
        uid: 1,
        uidvalidity: 3_000,
    };
    store
        .mark_copied(&[(rows[0].id, Some(named))], 1_000)
        .unwrap();

    sync(&server, &store).unwrap();
    sync(&server, &store).unwrap();

    assert_eq!(
        copies_of(&server, "INBOX", "devis") + copies_of(&server, "Archives", "devis"),
        2,
        "deux copies source purgées pour un exemplaire : {:?}",
        server.commands()
    );
    no_mailbox_purge(&server);
}

#[test]
fn a_message_another_client_already_moved_is_not_counted_as_moved_by_us() {
    let (_dir, store) = empty_store();
    sync(&Server::start(move_server()).unwrap(), &store).unwrap();
    let archives = folder(&store, "Archives");
    gesture(&store, "INBOX", &["devis"], Destination::Folder(archives));

    // Entre-temps, un autre client l'a mis à la corbeille.
    let server = Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![Message::simple(1, "facture"), Message::simple(3, "relance")],
        ),
        Mailbox::new("Corbeille", 2_000, vec![Message::simple(2, "devis")])
            .with_attribute("\\Trash"),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ]))
    .unwrap();
    let report = sync(&server, &store).unwrap();

    assert_eq!((report.moved, report.moved_elsewhere), (0, 1));
    assert!(store.all_moves().unwrap().is_empty(), "le geste est clos");
    assert!(sent(&server, "UID MOVE").is_empty());
}
