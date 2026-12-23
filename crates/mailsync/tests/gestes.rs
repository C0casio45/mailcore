//! Les gestes d'une interface — archiver, corbeille, déplacer, **annuler** — contre `mailfake` et un
//! store jetable.
//!
//! La poussée lit l'heure réelle : un geste « retenu » est écrit maintenant avec dix secondes de
//! retenue, un geste « échu » est écrit comme s'il datait de dix secondes. Chaque scénario finit par
//! compter les messages chez le serveur : ni perdu, ni en double, et jamais de purge de boîte.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;

use mailcore::store::filing::{Filed, HOLD, Origin, RefusalCode, Role, Target, Undone};
use mailcore::{AccountId, FolderId, MessageId, Store};
use mailfake::{Config, Fault, Mailbox, Message, Omission, Server};
use mailsync::client::Client;

fn empty_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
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

fn account(store: &Store) -> AccountId {
    store.full_accounts().unwrap()[0].id
}

fn sync(server: &Server, store: &Store) -> mailsync::Result<mailsync::AccountReport> {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    let mut client = Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    mailsync::sync_account_over(
        &mut client,
        store,
        account(store),
        &mailcore::Progress::new(),
    )
}

/// La réception, une corbeille et des archives **déclarées**.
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
        Mailbox::new("Archives", 3_000, Vec::new()).with_attribute("\\Archive"),
    ])
}

/// Les deux chemins de la poussée : `UID MOVE`, et copier, marquer, purger.
fn both() -> [Config; 2] {
    [
        boxes(Config::with_inbox().with_move()),
        boxes(Config::with_inbox()),
    ]
}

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
        .unwrap()
        .id
}

fn message(store: &Store, subject: &str) -> MessageId {
    (1..=2_000)
        .map(MessageId)
        .find(|id| {
            store
                .message(*id)
                .unwrap()
                .is_some_and(|it| it.subject == subject)
        })
        .unwrap()
}

fn listed(store: &Store, path: &str) -> Vec<String> {
    let mut out: Vec<String> = store
        .page(folder(store, path), None, 100)
        .unwrap()
        .into_iter()
        .map(|it| it.subject)
        .collect();
    out.sort();
    out
}

fn on_server(server: &Server, name: &str) -> Vec<String> {
    let mut out: Vec<String> = server
        .mailbox(name)
        .unwrap()
        .messages
        .iter()
        .map(|it| {
            String::from_utf8_lossy(&it.body)
                .lines()
                .find_map(|line| line.strip_prefix("Subject: ").map(str::to_owned))
                .unwrap()
        })
        .collect();
    out.sort();
    out
}

fn now() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

/// Range un message de la réception, comme s'il l'avait été à `at`.
fn file(store: &Store, subject: &str, to: Role, at: i64) -> Filed {
    let filed = store
        .file_messages(
            &[(message(store, subject), Origin::Inboxes)],
            &Target::Role(to),
            at,
            HOLD,
        )
        .unwrap();
    assert_eq!(filed.receipt.len(), 1, "{filed:?}");
    filed
}

fn undo(store: &Store, filed: &Filed) -> Undone {
    store.undo_moves(&filed.receipt, now()).unwrap()
}

/// Les commandes qui changent des messages ou des dossiers. Un `SELECT` n'en est pas une : une
/// marque `\Seen` en attente en demande un.
fn changes(server: &Server) -> Vec<String> {
    server
        .commands()
        .into_iter()
        .filter(|it| {
            ["UID MOVE", "UID COPY", "UID EXPUNGE", "CREATE"]
                .iter()
                .any(|prefix| it.starts_with(prefix))
                || it.starts_with("UID STORE") && it.contains("\\Deleted")
        })
        .collect()
}

