//! Ce que le serveur annonce et ne rend pas, refuse, ou laisse au milieu.
//!
//! ## Pourquoi un fichier à part
//!
//! `moisson.rs` vérifie qu'un serveur qui répond donne le bon store. Ici, il répond mal **une
//! fois**, puis bien — et la question est toujours la même : qu'est-ce que le passage d'après
//! répare ? Un message manqué qui ne revient jamais ne se voit pas dans un test d'un seul passage.
//!
//! Aucun de ces tests ne dépend d'un délai : les pannes de `mailfake` se comptent en octets, en
//! commandes et en UID.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;

use mailcore::{AccountId, FolderId, MessageFlags, MessageId, Progress, Store};
use mailfake::{Config, Fault, LINE_MAX, Mailbox, Message, Omission, Server};
use mailsync::client::Client;
use mailsync::{AccountReport, Error, Result};

// --- l'outillage ---------------------------------------------------------------------------------

fn empty_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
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
    (dir, store)
}

fn account(store: &Store) -> AccountId {
    store.full_accounts().unwrap()[0].id
}

fn stream(server: &Server) -> TcpStream {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    stream
}

fn connect(server: &Server) -> Client<TcpStream> {
    let mut client = Client::greet(stream(server)).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    client
}

/// Un passage entier, comme `mail sync` : une connexion neuve à chaque fois.
fn try_sync(server: &Server, store: &Store) -> Result<AccountReport> {
    let mut client = Client::greet(stream(server))?;
    client.login("marie@exemple.fr", "secret")?;
    mailsync::sync_account_over(&mut client, store, account(store), &Progress::new())
}

fn sync(server: &Server, store: &Store) -> AccountReport {
    try_sync(server, store).unwrap()
}

/// Un passage contre un serveur qui ne vit que pour lui.
fn pass(config: Config, store: &Store) -> AccountReport {
    sync(&Server::start(config).unwrap(), store)
}

fn folder(store: &Store, path: &str) -> FolderId {
    store
        .folders()
        .unwrap()
        .into_iter()
        .find(|it| it.path == path)
        .unwrap_or_else(|| panic!("le dossier {path} doit exister"))
        .id
}

/// Ce que la liste montre d'un dossier : sujet, et lu ou non.
fn shown(store: &Store, path: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = store
        .page(folder(store, path), None, 5_000)
        .unwrap()
        .into_iter()
        .map(|it| (it.subject, it.flags.contains(MessageFlags::SEEN)))
        .collect();
    out.sort();
    out
}

fn subjects(store: &Store, path: &str) -> Vec<String> {
    shown(store, path).into_iter().map(|it| it.0).collect()
}

fn message_id(store: &Store, path: &str, subject: &str) -> MessageId {
    store
        .page(folder(store, path), None, 5_000)
        .unwrap()
        .into_iter()
        .find(|it| it.subject == subject)
        .unwrap_or_else(|| panic!("« {subject} » doit être dans {path}"))
        .id
}

/// Des messages `m001`, `m002`… sous les UID donnés par `uid`. Le contenu ne dépend pas de l'UID :
/// c'est ce qui en fait les **mêmes** messages après une renumérotation.
fn numbered(count: u32, uid: impl Fn(u32) -> u32) -> Vec<Message> {
    (1..=count)
        .map(|n| Message {
            uid: uid(n),
            ..Message::simple(n, &format!("m{n:03}"))
        })
        .collect()
}

fn inbox(config: Config, uidvalidity: u32, messages: Vec<Message>) -> Config {
    config.with_mailboxes(vec![Mailbox::new("INBOX", uidvalidity, messages)])
}

fn seen(mut message: Message) -> Message {
    message.flags = vec!["\\Seen".to_owned()];
    message
}

fn sent(server: &Server, prefix: &str) -> Vec<String> {
    server
        .commands()
        .into_iter()
        .filter(|it| it.starts_with(prefix))
        .collect()
}

/// Les demandes de corps que le serveur a reçues.
fn bodies_asked(server: &Server) -> Vec<String> {
    sent(server, "UID FETCH")
        .into_iter()
        .filter(|it| it.contains("BODY"))
        .collect()
}

