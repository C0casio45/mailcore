//! Le journal d'une moisson refusée ne recopie pas ce que le serveur a écrit — `docs/PRIVACY.md`
//! §8. **Un seul test dans ce fichier**, et un abonné global : voir `deplacement_journal.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::TcpStream;
use std::sync::{Arc, Mutex};

use mailcore::Store;
use mailfake::{Config, Fault, Mailbox, Message, Server};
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

#[test]
fn a_refusal_that_names_the_mailbox_stays_out_of_the_journal() {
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

    let refusal = "[NONEXISTENT] Mailbox doesn't exist: Dossier-Secret".to_owned();
    let server = Server::start(
        Config::with_inbox()
            .with_mailboxes(vec![
                Mailbox::new("Dossier-Secret", 1_000, vec![Message::simple(1, "a")]),
                Mailbox::new("INBOX", 2_000, vec![Message::simple(1, "b")]),
            ])
            .with_fault(Fault::RefusesMailboxSaying {
                name: "Dossier-Secret".to_owned(),
                text: refusal,
            })
            .with_fault(Fault::RefusesFetchOf {
                uid: 1,
                text: "cannot read Dossier-Secret".to_owned(),
            }),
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
    let mut client = Client::greet(TcpStream::connect(server.address()).unwrap()).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    let report =
        mailsync::sync_account_over(&mut client, &store, account, &mailcore::Progress::new())
            .unwrap();

    // Le texte complet reste où l'utilisateur le lit.
    assert!(report.failures[0].contains("Mailbox doesn't exist"));
    let journal = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(!journal.contains("Secret"), "{journal}");
    // Le contrôle positif : l'échec est au journal, avec ce qui permet de le comprendre.
    assert!(
        journal.contains("dossier en échec")
            && journal.contains("NONEXISTENT")
            && journal.contains("corps refusés"),
        "le journal n'a pas capturé les refus, le test ne prouve rien :\n{journal}"
    );
}