/// Aucune purge de boîte, et chaque message **une fois** chez le serveur.
fn intact(server: &Server, boxes: &[&str], expected: usize) {
    for command in server.commands() {
        let word = command.split_whitespace().next().unwrap_or("");
        assert!(
            !word.eq_ignore_ascii_case("EXPUNGE") && !word.eq_ignore_ascii_case("CLOSE"),
            "une purge de boîte : {command}"
        );
    }
    let mut all: Vec<String> = boxes.iter().flat_map(|it| on_server(server, it)).collect();
    all.sort();
    let count = all.len();
    all.dedup();
    assert_eq!(all.len(), count, "un message en double : {all:?}");
    assert_eq!(count, expected, "un message perdu : {all:?}");
}

const ALL: [&str; 3] = ["INBOX", "Corbeille", "Archives"];

// --- pendant la retenue -----------------------------------------------------------------------

#[test]
fn an_undone_gesture_sends_nothing_at_all_even_when_a_sync_runs_meanwhile() {
    for config in both() {
        let (server, _dir, store) = world(config);
        // Lu puis archivé : la marque part, elle, et ouvre la boîte en écriture.
        store
            .mark_seen(message(&store, "devis"), folder(&store, "INBOX"), now())
            .unwrap();
        let filed = file(&store, "devis", Role::Archive, now());
        assert_eq!(listed(&store, "INBOX"), ["facture", "relance"]);

        assert_eq!(sync(&server, &store).unwrap().moved, 0);
        assert!(
            server
                .commands()
                .iter()
                .any(|it| it.starts_with("UID STORE") && it.contains("\\Seen")),
            "la marque n'est pas partie : le scénario ne prouve rien"
        );
        assert_eq!(undo(&store, &filed).restored.len(), 1);
        sync(&server, &store).unwrap();

        assert_eq!(changes(&server), Vec::<String>::new());
        assert_eq!(listed(&store, "INBOX"), ["devis", "facture", "relance"]);
        assert!(store.all_moves().unwrap().is_empty());
        intact(&server, &ALL, 3);
    }
}

#[test]
fn a_gesture_past_its_hold_leaves_exactly_once() {
    // Le contrôle inverse du précédent : sans la retenue, la même synchronisation déplace.
    let [moves, _] = both();
    let (server, _dir, store) = world(moves);
    file(&store, "devis", Role::Archive, now() - HOLD);
    assert_eq!(sync(&server, &store).unwrap().moved, 1);
    sync(&server, &store).unwrap();
    assert_eq!(changes(&server), [r#"UID MOVE 2 "Archives""#]);
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    intact(&server, &ALL, 3);
}

/// Un filtre qui range dans les archives tout ce qui parle de « devis ».
fn filter(store: &Store) -> mailcore::store::filters::FilterId {
    use mailcore::store::filters::{Condition, Field, FilterSpec, Operator};
    store
        .save_filter(
            None,
            &FilterSpec {
                account: account(store),
                name: "devis".to_owned(),
                enabled: true,
                match_all: true,
                conditions: vec![Condition {
                    field: Field::Subject,
                    operator: Operator::Contains,
                    value: "devis".to_owned(),
                }],
                target: folder(store, "Archives"),
            },
            now(),
        )
        .unwrap()
        .id
}

/// La réception reçoit un « devis » de plus, que le filtre vise. Le store garde son repère.
fn a_quote_arrives(store: &Store) -> Server {
    // La première vue d'une boîte pose son repère et ne range rien.
    assert_eq!(
        mailcore::filters::update(store, None, now())
            .unwrap()
            .staged,
        0
    );
    let mut config = boxes(Config::with_inbox().with_move());
    config.mailboxes[0]
        .messages
        .push(Message::simple(4, "devis neuf"));
    let server = Server::start(config).unwrap();
    sync(&server, store).unwrap();
    server
}

/// Le témoin commun des deux tests qui suivent : sans geste, ce message partait aux archives.
#[test]
fn without_a_gesture_the_filter_takes_the_arrival() {
    let [config, _] = both();
    let (_server, _dir, store) = world(config);
    filter(&store);
    let server = a_quote_arrives(&store);
    let stats = mailcore::filters::update(&store, None, now()).unwrap();
    assert_eq!(stats.staged, 1);
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "Archives"), ["devis neuf"]);
}