/// Un nom, et le serveur qu'il désigne.
type Shape = (&'static str, fn() -> Config);

/// Les trois formes de serveur : sans `CONDSTORE`, avec, et avec `QRESYNC`.
fn shapes() -> [Shape; 3] {
    [
        ("sans CONDSTORE", Config::without_condstore),
        ("CONDSTORE", Config::with_inbox),
        ("QRESYNC", Config::with_qresync),
    ]
}

// --- un message annoncé et non rendu --------------------------------------------------------------

#[test]
fn a_body_omitted_once_arrives_whatever_the_server_said_instead() {
    for how in [Omission::Nil, Omission::Empty, Omission::Absent] {
        let (_dir, store) = empty_store();
        let config =
            inbox(Config::with_inbox(), 1_000, numbered(3, |n| n)).with_fault(Fault::OmitsBody {
                uid: 2,
                how,
                once: true,
            });
        let server = Server::start(config).unwrap();

        sync(&server, &store);
        let second = sync(&server, &store);

        assert_eq!(
            subjects(&store, "INBOX"),
            ["m001", "m002", "m003"],
            "{how:?}"
        );
        assert!(second.missing.is_empty(), "{how:?}");
    }
}

#[test]
fn a_body_that_never_comes_is_said_and_asked_again_alone() {
    let (dir, store) = empty_store();
    let messages = numbered(3, |n| n);
    let faulty =
        inbox(Config::with_inbox(), 1_000, messages.clone()).with_fault(Fault::OmitsBody {
            uid: 2,
            how: Omission::Nil,
            once: false,
        });

    let report = pass(faulty.clone(), &store);

    assert_eq!(
        subjects(&store, "INBOX"),
        ["m001", "m003"],
        "les autres arrivent"
    );
    assert_eq!(
        report.missing,
        [("INBOX".to_owned(), 1)],
        "personne ne le dit"
    );
    assert!(report.failures.is_empty(), "{:?}", report.failures);

    // Redemandé dès le passage suivant, avec un seul message connu pour savoir si le serveur rend
    // encore quelque chose ; puis de loin en loin.
    let still = Server::start(faulty).unwrap();
    assert_eq!(sync(&still, &store).missing, [("INBOX".to_owned(), 1)]);
    let asked = bodies_asked(&still);
    let alone = asked.iter().filter(|it| it.starts_with("UID FETCH 2 "));
    assert_eq!((alone.count(), asked.len()), (1, 2), "{asked:?}");

    assert_eq!(sync(&still, &store).skipped, 1);
    assert_eq!(bodies_asked(&still).len(), asked.len());

    // Le serveur guérit, et l'heure de redemander est venue.
    let list = dir.path().join("refused.txt");
    let text = std::fs::read_to_string(&list).unwrap();
    let (kept, _) = text.trim_end().rsplit_once(' ').unwrap();
    std::fs::write(&list, format!("{kept} 0\n")).unwrap();
    let healed = Server::start(inbox(Config::with_inbox(), 1_000, messages)).unwrap();
    let report = sync(&healed, &store);
    assert_eq!(subjects(&store, "INBOX"), ["m001", "m002", "m003"]);
    assert!(report.missing.is_empty());
    assert_eq!(bodies_asked(&healed).len(), 1);
    // Et le dossier est de nouveau à jour : plus rien n'est demandé.
    assert_eq!(sync(&healed, &store).skipped, 1);
}

#[test]
fn a_message_lost_by_an_earlier_version_comes_back() {
    // **L'état d'un utilisateur déjà touché** : le témoin est passé au-dessus d'un message qu'on
    // n'a pas. C'est exactement celui que laisse un serveur qui ne parle que de 1 et de 3.
    for (shape, config) in shapes() {
        let (_dir, store) = empty_store();
        let all = numbered(3, |n| n);
        let without: Vec<Message> = all.iter().filter(|it| it.uid != 2).cloned().collect();
        pass(inbox(config(), 1_000, without), &store);
        let state = store.sync_state(folder(&store, "INBOX")).unwrap();
        assert_eq!(
            state.uidnext,
            Some(4),
            "{shape} : le témoin n'est pas au-dessus"
        );
        assert_eq!(subjects(&store, "INBOX"), ["m001", "m003"]);

        let server = Server::start(inbox(config(), 1_000, all)).unwrap();
        sync(&server, &store);
        // Rien d'autre que le compte ne le disait : pas besoin d'attendre un changement.
        let after = store.sync_state(folder(&store, "INBOX")).unwrap();
        assert_eq!(
            (after.uidnext, after.highest_modseq),
            (state.uidnext, state.highest_modseq),
            "{shape}"
        );

        assert_eq!(
            subjects(&store, "INBOX"),
            ["m001", "m002", "m003"],
            "{shape}"
        );
        assert_eq!(
            bodies_asked(&server).len(),
            1,
            "{shape} : le reste a été relu"
        );
    }
}

#[test]
fn a_missing_message_deleted_since_is_forgotten_and_the_folder_is_up_to_date_again() {
    // Absent **à bon droit** : le retenir ferait redemander et relister ce dossier pour toujours.
    let (_dir, store) = empty_store();
    let all = numbered(3, |n| n);
    let without: Vec<Message> = all.iter().filter(|it| it.uid != 2).cloned().collect();
    let report = pass(
        inbox(Config::with_inbox(), 1_000, all).with_fault(Fault::OmitsBody {
            uid: 2,
            how: Omission::Absent,
            once: false,
        }),
        &store,
    );
    assert_eq!(report.missing, [("INBOX".to_owned(), 1)]);
    let state = |store: &Store| store.sync_state(folder(store, "INBOX")).unwrap();
    // La base s'arrête au manquant : elle ne compte pas sur la liste des refusés.
    assert_eq!(state(&store).uidnext, Some(2));

    let server = Server::start(inbox(Config::with_inbox(), 1_000, without)).unwrap();
    let report = sync(&server, &store);

    assert!(report.missing.is_empty(), "{:?}", report.missing);
    assert!(
        bodies_asked(&server).is_empty(),
        "{:?}",
        bodies_asked(&server)
    );
    assert_eq!(state(&store).uidnext, Some(4));
    assert_eq!(subjects(&store, "INBOX"), ["m001", "m003"]);
    assert_eq!(sync(&server, &store).skipped, 1);
}

// --- un message refusé ----------------------------------------------------------------------------

#[test]
fn one_refused_message_does_not_hold_back_the_folder() {
    let (_dir, store) = empty_store();
    let refusing = |count| {
        inbox(Config::with_inbox(), 1_000, numbered(count, |n| n)).with_fault(
            Fault::RefusesFetchOf {
                uid: 37,
                text: "message illisible".to_owned(),
            },
        )
    };

    let report = pass(refusing(250), &store);

    assert_eq!(subjects(&store, "INBOX").len(), 249, "le reste du dossier");
    assert!(!subjects(&store, "INBOX").contains(&"m037".to_owned()));
    assert_eq!(report.missing, [("INBOX".to_owned(), 1)]);
    assert!(report.failures.is_empty(), "{:?}", report.failures);

    // Une arrivée passe, et ce qui est là n'est pas relu.
    let server = Server::start(refusing(251)).unwrap();
    sync(&server, &store);
    assert!(subjects(&store, "INBOX").contains(&"m251".to_owned()));
    let asked = bodies_asked(&server);
    assert!(asked.len() <= 3, "{asked:?}");
    assert!(
        asked
            .iter()
            .all(|it| it.contains(" 37") || it.contains(" 251")),
        "{asked:?}"
    );
}

#[test]
fn a_first_harvest_that_lacks_the_newest_messages_is_not_finished_for_the_filters() {
    // La passe de filtres pose son repère au plus grand UID connu, dès que `synced_at` existe, et
    // tient tout ce qui est au-dessus pour une arrivée. Une fin d'historique refusée ce jour-là
    // serait donc rangée à son retour.
    let refusing = |uid| {
        inbox(Config::with_inbox(), 1_000, numbered(5, |n| n)).with_fault(Fault::RefusesFetchOf {
            uid,
            text: "plus tard".to_owned(),
        })
    };
    let finished = |store: &Store| {
        let state = store.sync_state(folder(store, "INBOX")).unwrap();
        state.synced_at.is_some()
    };

    let (_dir, store) = empty_store();
    pass(refusing(5), &store);
    assert_eq!(subjects(&store, "INBOX").len(), 4);
    assert!(!finished(&store), "le repère serait posé sous m005");
    pass(
        inbox(Config::with_inbox(), 1_000, numbered(5, |n| n)),
        &store,
    );
    assert_eq!(subjects(&store, "INBOX").len(), 5);
    assert!(finished(&store));

    // Le contrôle inverse : un manque plus bas ne prive pas la boîte de ses filtres.
    let (_dir, store) = empty_store();
    pass(refusing(2), &store);
    assert_eq!(subjects(&store, "INBOX").len(), 4);
    assert!(finished(&store));
}

#[test]
fn a_server_that_refuses_every_message_is_not_hammered() {
    let (_dir, store) = empty_store();
    let config = (1..=100).fold(
        inbox(Config::with_inbox(), 1_000, numbered(100, |n| n)),
        |config, uid| {
            config.with_fault(Fault::RefusesFetchOf {
                uid,
                text: "[UNAVAILABLE] plus tard".to_owned(),
            })
        },
    );
    let server = Server::start(config).unwrap();

    let report = sync(&server, &store);

    assert_eq!(report.missing, [("INBOX".to_owned(), 100)]);
    let asked = bodies_asked(&server).len();
    assert!((2..=41).contains(&asked), "{asked} demandes");
}

#[test]
fn a_message_announced_above_the_ceiling_is_left_out_and_said() {
    let (_dir, store) = empty_store();
    let mut messages = numbered(3, |n| n);
    messages[1].body.extend(std::iter::repeat_n(b'x', 5_000));
    let server = Server::start(inbox(Config::with_inbox(), 1_000, messages)).unwrap();
    let mut client = Client::greet(stream(&server))
        .unwrap()
        .with_message_limit(2_000);
    client.login("marie@exemple.fr", "secret").unwrap();

    let report =
        mailsync::sync_account_over(&mut client, &store, account(&store), &Progress::new())
            .unwrap();

    assert_eq!(subjects(&store, "INBOX"), ["m001", "m003"]);
    assert_eq!(report.missing, [("INBOX".to_owned(), 1)]);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
}

// --- une connexion perdue en chemin ---------------------------------------------------------------

/// Deux dossiers. Dans le premier, un message dont la taille annoncée ment — c'est ce qui le fait
/// demander —, et dont le corps est `forged`.
fn trapped(forged: &str) -> Config {
    let mut trap = Message::simple(2, "piege");
    trap.body = forged.as_bytes().to_vec();
    trap.body.resize(5_000, b'x');
    Config::without_condstore()
        .without_list_status()
        .with_mailboxes(vec![
            Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "a"), trap]),
            Mailbox::new("Zone", 3_000, vec![Message::simple(9, "precieux")]),
        ])
        .with_fault(Fault::MisreportsSize { delta: -4_500 })
}

