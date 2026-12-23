//! Le dépôt dans « Envoyés » de ce que le facteur a remis, contre `mailfake`.
//!
//! Le résultat se lit **chez le serveur** (`Server::mailbox`) : le relire par une moisson le
//! ferait vérifier par le code même qu'on teste.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;

use mailcore::store::outbox::FILING_REFUSALS;
use mailcore::{AccountId, Filing, FolderKind, OutboxId, SendState, Store};
use mailfake::{Config, Fault, Mailbox, Message, Server};
use mailsync::client::Client;

fn store() -> (tempfile::TempDir, Store, AccountId) {
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
    let store = Store::open(&root).unwrap();
    let account = {
        let writer = store.writer().unwrap();
        let account = writer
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
        account
    };
    (dir, store, account)
}

fn connect(server: &Server) -> Client<TcpStream> {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    let mut client = Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    client
}

fn sync(
    server: &Server,
    store: &Store,
    account: AccountId,
) -> mailsync::Result<mailsync::AccountReport> {
    let mut client = connect(server);
    mailsync::sync_account_over(&mut client, store, account, &mailcore::Progress::new())
}

/// Un message tel que le compositeur l'écrit : des fins de ligne `CRLF`, un `Message-ID`.
fn composed(id: &str, body: &str) -> Vec<u8> {
    format!(
        "From: Marie <marie@exemple.fr>\r\nTo: jean@ailleurs.fr\r\nSubject: Essai\r\n\
         Date: Wed, 09 Dec 2026 15:00:00 +0000\r\nMessage-ID: <{id}>\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}"
    )
    .into_bytes()
}

/// Une ligne partie, dont le blob est `rfc822` et la taille annoncée `size`.
fn sent_line(store: &Store, account: AccountId, rfc822: &[u8], size: u64) -> OutboxId {
    let blob = store.blobs().put(rfc822).unwrap().hash;
    let id = store
        .enqueue(
            account,
            blob,
            "marie@exemple.fr",
            &["jean@ailleurs.fr".to_owned()],
            size,
            1_000,
            None,
        )
        .unwrap();
    store.commit_outgoing(id, SendState::Sent).unwrap();
    id
}

fn sent(store: &Store, account: AccountId, rfc822: &[u8]) -> OutboxId {
    sent_line(store, account, rfc822, rfc822.len() as u64)
}

fn with_sent(messages: Vec<Message>) -> Config {
    Config::with_inbox().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "a")]).with_attribute("\\Inbox"),
        Mailbox::new("Sent", 2_000, messages).with_attribute("\\Sent"),
    ])
}

fn on_server(server: &Server, name: &str) -> Vec<Message> {
    server.mailbox(name).unwrap().messages
}

#[test]
fn a_sent_message_is_filed_once_as_sent_and_the_same_sync_sees_it() {
    let server = Server::start(with_sent(Vec::new())).unwrap();
    let (_dir, store, account) = store();
    let rfc822 = composed("essai.1@exemple.fr", "Bonjour Jean.\r\n");
    let id = sent(&store, account, &rfc822);

    let report = sync(&server, &store, account).unwrap();
    assert_eq!(report.filed.appended, 1);
    let copies = on_server(&server, "Sent");
    assert_eq!(copies.len(), 1);
    assert_eq!(
        copies[0].body, rfc822,
        "la copie est le message parti, octet pour octet"
    );
    assert!(
        copies[0].flags.iter().any(|it| it == "\\Seen"),
        "déjà lue : c'est la nôtre"
    );
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Filed));

    // La moisson du même passage a relu « Envoyés » : la copie est dans la liste locale.
    let folder = store
        .folders()
        .unwrap()
        .into_iter()
        .find(|it| it.kind == FolderKind::Sent)
        .unwrap();
    assert_eq!(store.page(folder.id, None, 10).unwrap().len(), 1);

    // Un second passage ne dépose rien.
    let again = sync(&server, &store, account).unwrap();
    assert_eq!(again.filed, mailsync::sent::Filed::default());
    assert_eq!(on_server(&server, "Sent").len(), 1);
    // Et l'envoi n'a rien vu passer.
    let line = store.outgoing(id).unwrap().unwrap();
    assert_eq!(line.state, SendState::Sent);
    assert!(!line.resendable);
}