#[test]
fn a_filter_that_wants_a_held_message_leaves_it_to_the_gesture() {
    let [config, _] = both();
    let (_server, _dir, store) = world(config);
    let id = filter(&store);
    let server = a_quote_arrives(&store);
    file(&store, "devis neuf", Role::Trash, now());
    let held = store.all_moves().unwrap();

    // Pendant la retenue : la passe des arrivées, puis le filtre appliqué à la main.
    assert_eq!(
        mailcore::filters::update(&store, None, now())
            .unwrap()
            .staged,
        0
    );
    let applied =
        mailcore::filters::apply_now(&store, id, false, now(), &mailcore::Progress::new()).unwrap();
    assert_eq!(
        applied.staged, 1,
        "« devis », le témoin que le filtre travaille"
    );
    let rows = store.all_moves().unwrap();
    assert!(
        rows.contains(&held[0]),
        "la ligne du geste a changé : {rows:?}"
    );

    // Le filtre part, le geste attend encore son heure.
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "Archives"), ["devis"]);
    assert!(on_server(&server, "INBOX").contains(&"devis neuf".to_owned()));

    // La retenue passée, c'est la cible du geste.
    file(&store, "devis neuf", Role::Trash, now() - HOLD);
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "Corbeille"), ["devis neuf"]);
    intact(&server, &ALL, 4);
}

#[test]
fn a_filter_does_not_take_what_an_undone_gesture_kept() {
    let [config, _] = both();
    let (_server, _dir, store) = world(config);
    filter(&store);
    let server = a_quote_arrives(&store);
    let filed = file(&store, "devis neuf", Role::Trash, now());
    // Une passe pendant la retenue, une autre après l'annulation : ni l'une ni l'autre.
    for undone in [false, true] {
        if undone {
            assert_eq!(undo(&store, &filed).restored.len(), 1);
        }
        assert_eq!(
            mailcore::filters::update(&store, None, now())
                .unwrap()
                .staged,
            0
        );
    }
    sync(&server, &store).unwrap();
    assert_eq!(changes(&server), Vec::<String>::new());
    assert!(listed(&store, "INBOX").contains(&"devis neuf".to_owned()));
    intact(&server, &ALL, 4);
}

// --- après ------------------------------------------------------------------------------------

#[test]
fn undoing_after_the_provider_did_it_brings_back_one_copy() {
    for config in both() {
        for role in [Role::Archive, Role::Trash] {
            let (server, _dir, store) = world(config.clone());
            let filed = file(&store, "devis", role, now() - HOLD);
            sync(&server, &store).unwrap();
            assert_eq!(on_server(&server, "INBOX"), ["facture", "relance"]);

            assert_eq!(undo(&store, &filed).returning.len(), 1);
            // Rejoué avant le retour : toujours un seul retour.
            assert_eq!(undo(&store, &filed).returning.len(), 1);
            sync(&server, &store).unwrap();
            let last = undo(&store, &filed);
            assert_eq!(last.restored.len(), 1, "{last:?}");

            assert_eq!(on_server(&server, "INBOX"), ["devis", "facture", "relance"]);
            assert_eq!(listed(&store, "INBOX"), ["devis", "facture", "relance"]);
            assert!(store.all_moves().unwrap().is_empty());
            intact(&server, &ALL, 3);
        }
    }
}

