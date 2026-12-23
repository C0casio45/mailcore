//! Les filtres, **contre `mailfake` et un store jetable** — `docs/design-filtres.md`, « Les tests ».
//!
//! Une arrivée se fabrique en redémarrant le faux serveur avec une boîte de plus : le store, lui,
//! reste le même, et c'est lui qui doit savoir ce qui est neuf. La passe est
//! `mailcore::filters::update`, appelée ici comme `maild` l'appelle après une moisson ; la poussée
//! est la synchronisation suivante, comme dans `maild`.
//!
//! Chaque test qui pousse vérifie qu'aucune purge de boîte n'est partie : un filtre ne fait que
//! déplacer, par le chemin de `crates/mailsync/tests/deplacement.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;

use mailcore::filters::{FilterStats, apply_now, count_draft, update};
use mailcore::store::filters::{Condition, Field, FilterId, FilterSpec, Operator};
use mailcore::store::moves::{Destination, MoveRequest, MoveState, MoveTarget};
use mailcore::{AccountId, FolderId, MessageId, Store};
use mailfake::{Config, Mailbox, Message, Server};
use mailsync::client::Client;

// --- le monde ---------------------------------------------------------------------------------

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

fn sync(server: &Server, store: &Store) -> mailsync::AccountReport {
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
    .unwrap()
}

/// Une moisson puis la passe des filtres, comme le job de synchronisation de `maild`.
fn arrive(server: &Server, store: &Store) -> FilterStats {
    sync(server, store);
    update(store, None, 1_000).unwrap()
}

/// Un message reçu : un expéditeur, des destinataires, un sujet.
fn mail(uid: u32, from: &str, to: &str, cc: Option<&str>, subject: &str) -> Message {
    let cc = cc.map(|it| format!("Cc: {it}\r\n")).unwrap_or_default();
    let body = format!(
        "From: {from}\r\nTo: {to}\r\n{cc}Subject: {subject}\r\n\
         Date: Thu, 10 Dec 2026 10:00:00 +0100\r\nMessage-ID: <{subject}.{uid}@exemple.fr>\r\n\
         \r\nBonjour.\r\n"
    );
    Message {
        uid,
        flags: Vec::new(),
        modseq: u64::from(uid),
        body: body.into_bytes(),
    }
}

fn from_boss(uid: u32, subject: &str) -> Message {
    mail(
        uid,
        "Patron <patron@exemple.fr>",
        "marie@exemple.fr",
        None,
        subject,
    )
}

fn from_news(uid: u32, subject: &str) -> Message {
    mail(
        uid,
        "Lettre <lettre@ailleurs.fr>",
        "marie@exemple.fr",
        None,
        subject,
    )
}

/// Un serveur qui annonce `MOVE` : la boîte de réception, des archives, une corbeille.
fn server(inbox: Vec<Message>, archives: Vec<Message>) -> Server {
    server_at(1_000, inbox, archives)
}

fn server_at(validity: u32, inbox: Vec<Message>, archives: Vec<Message>) -> Server {
    Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", validity, inbox),
        Mailbox::new("Archives", 3_000, archives),
        Mailbox::new("Lettres", 4_000, Vec::new()),
        Mailbox::new("Corbeille", 5_000, Vec::new()).with_attribute("\\Trash"),
        Mailbox::new("Indésirables", 6_000, Vec::new()).with_attribute("\\Junk"),
    ]))
    .unwrap()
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
                .unwrap_or_default()
        })
        .collect();
    out.sort();
    out
}

fn message(store: &Store, subject: &str) -> MessageId {
    (1..=64)
        .map(MessageId)
        .find(|id| {
            store
                .message(*id)
                .unwrap()
                .is_some_and(|it| it.subject == subject)
        })
        .unwrap_or_else(|| panic!("« {subject} » doit être dans le store"))
}

fn no_mailbox_purge(server: &Server) {
    let purges: Vec<String> = server
        .commands()
        .into_iter()
        .filter(|it| {
            let word = it.split_whitespace().next().unwrap_or("");
            word.eq_ignore_ascii_case("EXPUNGE") || word.eq_ignore_ascii_case("CLOSE")
        })
        .collect();
    assert!(purges.is_empty(), "une purge de boîte : {purges:?}");
}

