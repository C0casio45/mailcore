//! Un serveur d'envoi au certificat inconnu : ni mot de passe, ni message, ni même un `EHLO`. Et
//! l'utilisateur lit que c'est le chiffrement, pas le réseau.
//!
//! Le contrôle positif — le même certificat, une fois jugé de confiance, laisse passer — est dans
//! `mailfake::stranger`.

#![allow(clippy::unwrap_used)]

use std::net::TcpListener;

use mailcore::{AccountKind, AuthKind, Security, SendState, Server, Store};
use mailfake::stranger::{HOST, Stranger};
use mailsmtp::client::{Credential, Stage};
use mailsmtp::queue::{Outcome, deliver_one};
use mailsmtp::submit::Submitter;

fn server(port: u16, security: Security) -> Server {
    Server {
        host: HOST.to_owned(),
        port,
        username: "marie@exemple.invalid".to_owned(),
        auth: AuthKind::Password,
        security,
    }
}

fn connect(port: u16, security: Security) -> mailsmtp::Error {
    mailsmtp::tls::connect(&server(port, security))
        .err()
        .unwrap()
}

/// L'erreur dit que **le certificat** est refusé, pas que le réseau a lâché.
fn assert_refused(error: &mailsmtp::Error) {
    assert!(
        matches!(error, mailsmtp::Error::Tls { reason } if reason.contains("certificate")),
        "{error:?}"
    );
    assert!(!error.may_have_been_sent());
}

/// Un serveur qui prend la connexion, dit `clear` s'il y a lieu, et raccroche à la poignée de main.
fn hangs_up(clear: &'static [&'static str]) -> (u16, std::thread::JoinHandle<()>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let served = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut out = stream.try_clone().unwrap();
        let mut lines = BufReader::with_capacity(1, stream);
        for (rank, reply) in clear.iter().enumerate() {
            if rank > 0 {
                lines.read_line(&mut String::new()).unwrap();
            }
            out.write_all(reply.as_bytes()).unwrap();
        }
    });
    (port, served)
}

const CLEAR: &[&str] = &[
    "220 pret\r\n",
    "250-x\r\n250 STARTTLS\r\n",
    "220 allez-y\r\n",
];

#[test]
fn an_unknown_certificate_is_refused_before_a_word() {
    let server = Stranger::start(&[], "220 pret\r\n");
    let refused = connect(server.port(), Security::Tls);
    let seen = server.seen();
    assert!(!seen.accepted, "le certificat a été accepté : {seen:?}");
    // Refusé pour **ça**, et non pour une panne du serveur d'essai.
    assert_refused(&refused);
}

#[test]
fn an_unknown_certificate_after_starttls_is_refused_too() {
    let server = Stranger::start(CLEAR, "");
    let refused = connect(server.port(), Security::StartTls);
    let seen = server.seen();
    assert!(!seen.accepted, "le certificat a été accepté : {seen:?}");
    assert_eq!(seen.clear, ["EHLO exemple.invalid", "STARTTLS"]);
    assert_refused(&refused);
}

/// Le contrôle inverse : un serveur qui raccroche n'est pas un certificat refusé.
#[test]
fn a_cut_during_the_handshake_is_an_outage() {
    for (security, clear, at) in [
        (Security::Tls, &[][..], Stage::Greeting),
        (Security::StartTls, CLEAR, Stage::StartTls),
    ] {
        let (port, served) = hangs_up(clear);
        let cut = connect(port, security);
        served.join().unwrap();
        assert!(
            matches!(&cut, mailsmtp::Error::Network { stage, .. } if *stage == at),
            "{cut:?}"
        );
    }
}

/// Ce que la file garde d'une remise vers ce port : l'état de la ligne, et la phrase.
fn left_by(port: u16) -> (SendState, String) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
    let account = {
        let writer = store.writer().unwrap();
        let id = writer
            .upsert_account(AccountKind::Imap.as_str(), "compte")
            .unwrap();
        writer.commit().unwrap();
        id
    };
    let raw = b"From: marie@exemple.invalid\r\n\r\ncorps\r\n";
    let blob = store.blobs().put(raw).unwrap().hash;
    let to = ["jean@exemple.invalid".to_owned()];
    let id = store
        .enqueue(account, blob, "marie@exemple.invalid", &to, 40, 1_000, None)
        .unwrap();
    let job = store.outgoing(id).unwrap().unwrap();
    let server = server(port, Security::Tls);
    let mut transport = Submitter::new(&server, Credential::Password("mot-de-passe"));
    let outcome = deliver_one(&store, &mut transport, &job, 2_000).unwrap();
    assert_eq!(outcome, Outcome::Deferred);
    let line = store.outgoing(id).unwrap().unwrap();
    (line.state, line.last_error.unwrap())
}

/// Les deux restent en file ; seule la phrase change, et chacune envoie chercher au bon endroit.
#[test]
fn a_refused_certificate_and_a_cut_each_have_their_own_words() {
    let stranger = Stranger::start(&[], "220 pret\r\n");
    let (state, said) = left_by(stranger.port());
    assert_eq!(state, SendState::Queued);
    assert!(said.starts_with("La connexion chiffrée"), "{said}");
    assert!(said.contains("vérifiez le serveur d'envoi"), "{said}");
    assert!(!stranger.seen().accepted);

    let (port, served) = hangs_up(&[]);
    let (state, said) = left_by(port);
    served.join().unwrap();
    assert_eq!(state, SendState::Queued);
    assert!(said.contains("n'a pas pu être joint"), "{said}");
    assert!(!said.contains("vérifiez le serveur"), "{said}");
}
