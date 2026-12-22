//! Un JSON qui en cache un autre, cent fois de suite, ne tue aucun de nos lecteurs.
//!
//! `serde_json` borne la profondeur d'un document à 128. Avant la 1.0.157, une clé privée de sa
//! feature `raw_value` faisait relire le texte d'une chaîne comme un nouveau document, avec un
//! compteur remis à zéro : quelques dizaines de kilo-octets débordaient la pile, et le processus
//! mourait sans qu'aucun `catch_unwind` n'y puisse rien (RUSTSEC-2026-0650).
//!
//! **Ces tests vivent ici et pas dans `mailapi` ni `mailauth`** : c'est `axum` qui active
//! `raw_value`, et `cargo test -p mailapi` compile `serde_json` sans. Ils y passeraient avec la
//! version fautive. [`the_hidden_key_is_active_in_this_build`] vérifie qu'on teste bien la bonne.
//!
//! Un débordement de pile emporte tout le binaire de test : chaque lecture tourne donc dans un
//! processus enfant, ce même binaire relancé sur un seul test.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpListener;

/// Pose dans l'enfant la lecture à faire ; absente, le test est le parent.
const INNER: &str = "MAILCORE_TEST_JSON_PROFOND";

/// Un document de `layers` documents cachés l'un dans l'autre, chacun sous la borne de profondeur.
fn trap(layers: usize) -> String {
    let mut nested = "1".to_owned();
    for _ in 0..layers {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
            .replace('\\', "\\u005c")
            .replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    nested
}

/// Lance `read` dans un enfant, et exige qu'il finisse normalement.
///
/// La pile de l'enfant est celle d'un fil ordinaire — 2 Mio —, posée ici pour que le test ne
/// dépende ni du système ni de `RUST_MIN_STACK`.
fn survives(test: &str, read: fn()) {
    if std::env::var_os(INNER).is_some() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(read)
            .unwrap()
            .join()
            .unwrap();
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(INNER, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "l'enfant est mort ({}) : {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    // Un nom de test mal recopié n'en lancerait aucun, et l'enfant sortirait content.
    assert!(said.contains("1 passed"), "rien n'a tourné : {said}");
}

/// Le témoin : sans la feature `raw_value`, la clé serait une clé comme une autre, et les tests de
/// ce fichier ne diraient rien.
#[test]
fn the_hidden_key_is_active_in_this_build() {
    let read: serde_json::Value = serde_json::from_str(&trap(1)).unwrap();
    assert!(read.is_array(), "la clé cachée n'est plus dépliée : {read}");
}

/// La réponse d'un point de jeton OAuth2 vient du réseau, et se lit sans que personne n'ait de
/// jeton chez nous. 256 Kio est ce que `mailauth::http` accepte d'en lire.
#[test]
fn an_oauth_answer_cannot_overflow_the_stack() {
    survives("an_oauth_answer_cannot_overflow_the_stack", || {
        let mut layers = 1;
        while trap(layers + 10).len() <= 256 * 1024 {
            layers += 10;
        }
        assert!(layers > 50, "piège trop court pour rien prouver : {layers}");
        assert!(mailauth::oauth::parse_token_response(200, &trap(layers)).is_err());
    });
}

/// L'autre sens de l'API : un client lit ce qu'un démon lui répond.
#[test]
fn a_daemon_answer_cannot_overflow_its_client() {
    survives("a_daemon_answer_cannot_overflow_its_client", || {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut piece = [0u8; 1024];
            while !request.ends_with(b"}") {
                let read = stream.read(&mut piece).unwrap();
                assert!(read > 0, "requête coupée");
                request.extend_from_slice(&piece[..read]);
            }
            let body = format!(r#"{{"jsonrpc":"2.0","id":1,"result":{}}}"#, trap(300));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let mut client =
            mailapi::client::Client::connect(&address.to_string(), "un-jeton-de-test").unwrap();
        // Lue ou refusée, peu importe : ce qui compte est d'être encore là pour le dire.
        let _ = client.call("server.hello", serde_json::Value::Null);
        server.join().unwrap();
    });
}