fn rule(field: Field, operator: Operator, value: &str) -> Condition {
    Condition {
        field,
        operator,
        value: value.to_owned(),
    }
}

/// Un filtre actif, en « toutes les conditions ».
fn filter(store: &Store, name: &str, conditions: Vec<Condition>, target: &str) -> FilterId {
    store
        .save_filter(
            None,
            &FilterSpec {
                account: account(store),
                name: name.to_owned(),
                enabled: true,
                match_all: true,
                conditions,
                target: folder(store, target),
            },
            1_000,
        )
        .unwrap()
        .id
}

/// Les cibles des déplacements en file, par sujet.
fn queued(store: &Store) -> Vec<(String, MoveTarget)> {
    let mut out: Vec<(String, MoveTarget)> = store
        .all_moves()
        .unwrap()
        .into_iter()
        .filter(|it| it.state != MoveState::Refused)
        .map(|it| {
            let subject = store.message(it.message).unwrap().unwrap().subject;
            (subject, it.target)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

// --- 1 : l'existant ne bouge pas ---------------------------------------------------------------

#[test]
fn mail_already_there_is_never_filtered_and_a_new_filter_does_not_reach_back() {
    let (_dir, store) = empty_store();
    let first = server(vec![from_boss(1, "facture")], Vec::new());
    let stats = arrive(&first, &store);
    assert_eq!(
        stats.started, 1,
        "la boîte de réception n'a pas reçu son repère"
    );
    assert_eq!(stats.staged, 0);

    filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );
    let stats = update(&store, None, 1_000).unwrap();
    assert_eq!(stats.staged, 0, "un filtre neuf a rangé l'existant");
    assert_eq!(listed(&store, "INBOX"), ["facture"]);
    assert!(queued(&store).is_empty());
}

#[test]
fn mail_that_arrived_while_no_filter_was_active_stays_when_one_is_written_later() {
    // Une arrivée sans filtre actif est examinée quand même : sinon, le premier filtre écrit des
    // semaines après la première vue rangerait tout ce qui est arrivé depuis, sans geste.
    let (_dir, store) = empty_store();
    arrive(&server(vec![from_boss(1, "facture")], Vec::new()), &store);
    // Un filtre inactif ne compte pas plus qu'aucun filtre.
    let inactive = store
        .save_filter(
            None,
            &FilterSpec {
                account: account(&store),
                name: "en pause".to_owned(),
                enabled: false,
                match_all: true,
                conditions: vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
                target: folder(&store, "Lettres"),
            },
            1_000,
        )
        .unwrap()
        .id;
    let quiet = server(
        vec![
            from_boss(1, "facture"),
            from_boss(2, "devis"),
            from_news(3, "nouvelles"),
        ],
        Vec::new(),
    );
    let stats = arrive(&quiet, &store);
    assert_eq!(
        stats.examined, 2,
        "les arrivées sans filtre actif ne sont pas examinées"
    );
    assert_eq!(stats.staged, 0);

    filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );
    let mut spec = store.filter(inactive).unwrap().unwrap();
    spec.enabled = true;
    store
        .save_filter(
            Some(inactive),
            &FilterSpec {
                account: spec.account,
                name: spec.name,
                enabled: true,
                match_all: spec.match_all,
                conditions: spec.conditions,
                target: spec.target.unwrap(),
            },
            1_000,
        )
        .unwrap();
    let stats = update(&store, None, 1_000).unwrap();
    assert_eq!(
        stats.staged, 0,
        "un filtre écrit après coup a rangé ce qui était déjà là"
    );
    assert!(queued(&store).is_empty());
    assert_eq!(listed(&store, "INBOX"), ["devis", "facture", "nouvelles"]);

    // Le contrôle inverse : ce qui arrive **après** l'écriture du filtre est bien rangé.
    let later = server(
        vec![
            from_boss(1, "facture"),
            from_boss(2, "devis"),
            from_news(3, "nouvelles"),
            from_boss(4, "relance"),
        ],
        Vec::new(),
    );
    assert_eq!(arrive(&later, &store).staged, 1);
}

#[test]
fn a_first_harvest_cut_halfway_does_not_turn_the_rest_of_the_history_into_arrivals() {
    // Cent cinquante messages, une coupure au cent-vingtième : le premier lot de cent est
    // écrit, le second non. Le repère posé là ferait des cinquante derniers des arrivées.
    let history: Vec<Message> = (1..=150)
        .map(|uid| from_boss(uid, &format!("m{uid}")))
        .collect();
    let (_dir, store) = empty_store();
    let cut = Server::start(
        Config::with_inbox()
            .with_move()
            .with_fault(mailfake::Fault::TruncatedLiteral { uid: 120, sent: 10 })
            .with_mailboxes(vec![
                Mailbox::new("INBOX", 1_000, history.clone()),
                Mailbox::new("Archives", 3_000, Vec::new()),
            ]),
    )
    .unwrap();
    let stream = TcpStream::connect(cut.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    let mut client = Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    // Un dossier coupé se compte dans le bilan, il ne fait pas échouer le compte : la passe
    // des filtres tourne donc derrière, comme dans `maild`.
    let _ = mailsync::sync_account_over(
        &mut client,
        &store,
        account(&store),
        &mailcore::Progress::new(),
    );
    let inbox = folder(&store, "INBOX");
    assert_eq!(
        store.highest_uid(inbox).unwrap(),
        Some(100),
        "le test suppose un premier lot écrit, et pas le second"
    );
    assert_eq!(store.sync_state(inbox).unwrap().synced_at, None);
    filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );
    // Ce que `maild` fait après une moisson dont un compte a échoué : la passe tourne.
    let stats = update(&store, None, 1_000).unwrap();
    assert_eq!(
        stats.started, 0,
        "le repère a été posé sur une moisson coupée"
    );

    let whole = Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, history),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ]))
    .unwrap();
    let stats = arrive(&whole, &store);
    assert_eq!(stats.started, 1);
    assert_eq!(
        stats.staged, 0,
        "le reste de l'historique a été pris pour des arrivées"
    );
    assert!(queued(&store).is_empty());
}