/// Un store déjà synchronisé, puis un passage contre [`trapped`]. Rend le journal du serveur.
fn spring(forged: &str) -> (tempfile::TempDir, Store, AccountReport, Vec<String>) {
    let (dir, store) = empty_store();
    pass(
        Config::without_condstore().with_mailboxes(vec![
            Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "a")]),
            Mailbox::new("Zone", 3_000, vec![Message::simple(9, "precieux")]),
        ]),
        &store,
    );
    let server = Server::start(trapped(forged)).unwrap();
    let mut client = Client::greet(stream(&server))
        .unwrap()
        .with_message_limit(1_000);
    client.login("marie@exemple.fr", "secret").unwrap();
    let report =
        mailsync::sync_account_over(&mut client, &store, account(&store), &Progress::new())
            .unwrap();
    let commands = server.commands();
    (dir, store, report, commands)
}

#[test]
fn a_body_left_in_the_pipe_is_never_read_as_the_servers_answers() {
    // À blanc, pour connaître l'étiquette que portera la commande **suivante** : elles se suivent,
    // donc l'expéditeur d'un message peut la deviner.
    let (_a, _b, _c, commands) = spring("rien");
    let at = commands
        .iter()
        .position(|it| it.starts_with("UID FETCH") && it.contains("BODY"))
        .expect("le corps piégé doit avoir été demandé");
    let next = at + 2;
    let forged = format!(
        "* 0 EXISTS\r\n* OK [UIDVALIDITY 7] x\r\n* OK [UIDNEXT 1] x\r\nm{next} OK [READ-ONLY] fait\r\n"
    );

    let (_dir, store, report, _) = spring(&forged);

    let zone = folder(&store, "Zone");
    assert_eq!(store.sync_state(zone).unwrap().uidvalidity, Some(3_000));
    assert_eq!(
        store.copies_in(zone).unwrap(),
        1,
        "les copies ont été oubliées"
    );
    // Le dossier non relevé est dit, pas tu.
    assert_eq!(report.failures.len(), 2, "{:?}", report.failures);
}

