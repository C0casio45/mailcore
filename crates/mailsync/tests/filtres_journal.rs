//! Le journal d'une passe de filtres ne porte que des nombres — `docs/PRIVACY.md` §8.
//!
//! La valeur d'une condition est une adresse ou un nom, le dossier cible a le nom que
//! l'utilisateur lui a donné. **Un seul test dans ce fichier**, et un abonné global : la leçon de
//! `deplacement_journal.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use mailcore::store::filters::{Condition, Field, FilterSpec, Operator};
use mailcore::{FolderId, Store};
use mailfake::{Config, Mailbox, Message, Server};
use mailsync::client::Client;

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

fn sync(server: &Server, store: &Store) {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut client = Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    let account = store.full_accounts().unwrap()[0].id;
    mailsync::sync_account_over(&mut client, store, account, &mailcore::Progress::new()).unwrap();
}

fn secret_mail(uid: u32, subject: &str) -> Message {
    let body = format!(
        "From: Nom-Secret <expediteur-secret@exemple.fr>\r\nTo: marie@exemple.fr\r\n\
         Cc: copie-secrete@exemple.fr\r\nSubject: {subject}\r\n\
         Date: Thu, 10 Dec 2026 10:00:00 +0100\r\nMessage-ID: <{uid}.journal@exemple.fr>\r\n\
         \r\nBonjour.\r\n"
    );
    Message {
        uid,
        flags: Vec::new(),
        modseq: u64::from(uid),
        body: body.into_bytes(),
    }
}

fn world(inbox: Vec<Message>) -> Server {
    Server::start(Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, inbox),
        Mailbox::new("Dossier-Secret", 3_000, Vec::new()),
    ]))
    .unwrap()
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

#[test]
fn a_filter_pass_logs_numbers_and_no_value_folder_or_subject() {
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
    sync(&world(vec![secret_mail(1, "Ancien-Secret")]), &store);
    mailcore::filters::update(&store, None, 1_000).unwrap();
    let conditions = [
        (Field::From, Operator::Contains, "Nom-Secret"),
        (Field::Recipients, Operator::Is, "copie-secrete@exemple.fr"),
        (Field::Subject, Operator::Contains, "Sujet-Secret"),
    ];
    let id = store
        .save_filter(
            None,
            &FilterSpec {
                account,
                name: "Filtre-Secret".to_owned(),
                enabled: true,
                match_all: true,
                conditions: conditions
                    .iter()
                    .map(|(field, operator, value)| Condition {
                        field: *field,
                        operator: *operator,
                        value: (*value).to_owned(),
                    })
                    .collect(),
                target: folder(&store, "Dossier-Secret"),
                after_read: None,
            },
            1_000,
        )
        .unwrap()
        .id;

    // Une arrivée rangée, poussée ; puis l'ancien, rangé à la main.
    let later = world(vec![
        secret_mail(1, "Ancien-Secret"),
        secret_mail(2, "Sujet-Secret"),
    ]);
    sync(&later, &store);
    let stats = mailcore::filters::update(&store, None, 1_000).unwrap();
    assert_eq!(stats.staged, 1);
    sync(&later, &store);
    let mut by_hand = store.filter(id).unwrap().unwrap();
    by_hand.conditions.truncate(2);
    store
        .save_filter(
            Some(id),
            &FilterSpec {
                account,
                name: by_hand.name,
                enabled: true,
                match_all: true,
                conditions: by_hand.conditions,
                target: folder(&store, "Dossier-Secret"),
                after_read: None,
            },
            1_000,
        )
        .unwrap();
    // Le comptage d'un brouillon, avec les mêmes valeurs, avant l'application.
    let draft = store.filter(id).unwrap().unwrap();
    let counted = mailcore::filters::count_draft(
        &store,
        &FilterSpec {
            account,
            name: draft.name,
            enabled: true,
            match_all: true,
            conditions: draft.conditions,
            target: folder(&store, "Dossier-Secret"),
            after_read: None,
        },
        1_000,
        &mailcore::Progress::new(),
    )
    .unwrap();
    assert_eq!(counted.matched, 1);
    let applied =
        mailcore::filters::apply_now(&store, id, false, 1_000, &mailcore::Progress::new()).unwrap();
    assert_eq!(applied.staged, 1);
    sync(&later, &store);
    assert_eq!(later.mailbox("Dossier-Secret").unwrap().messages.len(), 2);

    let journal = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    // Le contrôle positif : sans lui, un tampon vide passerait.
    assert!(
        journal.contains("filtres appliqués")
            && journal.contains("filtre appliqué à la main")
            && journal.contains("déplacements poussés"),
        "le journal n'a pas capturé la passe, le test ne prouve rien :\n{journal}"
    );
    for word in ["Secret", "secret", "Secrete", "secrete"] {
        assert!(
            !journal.contains(word),
            "« {word} » est dans le journal :\n{journal}"
        );
    }
}