#[test]
fn a_first_sight_with_filters_already_written_still_moves_nothing() {
    // Le cas d'un compte ajouté à un store où des filtres existent déjà : sa première moisson
    // amène tout son historique, et rien ne doit en partir sans un geste.
    let (_dir, store) = empty_store();
    let empty = server(Vec::new(), Vec::new());
    sync(&empty, &store);
    filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );
    let history = server(
        vec![from_boss(1, "facture"), from_boss(2, "devis")],
        Vec::new(),
    );
    let stats = arrive(&history, &store);
    assert_eq!(stats.started, 1);
    assert_eq!(
        stats.staged, 0,
        "l'historique d'un compte a été rangé à sa première vue"
    );
    assert_eq!(listed(&store, "INBOX"), ["devis", "facture"]);
}

// --- 2 : une arrivée part vers sa cible --------------------------------------------------------

#[test]
fn an_arrival_that_matches_goes_to_its_target_and_nothing_is_purged() {
    let (_dir, store) = empty_store();
    arrive(&server(vec![from_boss(1, "facture")], Vec::new()), &store);
    let id = filter(
        &store,
        "lettres",
        vec![rule(Field::From, Operator::EndsWith, "@ailleurs.fr")],
        "Lettres",
    );

    let later = server(
        vec![from_boss(1, "facture"), from_news(2, "nouvelles")],
        Vec::new(),
    );
    let stats = arrive(&later, &store);
    assert_eq!(stats.examined, 1, "seule l'arrivée est examinée");
    assert_eq!(stats.staged, 1);
    assert_eq!(stats.accounts, [account(&store)]);
    // Le message quitte la liste au moment où le filtre le range, avant la poussée.
    assert_eq!(listed(&store, "INBOX"), ["facture"]);

    // La synchronisation suivante pousse, comme le second passage de `maild`.
    let report = sync(&later, &store);
    assert_eq!(report.moved, 1);
    assert_eq!(on_server(&later, "Lettres"), ["nouvelles"]);
    assert_eq!(on_server(&later, "INBOX"), ["facture"]);
    assert_eq!(listed(&store, "Lettres"), ["nouvelles"]);
    no_mailbox_purge(&later);
    assert_eq!(store.filter(id).unwrap().unwrap().moved, 1);

    // Un passage de plus n'examine rien et ne met rien en file : pas de boucle.
    let again = update(&store, None, 1_000).unwrap();
    assert_eq!(again, FilterStats::default());
}