#[test]
fn a_connection_lost_in_a_folder_stops_the_pass_and_the_next_one_recovers() {
    let (_dir, store, _, commands) = spring("rien");
    let last = commands.last().unwrap();
    assert!(
        last.contains("BODY"),
        "une commande est partie après : {last}"
    );

    let healthy = Config::without_condstore().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, numbered(2, |n| n)),
        Mailbox::new("Zone", 3_000, vec![Message::simple(9, "precieux")]),
    ]);
    let report = pass(healthy, &store);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
}

// --- la renumérotation ----------------------------------------------------------------------------

/// Une référence qui n'a jamais eu de copie côté serveur : ce que laisse un import mbox.
fn imported(store: &Store, path: &str, subject: &str) {
    let body = Message::simple(900, subject).body;
    let blob = store.blobs().put(&body).unwrap().hash;
    let writer = store.writer().unwrap();
    let (message, _) = writer
        .insert_message(&mailcore::NewMessage {
            blob,
            rfc822_id: None,
            date: 1_000,
            from_addr: "marie@exemple.fr",
            from_name: None,
            subject,
            size: body.len() as u64,
            has_attachments: false,
        })
        .unwrap();
    writer
        .insert_ref(message, folder(store, path), 1_000, MessageFlags::empty())
        .unwrap();
    writer.commit().unwrap();
}

