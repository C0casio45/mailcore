//! Un serveur IMAP au certificat inconnu ne reçoit rien : ni `LOGIN`, ni jeton.
//!
//! Le contrôle positif — le même certificat, une fois jugé de confiance, laisse passer — est dans
//! `mailfake::stranger`.

#![allow(clippy::unwrap_used)]

use mailcore::{AuthKind, Security, Server};
use mailfake::stranger::{HOST, Stranger};

fn connect(port: u16, security: Security) -> mailsync::Error {
    let server = Server {
        host: HOST.to_owned(),
        port,
        username: "marie@exemple.invalid".to_owned(),
        auth: AuthKind::Password,
        security,
    };
    mailsync::connect(&server).err().unwrap()
}

#[test]
fn an_unknown_certificate_is_refused_before_a_word() {
    let server = Stranger::start(&[], "* OK [CAPABILITY IMAP4rev1] pret\r\n");
    let refused = connect(server.port(), Security::Tls);
    let seen = server.seen();
    assert!(!seen.accepted, "le certificat a été accepté : {seen:?}");
    // Refusé pour **ça**, et non pour une panne du serveur d'essai.
    let why = format!("{refused:?}");
    assert!(why.contains("InvalidCertificate"), "{why}");
}

#[test]
fn an_unknown_certificate_after_starttls_is_refused_too() {
    let clear = &[
        "* OK [CAPABILITY IMAP4rev1 STARTTLS] pret\r\n",
        "{tag} OK allez-y\r\n",
    ];
    let server = Stranger::start(clear, "");
    let refused = connect(server.port(), Security::StartTls);
    let seen = server.seen();
    assert!(!seen.accepted, "le certificat a été accepté : {seen:?}");
    assert_eq!(seen.clear.len(), 1, "{seen:?}");
    assert!(seen.clear[0].ends_with(" STARTTLS"), "{seen:?}");
    let why = format!("{refused:?}");
    assert!(why.contains("InvalidCertificate"), "{why}");
}