#[test]
fn undoing_after_a_cut_connection_waits_for_the_truth_then_brings_back_one_copy() {
    let [moves, copies] = both();
    for (config, command) in [
        (moves, "UID MOVE"),
        (copies.clone(), "UID COPY"),
        (copies.clone(), "UID STORE"),
        (copies, "UID EXPUNGE"),
    ] {
        let config = config.with_fault(Fault::CutAfterExecuting {
            command: command.to_owned(),
        });
        let (server, _dir, store) = world(config);
        let filed = file(&store, "devis", Role::Archive, now() - HOLD);
        // La coupure est le sujet : la synchronisation peut la rendre en erreur.
        let _ = sync(&server, &store);

        // Tant que l'issue est inconnue, l'annulation ne fait rien ; elle aboutit ensuite, sans
        // jamais un second exemplaire.
        let mut rounds = 0;
        loop {
            let undone = undo(&store, &filed);
            if undone.restored.len() == 1 {
                assert!(undone.copy_may_exist.is_empty(), "{command} : {undone:?}");
                break;
            }
            assert!(undone.refused.is_empty(), "{command} : {undone:?}");
            rounds += 1;
            assert!(rounds < 6, "{command} : jamais revenu — {undone:?}");
            sync(&server, &store).unwrap();
        }
        assert_eq!(
            on_server(&server, "INBOX"),
            ["devis", "facture", "relance"],
            "{command}"
        );
        intact(&server, &ALL, 3);
    }
}

#[test]
fn a_refused_move_comes_back_says_so_and_can_be_retried() {
    let config = boxes(Config::with_inbox().with_move()).with_fault(Fault::RefusesCommand {
        command: "UID MOVE".to_owned(),
    });
    let (server, _dir, store) = world(config);
    let filed = file(&store, "devis", Role::Trash, now() - HOLD);
    sync(&server, &store).unwrap();
    assert_eq!(listed(&store, "INBOX"), ["devis", "facture", "relance"]);
    let shown = store.moves_needing_attention(now()).unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].subject, "devis");
    assert_eq!(
        store.retry_moves(&[shown[0].row.id], now()).unwrap().len(),
        1
    );
    // Et annuler un geste refusé oublie simplement la ligne.
    sync(&server, &store).unwrap();
    assert_eq!(undo(&store, &filed).restored.len(), 1);
    assert!(store.all_moves().unwrap().is_empty());
    intact(&server, &ALL, 3);
}

// --- la validité ------------------------------------------------------------------------------

#[test]
fn a_mailbox_renumbered_during_the_hold_moves_the_right_message() {
    let [moves, _] = both();
    let (_first, _dir, store) = world(moves);
    // Deux secondes de retenue, échues après la renumérotation.
    let written = now();
    store
        .file_messages(
            &[(message(&store, "devis"), Origin::Inboxes)],
            &Target::Role(Role::Archive),
            written,
            4,
        )
        .unwrap();
    // Le même courrier — les mêmes octets — sous d'autres numéros : le 2 est maintenant « facture ».
    let at = |uid, subject, old| Message {
        uid,
        ..Message::simple(old, subject)
    };
    let renumbered = Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            9_000,
            vec![at(2, "facture", 1), at(5, "devis", 2), at(6, "relance", 3)],
        ),
        Mailbox::new("Corbeille", 2_000, Vec::new()).with_attribute("\\Trash"),
        Mailbox::new("Archives", 3_000, Vec::new()).with_attribute("\\Archive"),
    ]))
    .unwrap();
    sync(&renumbered, &store).unwrap();
    if now() < written + 4 {
        assert_eq!(changes(&renumbered), Vec::<String>::new());
    }
    while now() < written + 4 {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    sync(&renumbered, &store).unwrap();
    sync(&renumbered, &store).unwrap();
    assert_eq!(on_server(&renumbered, "Archives"), ["devis"]);
    assert_eq!(changes(&renumbered), [r#"UID MOVE 5 "Archives""#]);
    intact(&renumbered, &ALL, 3);
}

// --- le dossier qui manque --------------------------------------------------------------------

#[test]
fn without_an_archive_nothing_moves_then_the_chosen_name_is_created_and_undone() {
    let config = Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "facture")]),
        Mailbox::new("Lettres", 2_000, Vec::new()),
    ]);
    let (server, _dir, store) = world(config);
    let item = [(message(&store, "facture"), Origin::Inboxes)];
    for role in [Role::Archive, Role::Trash] {
        let filed = store
            .file_messages(&item, &Target::Role(role), now() - HOLD, HOLD)
            .unwrap();
        assert!(filed.receipt.is_empty());
        assert_eq!(filed.undecided.len(), 1);
        assert!(filed.undecided[0].candidates.is_empty());
    }
    sync(&server, &store).unwrap();
    assert_eq!(changes(&server), Vec::<String>::new());
    assert_eq!(listed(&store, "INBOX"), ["facture"]);

    let filed = store
        .file_messages(
            &item,
            &Target::Create {
                account: account(&store),
                path: "Rangement".to_owned(),
            },
            now() - HOLD,
            HOLD,
        )
        .unwrap();
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "Rangement"), ["facture"]);
    // Le reçu dit « à créer » : l'annulation retrouve le dossier créé.
    let mut undone = undo(&store, &filed);
    if undone.unseen.len() == 1 {
        sync(&server, &store).unwrap();
        undone = undo(&store, &filed);
    }
    assert_eq!(undone.returning.len(), 1, "{undone:?}");
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "INBOX"), ["facture"]);
    intact(&server, &["INBOX", "Lettres", "Rangement"], 1);
}

