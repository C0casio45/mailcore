//! L'arrêt de `maild` par un signal, sur le vrai processus.
//!
//! Un test unitaire ne peut pas le dire : jusqu'au 2026-12-08, l'arrêt ordonné existait, il était
//! écrit après `serve`, et `serve` ne rendait jamais la main parce que rien n'écoutait `SIGTERM`.
//!
//! Sous Unix seulement : Windows n'a pas de signal qu'un processus enverrait à un autre sans
//! `unsafe`, et le déploiement que ce test protège est un conteneur Linux.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TOKEN: &str = "jeton-de-test-suffisamment-long-pour-etre-realiste";

/// Tué à la fin du test, quoi qu'il arrive.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn daemon(root: &std::path::Path) -> (Daemon, SocketAddr) {
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let child = Daemon(
        Command::new(env!("CARGO_BIN_EXE_maild"))
            .arg("--store")
            .arg(root)
            .args(["http", "--listen", &address.to_string()])
            .env("MAILCORE_TOKEN", TOKEN)
            .env_remove("RUST_LOG")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    for _ in 0..6_000 {
        if TcpStream::connect(address).is_ok() {
            return (child, address);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("le démon n'a pas ouvert sa socket");
}

/// Un client installé dans un `store.wait` de deux minutes, qui attend vraiment.
///
/// La révision du store bouge **d'elle-même** juste après le démarrage : elle porte l'état de
/// l'index plein texte, qui s'ouvre dans un fil (`Mailbox::revision`, depuis le 2026-10-20). Une
/// révision lue avant la fin de cette ouverture est déjà périmée, et l'attente revient aussitôt :
/// 11 échecs sur 40 sous Linux, le 2026-12-09. On relit donc la révision jusqu'à ce qu'une attente
/// tienne une demi-seconde — et un démon dont aucune attente ne tient fait toujours échouer le test.
fn waiting_client(address: SocketAddr) -> TcpStream {
    for _ in 0..20 {
        let said = mailapi::client::Client::connect(&address.to_string(), TOKEN)
            .unwrap()
            .call(mailapi::method::STORE_REVISION, serde_json::Value::Null)
            .unwrap();
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": mailapi::method::STORE_WAIT,
            "params": {"revision": said["revision"], "timeout_ms": 120_000},
        })
        .to_string();
        let mut waiting = TcpStream::connect(address).unwrap();
        write!(
            waiting,
            "POST /api HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
             Authorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        waiting
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        if waiting.read(&mut [0; 64]).is_err() {
            return waiting;
        }
    }
    panic!("aucune attente ne tient : le client n'attend pas, et le test ne dirait rien");
}

#[test]
fn a_term_signal_stops_everything_in_order_even_with_a_client_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let (mut daemon, address) = daemon(dir.path());

    // Un client installé dans un `store.wait` de deux minutes : c'est l'état ordinaire d'une
    // coquille ouverte, et il ne doit pas retenir l'arrêt.
    let _waiting = waiting_client(address);

    let asked = Instant::now();
    let sent = Command::new("kill")
        .args(["-TERM", &daemon.0.id().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());

    let status = loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            asked.elapsed() < Duration::from_secs(100),
            "le démon ne s'arrête pas"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    // Un processus tué par le signal n'a pas de code : c'est ce qui se passait avant.
    assert_eq!(status.code(), Some(0), "arrêt : {status}");

    let mut journal = String::new();
    daemon
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut journal)
        .unwrap();
    for said in [
        "arrêt demandé",
        "veille arrêtée",
        "facteur arrêté",
        "démon arrêté",
    ] {
        assert!(journal.contains(said), "« {said} » absent de :\n{journal}");
    }
}