#[test]
fn recipients_are_read_from_to_and_cc() {
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    filter(
        &store,
        "liste",
        vec![rule(
            Field::Recipients,
            Operator::Contains,
            "liste@ailleurs.fr",
        )],
        "Archives",
    );
    let later = server(
        vec![
            mail(
                1,
                "x@ailleurs.fr",
                "marie@exemple.fr",
                Some("Liste <LISTE@ailleurs.fr>"),
                "en-copie",
            ),
            mail(2, "x@ailleurs.fr", "marie@exemple.fr", None, "seule"),
        ],
        Vec::new(),
    );
    let stats = arrive(&later, &store);
    assert_eq!(stats.staged, 1);
    assert_eq!(listed(&store, "INBOX"), ["seule"]);
}

// --- 3 : Gmail, « Tous les messages » avant `INBOX` --------------------------------------------

fn gmail(inbox: Vec<Message>, all: Vec<Message>) -> Server {
    Server::start(
        Config::with_inbox()
            .with_move()
            .as_gmail()
            .with_mailboxes(vec![
                Mailbox::new("INBOX", 1_000, inbox),
                Mailbox::new("[Gmail]/Tous les messages", 2_000, all).with_attribute("\\All"),
                Mailbox::new("Lettres", 4_000, Vec::new()),
            ]),
    )
    .unwrap()
}

#[test]
fn gmail_an_arrival_seen_in_all_mail_first_is_still_filtered_when_it_reaches_the_inbox() {
    let (_dir, store) = empty_store();
    arrive(
        &gmail(vec![from_boss(1, "facture")], vec![from_boss(1, "facture")]),
        &store,
    );
    filter(
        &store,
        "lettres",
        vec![rule(Field::From, Operator::Is, "lettre@ailleurs.fr")],
        "Lettres",
    );

    // Le message arrive entre les deux moissons : « Tous les messages » l'a, `INBOX` pas encore.
    let between = gmail(
        vec![from_boss(1, "facture")],
        vec![from_boss(1, "facture"), from_news(2, "nouvelles")],
    );
    let stats = arrive(&between, &store);
    assert_eq!(stats.staged, 0);

    // Au passage suivant, `INBOX` l'a aussi.
    let after = gmail(
        vec![from_boss(1, "facture"), from_news(2, "nouvelles")],
        vec![from_boss(1, "facture"), from_news(2, "nouvelles")],
    );
    let stats = arrive(&after, &store);
    assert_eq!(
        stats.staged, 1,
        "un message vu d'abord dans « Tous les messages » reste dans la boîte de réception"
    );
    assert_eq!(listed(&store, "INBOX"), ["facture"]);
}

// --- 4 : remis dans la boîte de réception, il y reste ------------------------------------------

#[test]
fn a_message_put_back_in_the_inbox_is_not_moved_again() {
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    filter(
        &store,
        "lettres",
        vec![rule(Field::From, Operator::Is, "lettre@ailleurs.fr")],
        "Lettres",
    );
    let arrived = server(vec![from_news(1, "nouvelles")], Vec::new());
    assert_eq!(arrive(&arrived, &store).staged, 1);
    sync(&arrived, &store);
    assert_eq!(on_server(&arrived, "Lettres"), ["nouvelles"]);

    // L'utilisateur le remet dans la boîte de réception : les mêmes octets, un UID neuf,
    // au-dessus du repère.
    let moved = arrived.mailbox("Lettres").unwrap().messages[0].clone();
    let back = server(vec![Message { uid: 7, ..moved }], Vec::new());
    let stats = arrive(&back, &store);
    assert_eq!(
        stats.staged, 0,
        "un message remis à la main a été rangé de nouveau"
    );
    assert_eq!(listed(&store, "INBOX"), ["nouvelles"]);
}