#[test]
fn archiving_on_gmail_is_refused_at_the_gesture_and_sends_nothing() {
    let config = Config::with_inbox()
        .with_move()
        .as_gmail()
        .with_mailboxes(vec![
            Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "facture")]),
            Mailbox::new("[Gmail]/Tous les messages", 5_000, Vec::new()).with_attribute("\\All"),
            Mailbox::new("[Gmail]/Corbeille", 6_000, Vec::new()).with_attribute("\\Trash"),
        ]);
    let (server, _dir, store) = world(config);
    let filed = store
        .file_messages(
            &[(message(&store, "facture"), Origin::Inboxes)],
            &Target::Role(Role::Archive),
            now() - HOLD,
            HOLD,
        )
        .unwrap();
    assert_eq!(filed.refused.len(), 1, "{filed:?}");
    assert_eq!(filed.refused[0].code, RefusalCode::GmailArchive);
    sync(&server, &store).unwrap();
    assert_eq!(changes(&server), Vec::<String>::new());
    assert_eq!(on_server(&server, "INBOX"), ["facture"]);
}

// --- un lot -----------------------------------------------------------------------------------

#[test]
fn a_large_batch_leaves_and_comes_back_whole() {
    const COUNT: u32 = 300;
    let all: Vec<Message> = (1..=COUNT)
        .map(|uid| Message::simple(uid, &format!("lot {uid}")))
        .collect();
    let config = Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, all),
        Mailbox::new("Corbeille", 2_000, Vec::new()).with_attribute("\\Trash"),
        Mailbox::new("Archives", 3_000, Vec::new()).with_attribute("\\Archive"),
    ]);
    let (server, _dir, store) = world(config);
    let items: Vec<_> = (1..=i64::from(COUNT))
        .map(|id| (MessageId(id), Origin::Inboxes))
        .collect();
    let filed = store
        .file_messages(&items, &Target::Role(Role::Trash), now() - HOLD, HOLD)
        .unwrap();
    assert_eq!(filed.receipt.len(), 300);
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "Corbeille").len(), 300);
    assert!(
        changes(&server).len() <= 4,
        "une commande par message : {:?}",
        changes(&server).len()
    );
    assert_eq!(undo(&store, &filed).returning.len(), 300);
    sync(&server, &store).unwrap();
    assert_eq!(on_server(&server, "INBOX").len(), 300);
    intact(&server, &ALL, 300);
}

// --- un message récupéré après coup ------------------------------------------------------------

/// Une retenue qu'aucune machine lente n'épuise pendant le test, et que la poussée respecte encore :
/// au-delà d'une minute, elle tient l'heure pour celle d'une horloge qui a reculé.
const LONG: i64 = 45;

/// Le serveur ne rend pas ce corps.
fn without_body(config: Config, uid: u32) -> Config {
    config.with_fault(Fault::OmitsBody {
        uid,
        how: Omission::Absent,
        once: false,
    })
}

