//! Un point de jeton au certificat inconnu : le secret client et le jeton de rafraîchissement ne
//! partent pas.
//!
//! Le contrôle positif — le même certificat, une fois jugé de confiance, laisse passer — est dans
//! `mailfake::stranger`.

#![allow(clippy::unwrap_used)]

use mailauth::http::post_form_tls;
use mailfake::stranger::{HOST, Stranger};

#[test]
fn an_unknown_certificate_never_receives_the_refresh_token() {
    let server = Stranger::start(&[], "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    let fields = [("refresh_token", "jeton-a-ne-pas-envoyer")];
    let refused = post_form_tls(HOST, server.port(), "/token", &fields);
    let seen = server.seen();
    assert!(!seen.accepted, "le certificat a été accepté : {seen:?}");
    assert!(seen.tunnel.is_empty(), "{seen:?}");
    // Refusé pour **ça**, et non pour une panne du serveur d'essai.
    let why = format!("{:?}", refused.err().unwrap());
    assert!(why.contains("InvalidCertificate"), "{why}");
    assert!(!why.contains("jeton-a-ne-pas-envoyer"), "{why}");
}