#[test]
fn a_message_the_user_moves_into_the_inbox_stays_there() {
    // Arrivé dans un autre dossier après la version 20, son drapeau est à 0 ; ramené dans la
    // boîte de réception par un geste, sa copie neuve est au-dessus du repère. Sans le drapeau
    // posé par le geste, le filtre le rangerait aussitôt ailleurs.
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    filter(
        &store,
        "lettres",
        vec![rule(Field::From, Operator::Is, "lettre@ailleurs.fr")],
        "Lettres",
    );
    let archived = server(Vec::new(), vec![from_news(1, "nouvelles")]);
    arrive(&archived, &store);
    let messages = [message(&store, "nouvelles")];
    store
        .request_moves(
            &MoveRequest {
                account: account(&store),
                from: Some(folder(&store, "Archives")),
                messages: &messages,
                to: Destination::Folder(folder(&store, "INBOX")),
                filter: None,
            },
            1_000,
            false,
        )
        .unwrap();
    assert_eq!(sync(&archived, &store).moved, 1);
    assert_eq!(on_server(&archived, "INBOX"), ["nouvelles"]);

    let stats = arrive(&archived, &store);
    assert_eq!(
        stats.staged, 0,
        "un message ramené à la main a été rangé ailleurs"
    );
    assert_eq!(listed(&store, "INBOX"), ["nouvelles"]);
}

// --- 5 : une renumérotation ne refiltre que les vraies arrivées --------------------------------

#[test]
fn a_renumbered_inbox_filters_only_what_truly_arrived() {
    // Le repère était à 5 ; renuméroté, le dossier redonne 1 et 2. Un repère gardé sous une
    // autre validité sauterait l'arrivée, qui a un UID plus petit que lui.
    let (_dir, store) = empty_store();
    arrive(&server(vec![from_boss(5, "facture")], Vec::new()), &store);
    filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );
    // Les mêmes octets sous un numéro neuf : c'est le même message pour le store.
    let renumbered = server_at(
        2_000,
        vec![
            Message {
                uid: 1,
                ..from_boss(5, "facture")
            },
            from_boss(2, "devis"),
        ],
        Vec::new(),
    );
    let stats = arrive(&renumbered, &store);
    assert_eq!(stats.staged, 1, "seule l'arrivée part");
    assert_eq!(listed(&store, "INBOX"), ["facture"]);
}

// --- 6 : le premier qui correspond gagne -------------------------------------------------------

#[test]
fn the_first_matching_filter_wins_and_a_disabled_one_does_not_count() {
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    let off = filter(
        &store,
        "inactif",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Lettres",
    );
    let mut spec = FilterSpec {
        account: account(&store),
        name: "inactif".to_owned(),
        enabled: false,
        match_all: true,
        conditions: vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        target: folder(&store, "Lettres"),
    };
    store.save_filter(Some(off), &spec, 1_000).unwrap();
    filter(
        &store,
        "devis",
        vec![rule(Field::Subject, Operator::Contains, "DEVIS")],
        "Archives",
    );
    filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Lettres",
    );
    arrive(
        &server(vec![from_boss(1, "Devis signé")], Vec::new()),
        &store,
    );
    let archives = folder(&store, "Archives");
    assert_eq!(
        queued(&store),
        [("Devis signé".to_owned(), MoveTarget::Folder(archives))]
    );

    // L'ordre se change, et c'est lui qui décide : « patron » passe en tête.
    spec.enabled = true;
    store.save_filter(Some(off), &spec, 1_000).unwrap();
    let ids: Vec<FilterId> = store
        .filters(None)
        .unwrap()
        .iter()
        .map(|it| it.id)
        .collect();
    let (inactive, devis, boss) = (ids[0], ids[1], ids[2]);
    store
        .reorder_filters(account(&store), &[boss, devis, inactive])
        .unwrap();
    arrive(
        &server(
            vec![from_boss(1, "Devis signé"), from_boss(2, "Devis refait")],
            Vec::new(),
        ),
        &store,
    );
    let lettres = folder(&store, "Lettres");
    assert!(
        queued(&store).contains(&("Devis refait".to_owned(), MoveTarget::Folder(lettres))),
        "{:?}",
        queued(&store)
    );
    // Un ordre qui oublie un filtre est refusé : un client à la liste ancienne n'en perd pas.
    assert!(
        store
            .reorder_filters(account(&store), &[boss, devis])
            .is_err()
    );
}