#[test]
fn a_copy_already_in_sent_is_found_by_its_message_id_and_not_appended_again() {
    // Ce qu'un `OK` perdu laisse : le serveur a rangé, la ligne attend encore.
    let rfc822 = composed("perdu.2@exemple.fr", "Déjà là.\r\n");
    let already = Message {
        uid: 7,
        flags: vec!["\\Seen".to_owned()],
        modseq: 3,
        body: rfc822.clone(),
    };
    // Un voisin dont l'identifiant **contient** le nôtre sans les chevrons : la recherche est
    // une sous-chaîne, et seuls les chevrons la rendent exacte.
    let neighbour = Message {
        uid: 8,
        flags: Vec::new(),
        modseq: 4,
        body: composed("xperdu.2@exemple.fr", "Voisin.\r\n"),
    };
    let server = Server::start(with_sent(vec![already, neighbour])).unwrap();
    let (_dir, store, account) = store();
    let id = sent(&store, account, &rfc822);

    let report = sync(&server, &store, account).unwrap();
    assert_eq!(report.filed.found, 1);
    assert_eq!(report.filed.appended, 0);
    assert_eq!(on_server(&server, "Sent").len(), 2);
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Filed));
}

#[test]
fn a_neighbour_whose_id_contains_ours_does_not_count_as_our_copy() {
    let neighbour = Message {
        uid: 8,
        flags: Vec::new(),
        modseq: 4,
        body: composed("xessai.3@exemple.fr", "Voisin.\r\n"),
    };
    let server = Server::start(with_sent(vec![neighbour])).unwrap();
    let (_dir, store, account) = store();
    let rfc822 = composed("essai.3@exemple.fr", "Le nôtre.\r\n");
    sent(&store, account, &rfc822);

    let report = sync(&server, &store, account).unwrap();
    assert_eq!(report.filed.appended, 1, "le voisin n'est pas notre copie");
    assert_eq!(on_server(&server, "Sent").len(), 2);
}

#[test]
fn gmail_files_its_own_copy_and_receives_no_append() {
    let server = Server::start(with_sent(Vec::new()).as_gmail()).unwrap();
    let (_dir, store, account) = store();
    let id = sent(&store, account, &composed("gmail.4@exemple.fr", "x\r\n"));

    let report = sync(&server, &store, account).unwrap();
    assert_eq!(report.filed.server, 1);
    assert!(on_server(&server, "Sent").is_empty());
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Server));
}

#[test]
fn without_exactly_one_sent_folder_nothing_is_filed_and_nothing_is_guessed() {
    for mailboxes in [
        vec![Mailbox::new("INBOX", 1_000, Vec::new()).with_attribute("\\Inbox")],
        vec![
            Mailbox::new("INBOX", 1_000, Vec::new()).with_attribute("\\Inbox"),
            Mailbox::new("Sent", 2_000, Vec::new()).with_attribute("\\Sent"),
            Mailbox::new("Envoyés", 3_000, Vec::new()).with_attribute("\\Sent"),
        ],
    ] {
        let server = Server::start(Config::with_inbox().with_mailboxes(mailboxes)).unwrap();
        let (_dir, store, account) = store();
        let id = sent(&store, account, &composed("nulle.5@exemple.fr", "x\r\n"));

        let report = sync(&server, &store, account).unwrap();
        assert_eq!(report.filed.nowhere, 1);
        assert_eq!(store.filing(id).unwrap(), Some(Filing::Nowhere));
        for name in ["Sent", "Envoyés"] {
            if let Some(mailbox) = server.mailbox(name) {
                assert!(mailbox.messages.is_empty(), "{name}");
            }
        }
    }
}