#[test]
fn a_message_deleted_during_a_renumbering_leaves_the_list_and_an_imported_one_stays() {
    let (_dir, store) = empty_store();
    pass(
        inbox(Config::with_inbox(), 1_000, numbered(2, |n| n)),
        &store,
    );
    imported(&store, "INBOX", "importe");

    pass(
        inbox(Config::with_inbox(), 4_242, numbered(1, |n| n + 10)),
        &store,
    );

    assert_eq!(subjects(&store, "INBOX"), ["importe", "m001"]);
}

#[test]
fn an_unfinished_reharvest_removes_nothing_from_the_list() {
    // Interrompue avant le premier lot, ou à qui il manque un corps : dans les deux cas, rien ne
    // dit que ce qui n'est pas revenu a disparu.
    let (_dir, store) = empty_store();
    pass(
        inbox(Config::with_inbox(), 1_000, numbered(3, |n| n)),
        &store,
    );
    let renumbered = || inbox(Config::with_inbox(), 4_242, numbered(3, |n| n + 10));

    let server = Server::start(renumbered()).unwrap();
    let mut client = connect(&server);
    let enabled = mailsync::enable(&mut client).unwrap();
    let progress = Progress::new();
    progress.cancel();
    let inbox_id = folder(&store, "INBOX");
    mailsync::harvest_watched(&mut client, &store, inbox_id, b"INBOX", enabled, &progress).unwrap();
    assert_eq!(
        store.copies_in(inbox_id).unwrap(),
        0,
        "la renumérotation n'a pas eu lieu"
    );
    assert_eq!(subjects(&store, "INBOX").len(), 3);

    let (_dir, store) = empty_store();
    pass(
        inbox(Config::with_inbox(), 1_000, numbered(3, |n| n)),
        &store,
    );
    let report = pass(
        renumbered().with_fault(Fault::OmitsBody {
            uid: 12,
            how: Omission::Absent,
            once: false,
        }),
        &store,
    );
    assert_eq!(report.missing, [("INBOX".to_owned(), 1)]);
    assert_eq!(
        subjects(&store, "INBOX").len(),
        3,
        "un message présent a été retiré"
    );
}

#[test]
fn a_mark_survives_a_reharvest_cut_in_the_middle() {
    let (_dir, store) = empty_store();
    pass(
        inbox(Config::with_inbox(), 1_000, numbered(150, |n| n)),
        &store,
    );
    let inbox_id = folder(&store, "INBOX");
    let opened = message_id(&store, "INBOX", "m005");
    store.mark_seen(opened, inbox_id, 1_000).unwrap();
    assert_eq!(store.pending_seen(inbox_id).unwrap()[0].uid, 5);

    // Renuméroté d'un cran : l'ancien UID 5 désigne maintenant `m004`. La coupure tombe dans le
    // second lot, le premier est rangé.
    let renumbered = || inbox(Config::with_inbox(), 4_242, numbered(150, |n| n + 1));
    let report = pass(
        renumbered().with_fault(Fault::TruncatedLiteral { uid: 121, sent: 10 }),
        &store,
    );
    assert_eq!(report.failures.len(), 1, "la coupure n'a pas eu lieu");

    let server = Server::start(renumbered()).unwrap();
    sync(&server, &store);

    assert_eq!(
        sent(&server, "UID STORE"),
        ["UID STORE 6 +FLAGS.SILENT (\\Seen)"],
        "la marque est perdue, ou partie sur un autre message"
    );
    let read: Vec<String> = shown(&store, "INBOX")
        .into_iter()
        .filter(|it| it.1)
        .map(|it| it.0)
        .collect();
    assert_eq!(read, ["m005"]);
}

// --- ce que le serveur dit de lui-même ------------------------------------------------------------

#[test]
fn a_flag_set_by_another_client_during_a_fetch_does_not_fail_the_folder() {
    let (_dir, store) = empty_store();
    let config =
        inbox(Config::with_inbox(), 1_000, numbered(3, |n| n)).with_fault(Fault::Interjects {
            command: "UID FETCH".to_owned(),
            lines: vec![
                "* 2 FETCH (FLAGS (\\Seen))".to_owned(),
                "* 3 EXISTS".to_owned(),
            ],
        });

    let report = pass(config, &store);

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(subjects(&store, "INBOX").len(), 3);
}