// --- 9 : une cible refusée laisse le message visible -------------------------------------------

#[test]
fn a_target_the_server_refuses_leaves_the_message_visible_and_the_refusal_reads_on_the_filter() {
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    let id = filter(
        &store,
        "lettres",
        vec![rule(Field::From, Operator::Is, "lettre@ailleurs.fr")],
        "Lettres",
    );
    // « Lettres » a été supprimé chez le serveur : il n'est plus dans le `LIST`.
    let without = Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, vec![from_news(1, "nouvelles")]),
        Mailbox::new("Archives", 3_000, Vec::new()),
    ]))
    .unwrap();
    assert_eq!(arrive(&without, &store).staged, 1);
    sync(&without, &store);

    assert_eq!(
        listed(&store, "INBOX"),
        ["nouvelles"],
        "un filtre cassé fait disparaître le courrier qui arrive"
    );
    let refusals = store.filter_refusals(id).unwrap();
    assert_eq!(refusals.len(), 1);
    assert!(refusals[0].1.is_some(), "le refus n'a pas de phrase");
    assert_eq!(on_server(&without, "INBOX"), ["nouvelles"]);
    no_mailbox_purge(&without);
}

// --- 10 : un déplacement demandé à la main garde sa cible --------------------------------------

#[test]
fn a_message_already_promised_to_a_manual_move_keeps_its_target() {
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    filter(
        &store,
        "lettres",
        vec![rule(Field::From, Operator::Is, "lettre@ailleurs.fr")],
        "Lettres",
    );
    let arrived = server(vec![from_news(1, "nouvelles")], Vec::new());
    sync(&arrived, &store);
    // Le geste arrive avant la passe.
    let messages = [message(&store, "nouvelles")];
    store
        .request_moves(
            &MoveRequest {
                account: account(&store),
                from: Some(folder(&store, "INBOX")),
                messages: &messages,
                to: Destination::Trash,
                filter: None,
            },
            1_000,
            false,
        )
        .unwrap();
    let stats = update(&store, None, 1_000).unwrap();
    assert_eq!(stats.staged, 0);
    assert_eq!(
        queued(&store),
        [(
            "nouvelles".to_owned(),
            MoveTarget::Folder(folder(&store, "Corbeille"))
        )],
        "le filtre a remplacé la cible d'un geste"
    );
}

// --- l'application à la main -------------------------------------------------------------------

#[test]
fn apply_now_counts_first_then_moves_what_is_already_there() {
    let (_dir, store) = empty_store();
    let world = server(
        vec![
            from_boss(1, "facture"),
            from_boss(2, "devis"),
            from_news(3, "nouvelles"),
        ],
        Vec::new(),
    );
    arrive(&world, &store);
    let id = filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );

    let preview = apply_now(&store, id, true, 1_000, &mailcore::Progress::new()).unwrap();
    assert_eq!(preview.matched, 2);
    assert_eq!(preview.staged, 2);
    assert!(queued(&store).is_empty(), "l'essai à blanc a écrit");
    assert_eq!(listed(&store, "INBOX"), ["devis", "facture", "nouvelles"]);

    let done = apply_now(&store, id, false, 1_000, &mailcore::Progress::new()).unwrap();
    assert_eq!(done.staged, 2);
    assert_eq!(listed(&store, "INBOX"), ["nouvelles"]);
    sync(&world, &store);
    assert_eq!(on_server(&world, "Archives"), ["devis", "facture"]);
    no_mailbox_purge(&world);
    assert_eq!(store.filter(id).unwrap().unwrap().moved, 2);
}