#[test]
fn a_refused_append_is_counted_given_up_at_the_last_refusal_and_never_stops_receiving() {
    let config = with_sent(Vec::new()).with_fault(Fault::RefusesCommand {
        command: "APPEND".to_owned(),
    });
    let server = Server::start(config).unwrap();
    let (_dir, store, account) = store();
    let id = sent(&store, account, &composed("quota.6@exemple.fr", "x\r\n"));

    for round in 1..FILING_REFUSALS {
        let report = sync(&server, &store, account).unwrap();
        assert_eq!(report.filed.refusals, 1, "passage {round}");
        assert_eq!(
            store.filing(id).unwrap(),
            None,
            "abandonnée au passage {round}"
        );
    }
    let last = sync(&server, &store, account).unwrap();
    assert_eq!(last.filed.refusals, 1);
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Refused));
    // Le courrier est arrivé à chaque passage : le refus n'a pas cassé la session.
    let inbox = store
        .folders()
        .unwrap()
        .into_iter()
        .find(|it| it.kind == FolderKind::Inbox)
        .unwrap();
    assert_eq!(store.page(inbox.id, None, 10).unwrap().len(), 1);
    assert!(on_server(&server, "Sent").is_empty());

    let after = sync(&server, &store, account).unwrap();
    assert_eq!(
        after.filed,
        mailsync::sent::Filed::default(),
        "plus rien n'est demandé"
    );
}

#[test]
fn a_line_that_starts_with_a_dot_is_filed_undoubled_and_bare_line_ends_as_they_left() {
    // Le doublement des points est l'affaire de SMTP : déposé, un point reste un point. Les fins de
    // ligne nues, elles, sont parties en `CRLF` — le `DATA` les convertit —, et la copie aussi.
    let rfc822 = composed(
        "points.7@exemple.fr",
        ".\r\n..double\r\n.caché\r\nune ligne nue\nun retour seul\rfin sans retour",
    );
    let as_sent = composed(
        "points.7@exemple.fr",
        ".\r\n..double\r\n.caché\r\nune ligne nue\r\nun retour seul\r\nfin sans retour",
    );
    // La taille en file est celle du blob, ou zéro pour les lignes d'avant la v7.
    for size in [rfc822.len() as u64, 0] {
        let server = Server::start(with_sent(Vec::new())).unwrap();
        let (_dir, store, account) = store();
        let id = sent_line(&store, account, &rfc822, size);
        let before = store.outgoing(id).unwrap().unwrap().blob;

        sync(&server, &store, account).unwrap();
        assert_eq!(on_server(&server, "Sent")[0].body, as_sent);
        assert_eq!(store.filing(id).unwrap(), Some(Filing::Filed));
        // Le message en file n'est pas réécrit : même empreinte, mêmes octets.
        assert_eq!(store.outgoing(id).unwrap().unwrap().blob, before);
        assert_eq!(store.blobs().read(before).unwrap(), rfc822);
    }
}

#[test]
fn an_old_message_whose_size_is_wrong_is_still_never_written_past_what_is_announced() {
    // La conversion allonge le message : elle ne doit pas rouvrir la règle de la taille.
    let head = composed("taille.10@exemple.fr", "une\ndeux");
    let mut longer = head.clone();
    longer.extend_from_slice(b"\nm99 NOOP\n");
    let server = Server::start(with_sent(Vec::new())).unwrap();
    let (_dir, store, account) = store();
    let id = sent_line(&store, account, &longer, head.len() as u64);

    let error = sync(&server, &store, account).unwrap_err();
    assert!(
        matches!(error, mailsync::Error::SizeMismatch { .. }),
        "{error}"
    );
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Refused));
    assert!(on_server(&server, "Sent").is_empty());
}

