//! Le pendant de `mailsync/tests/secret.rs` pour l'envoi : ni le mot de passe (`AUTH PLAIN`) ni le jeton
//! (`AUTH XOAUTH2`) n'arrivent au store, au journal ou dans un temporaire. Un seul essai dans ce
//! fichier, pour la raison dite là-bas.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

use mailcore::{AccountKind, Outgoing, SendState, Store};
use mailfake::sentinel::{Captured, assert_the_search_sees, leaks_in_system_temp, leaks_under};
use mailsmtp::client::Credential;
use mailsmtp::queue::{Transport, deliver_one};
use mailsmtp::{Client, Result};

const USER: &str = "marie@exemple.invalid";
const PASSWORD: &str = "SENTINELLE-91e6c03ad7b84f52-MOTDEPASSE";
const TOKEN: &str = "SENTINELLE-2fa85d17c9304be6-JETON";

/// Un serveur d'une connexion, qui accepte tout ou refuse l'authentification. Rend l'`AUTH` reçu.
fn serve(listener: &TcpListener, accepts: bool) -> String {
    let (stream, _) = listener.accept().unwrap();
    let mut out = stream.try_clone().unwrap();
    let mut heard = String::new();
    let mut body = false;
    out.write_all(b"220 pret\r\n").unwrap();
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if body && line != "." {
            continue;
        }
        body = line == "DATA";
        let reply = match line.split(' ').next().unwrap() {
            "EHLO" => "250-x\r\n250 AUTH PLAIN XOAUTH2\r\n",
            "AUTH" => {
                heard.clone_from(&line);
                if accepts {
                    "235 ok\r\n"
                } else {
                    "535 5.7.8 refus\r\n"
                }
            }
            "DATA" => "354 vas-y\r\n",
            _ => "250 ok\r\n",
        };
        if out.write_all(reply.as_bytes()).is_err() {
            break;
        }
    }
    heard
}

/// Le vrai client et le vrai dialogue, sans TLS.
struct Wired<'a>(u16, Credential<'a>);

impl Transport for Wired<'_> {
    fn deliver(
        &mut self,
        job: &Outgoing,
        body: &mut dyn std::io::Read,
        frontier: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        let mut client = Client::greet(TcpStream::connect(("127.0.0.1", self.0)).unwrap())?;
        client.ehlo("exemple.invalid")?;
        client.auth(USER, self.1)?;
        mailsmtp::submit::converse(&mut client, job, body, frontier)
    }
}

#[test]
fn a_sending_secret_never_reaches_the_store_the_logs_or_a_temporary_file() {
    use base64::Engine as _;
    let base64 = |text: String| base64::engine::general_purpose::STANDARD.encode(text);

    let captured = Captured::install();
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path()).unwrap();
    let store = Store::open(root).unwrap();
    // Chaque secret, et la réponse base64 qui le porte sur le fil.
    let plain = base64(format!("\0{USER}\0{PASSWORD}"));
    let bearer = base64(format!("user={USER}\x01auth=Bearer {TOKEN}\x01\x01"));
    let secrets = [PASSWORD, plain.as_str(), TOKEN, bearer.as_str()];
    assert_the_search_sees(dir.path(), &secrets);

    let account = {
        let writer = store.writer().unwrap();
        let id = writer
            .upsert_account(AccountKind::Imap.as_str(), "compte")
            .unwrap();
        writer.commit().unwrap();
        id
    };
    let raw = b"From: marie@exemple.invalid\r\nSubject: essai\r\n\r\ncorps\r\n";
    let blob = store.blobs().put(raw).unwrap().hash;
    for (credential, response) in [
        (Credential::Password(PASSWORD), &plain),
        (Credential::Bearer(TOKEN), &bearer),
    ] {
        for accepts in [true, false] {
            let to = ["jean@exemple.invalid".to_owned()];
            let size = raw.len() as u64;
            let id = store
                .enqueue(account, blob, USER, &to, size, 1_000, None)
                .unwrap();
            let job = store.outgoing(id).unwrap().unwrap();
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || serve(&listener, accepts));
            deliver_one(&store, &mut Wired(port, credential), &job, 2_000).unwrap();
            // Le secret est bien passé par là, sous la forme qu'on cherche.
            assert!(server.join().unwrap().ends_with(response.as_str()));
            let state = store.outgoing(id).unwrap().unwrap().state;
            assert_eq!(state == SendState::Sent, accepts, "{state:?}");
        }
    }

    let logs = captured.text();
    assert!(
        logs.contains("capacités SMTP annoncées") && logs.contains("envoi abandonné"),
        "rien n'est capté :\n{logs}"
    );
    for secret in secrets {
        assert!(!logs.contains(secret), "un secret est au journal");
    }
    let found = leaks_under(dir.path(), &secrets);
    assert!(found.is_empty(), "un secret est dans le store : {found:?}");
    let temp = leaks_in_system_temp(&secrets);
    assert!(
        temp.is_empty(),
        "un secret est dans un temporaire : {temp:?}"
    );
}