#[test]
fn a_draft_is_counted_like_the_same_filter_once_written_and_nothing_is_written() {
    // Le comptage d'un brouillon dit « combien » avant que le filtre n'existe : il doit dire ce
    // que l'essai à blanc du filtre écrit dirait, et ne rien écrire.
    let (_dir, store) = empty_store();
    arrive(
        &server(
            vec![
                from_boss(1, "facture"),
                from_boss(2, "devis"),
                from_news(3, "nouvelles"),
            ],
            Vec::new(),
        ),
        &store,
    );
    let spec = FilterSpec {
        account: account(&store),
        name: "patron".to_owned(),
        enabled: true,
        match_all: true,
        conditions: vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        target: folder(&store, "Archives"),
    };
    let counted = count_draft(&store, &spec, 1_000, &mailcore::Progress::new()).unwrap();
    assert_eq!((counted.matched, counted.staged), (2, 2));
    assert!(
        store.filters(None).unwrap().is_empty(),
        "un comptage a écrit un filtre"
    );
    assert!(queued(&store).is_empty(), "un comptage a mis en file");
    assert_eq!(listed(&store, "INBOX"), ["devis", "facture", "nouvelles"]);

    let id = store.save_filter(None, &spec, 1_000).unwrap().id;
    let tried = apply_now(&store, id, true, 1_000, &mailcore::Progress::new()).unwrap();
    assert_eq!(
        (tried.matched, tried.staged, tried.refused.len()),
        (counted.matched, counted.staged, counted.refused.len())
    );

    // Un brouillon que l'écriture refuserait n'est pas compté : même refus, même phrase.
    for (target, phrase) in [
        ("Corbeille", "corbeille"),
        ("Indésirables", "indésirables"),
        ("INBOX", "boîte de réception"),
    ] {
        let refused = FilterSpec {
            target: folder(&store, target),
            ..spec.clone()
        };
        let error = count_draft(&store, &refused, 1_000, &mailcore::Progress::new()).unwrap_err();
        assert!(error.to_string().contains(phrase), "{error}");
    }
    let empty = FilterSpec {
        conditions: Vec::new(),
        ..spec
    };
    assert!(count_draft(&store, &empty, 1_000, &mailcore::Progress::new()).is_err());
}

#[test]
fn a_cancelled_application_writes_nothing() {
    // L'application est un job : l'annuler doit laisser la boîte comme elle était, la mise en
    // file n'ayant lieu qu'après le dernier lot.
    let (_dir, store) = empty_store();
    let world = server(
        vec![from_boss(1, "facture"), from_boss(2, "devis")],
        Vec::new(),
    );
    arrive(&world, &store);
    let id = filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );
    let progress = mailcore::Progress::new();
    progress.cancel();
    let applied = apply_now(&store, id, false, 1_000, &progress).unwrap();
    assert_eq!(applied.staged, 0);
    assert!(
        queued(&store).is_empty(),
        "une application annulée a mis en file"
    );
    assert_eq!(listed(&store, "INBOX"), ["devis", "facture"]);
    assert_eq!(store.filter(id).unwrap().unwrap().moved, 0);
    // Le contrôle inverse : la même, non annulée, met en file les deux.
    let applied = apply_now(&store, id, false, 1_000, &mailcore::Progress::new()).unwrap();
    assert_eq!(applied.staged, 2);
}

// --- les règles d'écriture ---------------------------------------------------------------------

#[test]
fn a_filter_is_refused_without_conditions_with_an_empty_value_or_a_foreign_target() {
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    let good = FilterSpec {
        account: account(&store),
        name: "x".to_owned(),
        enabled: true,
        match_all: true,
        conditions: vec![rule(Field::From, Operator::Is, "a@b.fr")],
        target: folder(&store, "Archives"),
    };
    let refused = |spec: FilterSpec| {
        matches!(
            store.save_filter(None, &spec, 1_000),
            Err(mailcore::Error::FilterRefused { .. })
        )
    };
    assert!(refused(FilterSpec {
        conditions: Vec::new(),
        ..good.clone()
    }));
    assert!(refused(FilterSpec {
        conditions: vec![rule(Field::From, Operator::Is, "   ")],
        ..good.clone()
    }));
    assert!(refused(FilterSpec {
        name: " ".to_owned(),
        ..good.clone()
    }));
    // La boîte de réception, et ce que le fournisseur vide : un filtre ne supprime jamais.
    for target in ["INBOX", "Corbeille", "Indésirables"] {
        assert!(
            refused(FilterSpec {
                target: folder(&store, target),
                ..good.clone()
            }),
            "{target} accepté en cible"
        );
    }
    assert!(refused(FilterSpec {
        account: AccountId(99),
        ..good.clone()
    }));
    assert!(refused(FilterSpec {
        conditions: vec![rule(Field::Subject, Operator::Contains, "a\nb")],
        ..good.clone()
    }));
    // Le contrôle inverse : la règle bien formée passe, valeur nettoyée.
    let saved = store.save_filter(None, &good, 1_000).unwrap();
    assert_eq!(saved.conditions[0].value, "a@b.fr");
    assert!(store.filters(None).unwrap().len() == 1);
}