#[test]
fn a_message_whose_size_is_not_the_announced_one_leaves_nothing_on_the_server() {
    let plain = composed("taille.8@exemple.fr", "Une taille fausse.\r\n");
    // **Le cas qui fait la règle** : un message plus long que l'annonce, dont l'excédent commence
    // par une fin de ligne. Écrit en entier, le serveur lirait les `n` octets annoncés, prendrait
    // le `CRLF` pour la fin de l'`APPEND` — et rangerait un message tronqué —, puis exécuterait
    // la suite comme une commande. D'où la règle : jamais un octet au-delà de l'annonce.
    let head = composed("taille.9@exemple.fr", "fin");
    let mut tail = head.clone();
    tail.extend_from_slice(b"\r\nm99 NOOP\r\n");
    for (label, rfc822, announced) in [
        (
            "plus court que l'annonce",
            plain.clone(),
            plain.len() as u64 + 10,
        ),
        (
            "plus long que l'annonce",
            plain.clone(),
            plain.len() as u64 - 5,
        ),
        ("un excédent qui commence par CRLF", tail, head.len() as u64),
    ] {
        let server = Server::start(with_sent(Vec::new())).unwrap();
        let (_dir, store, account) = store();
        let id = sent_line(&store, account, &rfc822, announced);

        let error = sync(&server, &store, account).unwrap_err();
        assert!(
            matches!(error, mailsync::Error::SizeMismatch { .. }),
            "{label} : {error}"
        );
        assert_eq!(store.filing(id).unwrap(), Some(Filing::Refused), "{label}");
        // Le serveur n'a rien rangé d'un littéral incomplet ; et le passage suivant ne
        // réessaie pas.
        let next = sync(&server, &store, account).unwrap();
        assert_eq!(next.filed, mailsync::sent::Filed::default(), "{label}");
        assert!(on_server(&server, "Sent").is_empty(), "{label}");
    }
}

#[test]
fn a_message_without_a_message_id_is_never_appended() {
    let server = Server::start(with_sent(Vec::new())).unwrap();
    let (_dir, store, account) = store();
    let rfc822 = b"From: marie@exemple.fr\r\nSubject: sans identifiant\r\n\r\nx\r\n".to_vec();
    let id = sent(&store, account, &rfc822);

    let report = sync(&server, &store, account).unwrap();
    assert_eq!(report.filed.appended, 0);
    assert!(on_server(&server, "Sent").is_empty());
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Refused));
}

#[test]
fn a_size_unknown_to_the_queue_is_counted_from_the_blob() {
    let server = Server::start(with_sent(Vec::new())).unwrap();
    let (_dir, store, account) = store();
    let rfc822 = composed("inconnue.9@exemple.fr", "Taille zéro en file.\r\n");
    let id = sent_line(&store, account, &rfc822, 0);

    sync(&server, &store, account).unwrap();
    assert_eq!(on_server(&server, "Sent")[0].body, rfc822);
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Filed));
}

#[test]
fn only_a_sent_line_is_filed() {
    let server = Server::start(with_sent(Vec::new())).unwrap();
    let (_dir, store, account) = store();
    let rfc822 = composed("attente.10@exemple.fr", "x\r\n");
    let blob = store.blobs().put(&rfc822).unwrap().hash;
    for state in [SendState::Queued, SendState::Committing, SendState::Failed] {
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &[],
                rfc822.len() as u64,
                1_000,
                None,
            )
            .unwrap();
        store.commit_outgoing(id, state).unwrap();
    }

    let report = sync(&server, &store, account).unwrap();
    assert_eq!(report.filed, mailsync::sent::Filed::default());
    assert!(on_server(&server, "Sent").is_empty());
}

#[test]
fn a_sent_folder_that_will_not_open_counts_a_refusal_and_never_stops_receiving() {
    let config = with_sent(Vec::new()).with_fault(Fault::RefusesMailbox {
        name: "Sent".to_owned(),
    });
    let server = Server::start(config).unwrap();
    let (_dir, store, account) = store();
    let id = sent(&store, account, &composed("ferme.11@exemple.fr", "x\r\n"));

    for round in 1..FILING_REFUSALS {
        let report = sync(&server, &store, account).unwrap();
        assert_eq!(report.filed.refusals, 1, "passage {round}");
        assert_eq!(store.filing(id).unwrap(), None, "passage {round}");
    }
    sync(&server, &store, account).unwrap();
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Refused));
    // L'`INBOX` a été moissonnée malgré le refus.
    let inbox = store
        .folders()
        .unwrap()
        .into_iter()
        .find(|it| it.kind == FolderKind::Inbox)
        .unwrap();
    assert_eq!(store.page(inbox.id, None, 10).unwrap().len(), 1);
}