#[test]
fn an_answer_without_flags_does_not_mark_a_message_unread() {
    let (_dir, store) = empty_store();
    let mut messages = numbered(3, |n| n);
    messages[0] = seen(messages[0].clone());
    pass(inbox(Config::with_inbox(), 1_000, messages.clone()), &store);
    assert!(shown(&store, "INBOX")[0].1);

    // Une arrivée fait demander les changements : la vraie réponse ne parle que d'elle.
    messages.push(Message::simple(4, "m004"));
    pass(
        inbox(Config::with_inbox(), 1_000, messages).with_fault(Fault::Interjects {
            command: "UID FETCH".to_owned(),
            lines: vec!["* 1 FETCH (UID 1 MODSEQ (12))".to_owned()],
        }),
        &store,
    );

    assert_eq!(shown(&store, "INBOX")[0], ("m001".to_owned(), true));
    assert_eq!(subjects(&store, "INBOX").len(), 4);
}

// --- QRESYNC --------------------------------------------------------------------------------------

#[test]
fn a_very_long_vanished_line_is_read() {
    let (_dir, store) = empty_store();
    pass(
        inbox(Config::with_qresync(), 1_000, numbered(2, |n| n)),
        &store,
    );

    let gone: Vec<(u32, u64)> = (0..10_000).map(|n| (1_000_000 + 2 * n, 9)).collect();
    let line: usize = gone.iter().map(|it| it.0.to_string().len() + 1).sum();
    assert!(line > 65_536, "une ligne de {line} octets ne prouve rien");
    let mut mailbox = Mailbox::new("INBOX", 1_000, numbered(2, |n| n));
    mailbox.next_uid = 1_100_000;
    mailbox.expunged = gone;
    let config = Config::with_qresync().with_mailboxes(vec![mailbox]);

    let report = pass(config, &store);

    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert_eq!(
        store
            .sync_state(folder(&store, "INBOX"))
            .unwrap()
            .highest_modseq,
        Some(9),
        "le témoin n'a pas avancé : la même ligne reviendrait"
    );
}

#[test]
fn a_purge_the_client_could_not_read_is_caught_by_the_count() {
    let (_dir, store) = empty_store();
    pass(
        inbox(Config::with_qresync(), 1_000, numbered(3, |n| n)),
        &store,
    );

    // Une plage démesurée est ignorée : le `MODSEQ` avance quand même, donc elle ne reviendra pas.
    let mut mailbox = Mailbox::new("INBOX", 1_000, Vec::new());
    mailbox.next_uid = 4;
    let config = Config::with_qresync()
        .with_mailboxes(vec![mailbox])
        .with_fault(Fault::AnnouncesModseq { value: 9 })
        .with_fault(Fault::Interjects {
            command: "EXAMINE".to_owned(),
            lines: vec!["* VANISHED (EARLIER) 1:2000000".to_owned()],
        });
    pass(config, &store);

    assert_eq!(store.copies_in(folder(&store, "INBOX")).unwrap(), 0);
    assert!(subjects(&store, "INBOX").is_empty());
}

// --- les noms de boîte ----------------------------------------------------------------------------

#[test]
fn two_mailboxes_that_read_the_same_are_two_folders() {
    let boxed = |name: &str, subject: &str| Mailbox {
        delimiter: b'.',
        ..Mailbox::new(name, 1_000, vec![Message::simple(1, subject)])
    };
    let config = Config::with_inbox()
        .with_mailboxes(vec![boxed("a.b", "du point"), boxed("a/b", "de la barre")]);
    let server = Server::start(config).unwrap();
    let (_dir, store) = empty_store();

    let first = sync(&server, &store);
    let asked = bodies_asked(&server).len();
    let second = sync(&server, &store);

    assert_eq!(first.folders, 2);
    assert_eq!(second.skipped, 2, "un dossier change à chaque passage");
    assert_eq!(bodies_asked(&server).len(), asked, "des corps redemandés");
    let mut paths: Vec<(String, Vec<String>)> = store
        .folders()
        .unwrap()
        .into_iter()
        .map(|it| (it.path.clone(), subjects(&store, &it.path)))
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            ("a/b".to_owned(), vec!["du point".to_owned()]),
            ("a/b (2)".to_owned(), vec!["de la barre".to_owned()]),
        ]
    );
}