// --- une cible dont le rôle change après l'écriture du filtre ----------------------------------

/// Le même serveur, où « Archives » est devenue `attribute` dans le webmail.
fn archives_became(attribute: &str, inbox: Vec<Message>) -> Server {
    Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, inbox),
        Mailbox::new("Archives", 3_000, Vec::new()).with_attribute(attribute),
        Mailbox::new("Lettres", 4_000, Vec::new()),
    ]))
    .unwrap()
}

#[test]
fn a_target_that_became_the_trash_or_junk_receives_nothing_and_the_filter_says_why() {
    // La cible est vérifiée à l'écriture du filtre ; le rôle d'un dossier, lui, est relu à chaque
    // découverte. Y ranger encore serait supprimer à terme, sur la foi d'un `From`.
    for (attribute, word) in [("\\Trash", "corbeille"), ("\\Junk", "indésirables")] {
        let (_dir, store) = empty_store();
        arrive(&server(vec![from_boss(1, "facture")], Vec::new()), &store);
        let id = filter(
            &store,
            "patron",
            vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
            "Archives",
        );

        let changed = archives_became(
            attribute,
            vec![from_boss(1, "facture"), from_boss(2, "devis")],
        );
        let stats = arrive(&changed, &store);

        assert_eq!(stats.staged, 0, "{attribute} : le filtre range encore");
        assert_eq!(stats.refused, 1);
        assert!(queued(&store).is_empty());
        assert_eq!(listed(&store, "INBOX"), ["devis", "facture"]);
        let said = store.filter(id).unwrap().unwrap();
        assert_eq!(said.refused, 1);
        assert!(
            said.last_refusal.as_deref().unwrap().contains(word),
            "{said:?}"
        );

        // À la main non plus : c'est le même filtre, et la même règle.
        let applied = apply_now(&store, id, false, 1_000, &mailcore::Progress::new()).unwrap();
        assert_eq!((applied.staged, applied.refused.len()), (0, 2));
        assert!(queued(&store).is_empty());
    }
}

#[test]
fn a_filtered_move_already_queued_is_refused_when_its_target_became_the_trash() {
    // Entre la passe qui met en file et la synchronisation qui pousse, le rôle a changé : la
    // découverte du second passage le sait, et la poussée vient juste après.
    let (_dir, store) = empty_store();
    arrive(&server(Vec::new(), Vec::new()), &store);
    let id = filter(
        &store,
        "patron",
        vec![rule(Field::From, Operator::Is, "patron@exemple.fr")],
        "Archives",
    );
    arrive(&server(vec![from_boss(1, "devis")], Vec::new()), &store);
    assert_eq!(queued(&store).len(), 1, "le filtre n'a rien mis en file");

    let changed = archives_became("\\Trash", vec![from_boss(1, "devis")]);
    sync(&changed, &store);

    assert_eq!(
        on_server(&changed, "INBOX"),
        ["devis"],
        "parti à la corbeille"
    );
    assert!(on_server(&changed, "Archives").is_empty());
    let refusals = store.filter_refusals(id).unwrap();
    assert_eq!(refusals.len(), 1, "le filtre ne dit rien");
    assert!(refusals[0].1.as_deref().unwrap().contains("corbeille"));
    assert_eq!(listed(&store, "INBOX"), ["devis"]);

    // Le contrôle inverse : un **geste** vers la corbeille passe, lui.
    store
        .request_moves(
            &MoveRequest {
                account: account(&store),
                from: Some(folder(&store, "INBOX")),
                messages: &[message(&store, "devis")],
                to: Destination::Folder(folder(&store, "Archives")),
                filter: None,
            },
            1_000,
            false,
        )
        .unwrap();
    sync(&changed, &store);
    assert_eq!(on_server(&changed, "Archives"), ["devis"]);
    no_mailbox_purge(&changed);
}