/// La réception **renumérotée** : l'ancien numéro de « facture » est maintenant celui de « devis ».
fn renumbered(mut config: Config) -> Config {
    config.mailboxes[0] = Mailbox::new(
        "INBOX",
        1_001,
        vec![
            renamed(1, 2, "devis"),
            renamed(2, 3, "relance"),
            renamed(3, 1, "facture"),
        ],
    );
    config
}

/// Le message né sous l'UID `born`, sous un autre numéro : les **mêmes octets**.
fn renamed(uid: u32, born: u32, subject: &str) -> Message {
    Message {
        uid,
        ..Message::simple(born, subject)
    }
}

/// Le geste échu ne touche que cet UID, et « facture » finit aux archives, seule et une fois.
fn only_the_invoice_leaves(server: &Server, store: &Store, held: &Filed, uid: &str) {
    assert_eq!(undo(store, held).restored.len(), 1);
    file(store, "facture", Role::Archive, now() - HOLD);
    sync(server, store).unwrap();
    sync(server, store).unwrap();
    let sent = changes(server);
    assert!(!sent.is_empty());
    assert!(
        sent.iter()
            .all(|it| it.split_whitespace().nth(2) == Some(uid)),
        "un autre message a été touché : {sent:?}"
    );
    assert_eq!(on_server(server, "Archives"), ["facture"]);
    assert_eq!(on_server(server, "INBOX"), ["devis", "relance"]);
    intact(server, &ALL, 3);
}

#[test]
fn a_message_recovered_late_leaves_a_held_gesture_alone() {
    for config in both() {
        let (_server, _dir, store) = world(without_body(config.clone(), 2));
        assert_eq!(listed(&store, "INBOX"), ["facture", "relance"]);
        let held = file(&store, "facture", Role::Archive, now() + LONG);

        let server = Server::start(config).unwrap();
        assert_eq!(sync(&server, &store).unwrap().moved, 0);

        assert_eq!(listed(&store, "INBOX"), ["devis", "relance"]);
        assert_eq!(changes(&server), Vec::<String>::new());
        assert_eq!(store.all_moves().unwrap().len(), 1, "le geste a été perdu");
        only_the_invoice_leaves(&server, &store, &held, "1");
    }
}

#[test]
fn a_message_recovered_by_a_renumbering_does_not_inherit_a_held_gesture() {
    for config in both() {
        let (_server, _dir, store) = world(without_body(config.clone(), 2));
        let held = file(&store, "facture", Role::Archive, now() + LONG);

        let server = Server::start(renumbered(config)).unwrap();
        assert_eq!(sync(&server, &store).unwrap().moved, 0);

        assert_eq!(listed(&store, "INBOX"), ["devis", "relance"]);
        assert_eq!(changes(&server), Vec::<String>::new());
        let rows = store.all_moves().unwrap();
        assert_eq!(rows.len(), 1, "le geste a été perdu");
        assert_eq!((rows[0].uid, rows[0].uidvalidity), (3, 1_001));
        only_the_invoice_leaves(&server, &store, &held, "3");
    }
}

#[test]
fn a_held_message_the_renumbering_does_not_give_back_moves_nothing_in_its_place() {
    // Le message du geste est celui qui manque : le geste n'a plus où s'accrocher, et il se perd.
    // Ce qui compte est qu'il ne tombe sur personne d'autre, et que le message revienne à sa place.
    for config in both() {
        let (_server, _dir, store) = world(config.clone());
        file(&store, "facture", Role::Archive, now() + LONG);
        let config = renumbered(config);

        let server = Server::start(without_body(config.clone(), 3)).unwrap();
        let report = sync(&server, &store).unwrap();
        assert_eq!(report.missing, [("INBOX".to_owned(), 1)]);
        assert_eq!(changes(&server), Vec::<String>::new());

        let server = Server::start(config).unwrap();
        sync(&server, &store).unwrap();
        sync(&server, &store).unwrap();
        assert_eq!(changes(&server), Vec::<String>::new());
        assert_eq!(listed(&store, "INBOX"), ["devis", "facture", "relance"]);
        intact(&server, &ALL, 3);
    }
}
