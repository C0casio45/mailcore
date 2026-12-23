//! Le journal d'un déplacement ne nomme ni dossier ni sujet — `docs/PRIVACY.md` §8.
//!
//! **Un seul test dans ce fichier**, et un abonné **global** : la leçon de `tests/secret.rs`.
//! `tracing` met en cache, pour tout le processus, l'intérêt de chaque site d'appel ; un abonné
//! limité à un fil laisse un autre fil du même binaire marquer un site « sans intérêt », et le
//! tampon reste à moitié vide. Le premier jet de ce test vivait dans `deplacement.rs`, à côté de
//! vingt autres : seul, il passait ; avec eux, son contrôle positif est tombé.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use mailcore::store::moves::{Destination, MoveRequest};
use mailcore::{MessageId, Store};
use mailfake::{Config, Mailbox, Message, Server};
use mailsync::client::Client;

/// Un écrivain de journal qui garde tout en mémoire.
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
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    let mut client = Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    let account = store.full_accounts().unwrap()[0].id;
    mailsync::sync_account_over(&mut client, store, account, &mailcore::Progress::new()).unwrap();
}

fn message(store: &Store, subject: &str) -> MessageId {
    (1..=16)
        .map(MessageId)
        .find(|id| {
            store
                .message(*id)
                .unwrap()
                .is_some_and(|it| it.subject == subject)
        })
        .unwrap()
}

#[test]
fn the_journal_names_no_folder_and_no_subject() {
    // Un nom de dossier est écrit par l'utilisateur, un sujet aussi, et la phrase d'un refus du
    // serveur peut citer l'un ou l'autre. Au niveau du journal de la coquille — `info` —, des
    // numéros, et rien d'autre.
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

    let config = Config::with_inbox().with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![
                Message::simple(1, "Sujet-Secret"),
                Message::simple(2, "Autre-Secret"),
            ],
        ),
        Mailbox::new("Dossier-Secret", 3_000, Vec::new()),
    ]);
    let server = Server::start(config).unwrap();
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
    sync(&server, &store);
    let folders = store.folders().unwrap();
    let inbox = folders.iter().find(|it| it.path == "INBOX").unwrap().id;
    let secret = folders
        .iter()
        .find(|it| it.path == "Dossier-Secret")
        .unwrap()
        .id;
    for (subject, to) in [
        ("Sujet-Secret", Destination::Folder(secret)),
        (
            "Autre-Secret",
            Destination::Create("Classement-Secret".to_owned()),
        ),
    ] {
        let messages = [message(&store, subject)];
        let plan = store
            .request_moves(
                &MoveRequest {
                    account,
                    from: Some(inbox),
                    messages: &messages,
                    to,
                    filter: None,
                },
                1_000,
                false,
            )
            .unwrap();
        assert_eq!(plan.staged.len(), 1);
    }
    sync(&server, &store);

    let journal = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    // Le contrôle positif : sans lui, un tampon vide passerait.
    assert!(
        journal.contains("déplacements poussés") && journal.contains("dossier cible créé"),
        "le journal n'a pas capturé la poussée, le test ne prouve rien :\n{journal}"
    );
    assert!(
        !journal.contains("Secret"),
        "un nom ou un sujet est dans le journal :\n{journal}"
    );
    assert!(server.mailbox("Classement-Secret").is_some());
    assert_eq!(server.mailbox("Dossier-Secret").unwrap().messages.len(), 1);
}