#[test]
fn a_mailbox_named_by_a_literal_is_harvested_and_a_nonexistent_one_is_not() {
    let config = Config::with_inbox()
        .with_mailboxes(vec![
            Mailbox::new("Projets \"divers\"", 1_000, numbered(2, |n| n)),
            Mailbox::new("Fantome", 2_000, Vec::new()).with_attribute("\\NonExistent"),
        ])
        .with_fault(Fault::ListsNamesAsLiterals);
    let server = Server::start(config).unwrap();
    let (_dir, store) = empty_store();

    let report = sync(&server, &store);

    assert_eq!(report.folders, 1);
    assert_eq!(subjects(&store, "Projets \"divers\""), ["m001", "m002"]);
    // Le raccourci lit les mêmes noms.
    assert_eq!(sync(&server, &store).skipped, 1);
}

// --- les drapeaux ---------------------------------------------------------------------------------

#[test]
fn wherever_the_connection_is_cut_the_next_pass_shows_the_right_flags() {
    // Un message lu ailleurs, et un des deux exemplaires d'un autre purgé : le passage écrit la
    // copie, puis balaie. La coupure est promenée sur toute la réponse du serveur — et après elle,
    // **un** passage sain suffit. L'exemplaire purgé est un double : la disparition d'un message
    // entier ferait recalculer les drapeaux au passage sain, et cacherait l'oubli.
    let before = || {
        let mut messages = numbered(2, |n| n);
        messages.push(Message {
            uid: 3,
            ..messages[1].clone()
        });
        inbox(Config::without_condstore(), 1_000, messages)
    };
    let after = || {
        let mut messages = numbered(2, |n| n);
        messages[0] = seen(messages[0].clone());
        inbox(Config::without_condstore(), 1_000, messages)
    };
    let mut cuts = 0;
    for budget in (400..2_000).step_by(30) {
        let (_dir, store) = empty_store();
        pass(before(), &store);
        let cut = Server::start(after().with_fault(Fault::ClosesAfter { after: budget })).unwrap();
        let outcome = try_sync(&cut, &store);
        if outcome.is_ok_and(|it| it.failures.is_empty()) {
            break;
        }
        cuts += 1;

        pass(after(), &store);

        assert_eq!(
            shown(&store, "INBOX"),
            [("m001".to_owned(), true), ("m002".to_owned(), false)],
            "coupé après {budget} octets"
        );
    }
    assert!(
        cuts > 5,
        "la coupure n'est presque jamais tombée dans le passage : {cuts}"
    );
}

#[test]
fn a_cut_before_the_sweep_leaves_no_flag_behind_when_nothing_else_moves_afterwards() {
    // Le jumeau du précédent, sans purge à digérer au passage sain : une session en montre une,
    // coupée avant d'être lue, et la suivante non. Rien n'y fait donc recalculer les drapeaux, et
    // seul le recalcul fait **avec** l'écriture des copies sauve l'état lu.
    let state = |count| {
        let mut messages = numbered(count, |n| n);
        messages[0] = seen(messages[0].clone());
        inbox(Config::without_condstore(), 1_000, messages)
    };
    let mut cuts = 0;
    for budget in (400..2_000).step_by(30) {
        let (_dir, store) = empty_store();
        pass(
            inbox(Config::without_condstore(), 1_000, numbered(3, |n| n)),
            &store,
        );
        let cut = Server::start(state(2).with_fault(Fault::ClosesAfter { after: budget })).unwrap();
        if try_sync(&cut, &store).is_ok_and(|it| it.failures.is_empty()) {
            break;
        }
        cuts += 1;

        pass(state(3), &store);

        assert_eq!(
            shown(&store, "INBOX"),
            [
                ("m001".to_owned(), true),
                ("m002".to_owned(), false),
                ("m003".to_owned(), false)
            ],
            "coupé après {budget} octets"
        );
    }
    assert!(cuts > 5, "{cuts}");
}

#[test]
fn purging_the_read_copy_of_a_message_held_twice_makes_it_unread() {
    let twin = |uid, read: bool| {
        let message = Message {
            uid,
            ..Message::simple(7, "double")
        };
        if read { seen(message) } else { message }
    };
    let (_dir, store) = empty_store();
    pass(
        inbox(
            Config::with_inbox(),
            1_000,
            vec![twin(1, true), twin(2, false)],
        ),
        &store,
    );
    assert_eq!(shown(&store, "INBOX"), [("double".to_owned(), true)]);

    let purged = Mailbox::new("INBOX", 1_000, vec![twin(1, true), twin(2, false)]).expunge(1);
    pass(Config::with_inbox().with_mailboxes(vec![purged]), &store);

    assert_eq!(shown(&store, "INBOX"), [("double".to_owned(), false)]);
}

