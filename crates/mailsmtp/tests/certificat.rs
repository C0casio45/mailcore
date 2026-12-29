//! Un serveur d'envoi au certificat inconnu : ni mot de passe, ni message, ni même un `EHLO`.
//!
//! Le contrôle positif — le même certificat, une fois jugé de confiance, laisse passer — est dans
//! `mailfake::stranger`.

#![allow(clippy::unwrap_used)]

use mailcore::{AuthKind, Security, Server};
use mailfake::stranger::{HOST, Stranger};

fn connect(port: u16, security: Security) -> mailsmtp::Error {
    let server = Server {
        host: HOST.to_owned(),
        port,
        username: "marie@exemple.invalid".to_owned(),
        auth: AuthKind::Password,
        security,
    };
    mailsmtp::tls::connect(&server).err().unwrap()
}

#[test]
fn an_unknown_certificate_is_refused_before_a_word() {
    let server = Stranger::start(&[], "220 pret\r\n");
    let refused = connect(server.port(), Security::Tls);
    let seen = server.seen();
    assert!(!seen.accepted, "le certificat a été accepté : {seen:?}");
    // Refusé pour **ça**, et non pour une panne du serveur d'essai.
    let why = format!("{refused:?}");
    assert!(why.contains("InvalidCertificate"), "{why}");
    assert!(!refused.may_have_been_sent());
}

#[test]
fn an_unknown_certificate_after_starttls_is_refused_too() {
    let clear = &[
        "220 pret\r\n",
        "250-x\r\n250 STARTTLS\r\n",
        "220 allez-y\r\n",
    ];
    let server = Stranger::start(clear, "");
    let refused = connect(server.port(), Security::StartTls);
    let seen = server.seen();
    assert!(!seen.accepted, "le certificat a été accepté : {seen:?}");
    assert_eq!(seen.clear, ["EHLO exemple.invalid", "STARTTLS"]);
    let why = format!("{refused:?}");
    assert!(why.contains("InvalidCertificate"), "{why}");
}