#[test]
fn a_message_missing_from_the_disk_counts_a_refusal_and_never_stops_receiving() {
    let server = Server::start(with_sent(Vec::new())).unwrap();
    let (_dir, store, account) = store();
    let id = store
        .enqueue(
            account,
            mailcore::BlobHash::from_bytes([9_u8; 32]),
            "marie@exemple.fr",
            &["jean@ailleurs.fr".to_owned()],
            120,
            1_000,
            None,
        )
        .unwrap();
    store.commit_outgoing(id, SendState::Sent).unwrap();

    for round in 1..FILING_REFUSALS {
        let report = sync(&server, &store, account).unwrap();
        assert_eq!(report.filed.refusals, 1, "passage {round}");
    }
    sync(&server, &store, account).unwrap();
    assert_eq!(store.filing(id).unwrap(), Some(Filing::Refused));
    assert!(on_server(&server, "Sent").is_empty());
}

#[test]
fn nothing_is_written_after_an_append_broken_mid_literal_not_even_a_logout() {
    // `sync_account` déconnecte même après une erreur. Un `LOGOUT` écrit au milieu du littéral
    // devient des octets du message ; s'il comble juste le manque, le serveur range un message
    // terminé par lui. Le manque est essayé à chaque longueur autour de celle de `mN LOGOUT`.
    let rfc822 = composed("coupe.12@exemple.fr", "Coupé.\r\n");
    for missing in 1..=16_u64 {
        let server = Server::start(with_sent(Vec::new())).unwrap();
        let mut client = connect(&server);
        let announced = rfc822.len() as u64 + missing;
        let error = client
            .append(b"Sent", announced, &mut rfc822.as_slice())
            .unwrap_err();
        assert!(
            matches!(error, mailsync::Error::SizeMismatch { .. }),
            "{missing}"
        );
        client.logout();
        assert!(
            client.command("NOOP").is_err(),
            "{missing} : une connexion abandonnée n'écrit plus"
        );
        drop(client);
        assert!(
            on_server(&server, "Sent").is_empty(),
            "manque de {missing} octets"
        );
    }
}

#[test]
fn a_connection_cut_during_the_search_counts_no_refusal() {
    // Une coupure ne dit rien du serveur. Comptée comme un refus, elle faisait abandonner la copie
    // au bout de cinq synchronisations sur un mauvais réseau.
    let (_dir, store, account) = store();
    sent(
        &store,
        account,
        &composed("coupe@exemple.fr", "Bonjour.\r\n"),
    );
    for _ in 0..=mailcore::store::outbox::FILING_REFUSALS {
        let server = Server::start(with_sent(Vec::new()).with_fault(Fault::CutAfterExecuting {
            command: "UID SEARCH".to_owned(),
        }))
        .unwrap();
        let error = sync(&server, &store, account).expect_err("la coupure doit remonter");
        assert!(error.retryable(), "{error:?}");
    }

    let server = Server::start(with_sent(Vec::new())).unwrap();
    let report = sync(&server, &store, account).unwrap();

    assert_eq!(report.filed.appended, 1, "la copie a été abandonnée");
    assert_eq!(on_server(&server, "Sent").len(), 1);
}

#[test]
fn a_mailbox_at_gmail_with_another_submission_server_gets_its_copy() {
    // Gmail ne range que ce qui passe par son propre serveur d'envoi.
    let submit = |store: &Store, account, host: &str| {
        let writer = store.writer().unwrap();
        writer
            .set_submission(
                account,
                Some(&mailcore::Server {
                    host: host.to_owned(),
                    port: 465,
                    username: "marie@exemple.fr".to_owned(),
                    auth: mailcore::AuthKind::Password,
                    security: mailcore::Security::Tls,
                }),
            )
            .unwrap();
        writer.commit().unwrap();
    };
    for (host, appended) in [("smtp.exemple.fr", 1), ("SMTP.gmail.com", 0)] {
        let server = Server::start(with_sent(Vec::new()).as_gmail()).unwrap();
        let (_dir, store, account) = store();
        submit(&store, account, host);
        sent(&store, account, &composed("ailleurs@exemple.fr", "x\r\n"));

        let report = sync(&server, &store, account).unwrap();

        assert_eq!(report.filed.appended, appended, "{host}");
        assert_eq!(report.filed.server, 1 - appended, "{host}");
        assert_eq!(on_server(&server, "Sent").len(), appended, "{host}");
    }
}