#[test]
fn a_modseq_that_goes_back_makes_the_flags_read_again() {
    for (shape, config) in shapes().into_iter().skip(1) {
        let (_dir, store) = empty_store();
        pass(
            inbox(config(), 1_000, numbered(3, |n| n))
                .with_fault(Fault::AnnouncesModseq { value: 500 }),
            &store,
        );
        let mut messages = numbered(3, |n| n);
        messages[0] = seen(messages[0].clone());

        pass(inbox(config(), 1_000, messages), &store);

        assert!(shown(&store, "INBOX")[0].1, "{shape}");
        let state = store.sync_state(folder(&store, "INBOX")).unwrap();
        assert_eq!(state.highest_modseq, Some(3), "{shape}");
    }
}

#[test]
fn many_scattered_marks_are_pushed_in_lines_a_server_accepts() {
    const COUNT: u32 = 1_200;
    let scattered = |n: u32| 1_000_000 + 2 * n;
    let server = Server::start(inbox(
        Config::with_inbox(),
        1_000,
        numbered(COUNT, scattered),
    ))
    .unwrap();
    let (_dir, store) = empty_store();
    sync(&server, &store);
    let inbox_id = folder(&store, "INBOX");
    for item in store.page(inbox_id, None, 5_000).unwrap() {
        store.mark_seen(item.id, inbox_id, 1_000).unwrap();
    }
    assert!(COUNT as usize * 8 > LINE_MAX, "une seule ligne passerait");

    sync(&server, &store);

    assert!(
        store.pending_seen(inbox_id).unwrap().is_empty(),
        "des marques n'ont pas pu partir"
    );
    let unread = server
        .mailbox("INBOX")
        .unwrap()
        .messages
        .iter()
        .filter(|it| it.flags.is_empty())
        .count();
    assert_eq!(unread, 0);
}

// --- la veille ------------------------------------------------------------------------------------

#[test]
fn a_burst_of_purges_before_the_idle_starts_does_not_end_the_watch() {
    let config = Config::with_inbox().with_fault(Fault::Interjects {
        command: "IDLE".to_owned(),
        lines: vec!["* 1 EXPUNGE".to_owned(); 200],
    });
    let server = Server::start(config).unwrap();
    let mut client = connect(&server);
    client.examine(b"INBOX").unwrap();

    let tag = client.idle_start().unwrap();
    client.idle_done(&tag).unwrap();
    client
        .examine(b"INBOX")
        .expect("la connexion doit encore servir");
}

#[test]
fn a_connection_that_ends_is_retryable_and_not_a_fault_of_the_protocol() {
    let server = Server::start(Config::with_inbox().with_fault(Fault::CutAfterExecuting {
        command: "EXAMINE".to_owned(),
    }))
    .unwrap();
    let mut client = connect(&server);
    let error = client
        .examine(b"INBOX")
        .expect_err("la connexion est coupée");
    assert!(error.retryable(), "{error:?}");
    assert!(!matches!(error, Error::Malformed { .. }), "{error:?}");
}

// --- ce que le bilan dit d'un passage raté --------------------------------------------------------

#[test]
fn a_pass_that_read_no_folder_does_not_look_like_a_success() {
    // Compte joignable, tous les dossiers fermés : rien n'est entré.
    let boxes = || {
        Config::with_inbox().with_mailboxes(vec![
            Mailbox::new("INBOX", 1_000, numbered(1, |n| n)),
            Mailbox::new("Zone", 3_000, vec![Message::simple(9, "z")]),
        ])
    };
    let closed = |config: Config, name: &str| {
        config.with_fault(Fault::RefusesMailbox {
            name: name.to_owned(),
        })
    };
    let (_dir, store) = empty_store();
    let all = pass(closed(closed(boxes(), "INBOX"), "Zone"), &store);
    assert_eq!(all.unread, 2);
    assert!(all.nothing_read());
    assert!(!all.retryable, "un refus ne se relance pas");

    // Contrôle : un dossier sur deux est un résultat.
    let one = pass(closed(boxes(), "Zone"), &store);
    assert_eq!(one.unread, 1);
    assert!(!one.nothing_read());
    assert!(!pass(boxes(), &store).nothing_read());

    // Une coupure, elle, se relance ; les dossiers jamais atteints comptent comme non relevés.
    let (_dir, store) = empty_store();
    let cut = pass(
        boxes().with_fault(Fault::TruncatedLiteral { uid: 1, sent: 10 }),
        &store,
    );
    assert_eq!(cut.unread, 2);
    assert!(cut.nothing_read() && cut.retryable);
}
