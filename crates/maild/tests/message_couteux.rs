//! Des messages fabriqués pour coûter cher à lire, au milieu d'autres : la relève continue, et
//! `maild` les ouvre tous.
//!
//! Contre `mailfake`, sur un store jetable. La relève passe par `mailsync`, comme dans le démon ; la
//! lecture par le **vrai processus** `maild`, dont la passe de fond lit aussi les PDF.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mailapi::client::Client;
use mailapi::method;
use mailcore::{FolderId, FolderKind, Store};
use mailfake::{Config, Mailbox, Message, Server};
use serde_json::{Value, json};

const TOKEN: &str = "jeton-de-test-suffisamment-long-pour-etre-realiste";

/// Ce qu'on laisse au démon, un autre processus : large, pour qu'une machine chargée ne fasse rien
/// tomber.
const PATIENCE: Duration = Duration::from_secs(300);

/// Tué à la fin du test, quoi qu'il arrive.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn daemon(root: &std::path::Path) -> (Daemon, SocketAddr) {
    for _ in 0..5 {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut child = Daemon(
            Command::new(env!("CARGO_BIN_EXE_maild"))
                .arg("--store")
                .arg(root)
                .args(["http", "--listen", &address.to_string()])
                .env("MAILCORE_TOKEN", TOKEN)
                .env("MAILCORE_VECTORS_DELAY_MS", "0")
                .env_remove("RUST_LOG")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        for _ in 0..400 {
            if TcpStream::connect(address).is_ok() {
                return (child, address);
            }
            if child.0.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    panic!("le démon n'a pas ouvert sa socket");
}

fn quoted(text: &str) -> String {
    text.replace('=', "=3D")
}

/// Le message joint à un autre, encodé.
fn enclosed(inner: &str) -> String {
    format!(
        "Content-Type: multipart/mixed; boundary=\"dehors\"\r\n\r\n\
         --dehors\r\nContent-Type: text/plain\r\n\r\nle texte se lit\r\n\
         --dehors\r\nContent-Type: message/rfc822\r\n\
         Content-Transfer-Encoding: quoted-printable\r\n\r\n{}\r\n--dehors--\r\n",
        quoted(inner)
    )
}

/// Les en-têtes propres et le contenu de chaque message, le dernier ordinaire.
fn contents() -> Vec<String> {
    let text = "Content-Type: text/plain\r\n\r\nle texte se lit\r\n";
    let words = " =?aa?q?".repeat(40_000);
    let copies = format!(
        "Content-Type: multipart/digest; boundary=A\r\n\r\n{}--A--\r\n",
        "--A\r\n\r\nS:x\r\n\r\nx\r\n".repeat(20_000)
    );
    let absent = "--A\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\nx\r\n".repeat(20_000);
    let line = "-".repeat(400_000);
    vec![
        format!("Keywords:{words}\r\n{text}"),
        format!("Content-Disposition: inline; a={words}\r\n{text}"),
        enclosed(&copies),
        format!(
            "Content-Type: multipart/mixed; boundary=A\r\n\r\n\
             --A\r\n\r\nle texte se lit\r\n\
             --A\r\nContent-Type: application/pdf; name=a.pdf\r\n\r\n%PDF-1.4 rien\r\n\
             {absent}--A--\r\n"
        ),
        format!(
            "Content-Type: multipart/mixed; boundary=\"{line}x\"\r\n\r\nle texte se lit\r\n{line}\r\n"
        ),
        enclosed(&"Content-Type: message/rfc822\r\n\r\n".repeat(100_000)),
        text.to_owned(),
    ]
}

fn message(uid: u32, content: &str) -> Message {
    Message {
        uid,
        flags: Vec::new(),
        modseq: u64::from(uid),
        body: format!(
            "From: Marie <marie@exemple.fr>\r\nSubject: relève {uid}\r\n\
             Date: Tue, 1 Sep 2026 10:00:00 +0200\r\nMessage-ID: <{uid}@exemple.fr>\r\n\
             MIME-Version: 1.0\r\n{content}"
        )
        .into_bytes(),
    }
}

/// Relève la boîte servie, puis fait suivre les passes que le démon fait suivre.
fn harvest(store: &Store, folder: FolderId, messages: Vec<Message>) -> usize {
    let server = Server::start(
        Config::with_inbox().with_mailboxes(vec![Mailbox::new("INBOX", 1_000, messages)]),
    )
    .unwrap();
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut client = mailsync::client::Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    let report = mailsync::harvest(&mut client, store, folder, b"INBOX").unwrap();
    let progress = mailcore::Progress::new();
    mailcore::index::update(store, &progress).unwrap();
    mailcore::contacts::update(store, &progress).unwrap();
    mailcore::thread::update(store, &progress).unwrap();
    report.stored
}

/// Ce que `maild` répond à qui cherche ce mot, puis ouvre chaque message trouvé.
fn opened(address: SocketAddr, word: &str) -> Vec<Value> {
    // L'index s'ouvre dans un fil : une recherche l'attend.
    let call = |method: &str, params: Value| {
        Client::connect(&address.to_string(), TOKEN)
            .unwrap()
            .call(method, params)
            .unwrap()
    };
    let found = call(method::SEARCH_QUERY, json!({"query": word, "limit": 50}));
    let list = found
        .as_array()
        .or_else(|| found.as_object()?.values().find_map(Value::as_array))
        .unwrap();
    list.iter()
        .map(|it| call(method::MESSAGES_GET, json!({"id": it["id"]})))
        .collect()
}

#[test]
fn a_costly_message_stops_neither_the_harvest_nor_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path()).unwrap();
    let store = Store::open(root).unwrap();
    let folder = {
        // Sans serveur : le démon n'a personne à joindre.
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        writer.commit().unwrap();
        folder
    };
    let mut messages: Vec<Message> = (1..)
        .zip(contents())
        .map(|(uid, it)| message(uid, &it))
        .collect();
    let count = messages.len();

    let started = mailbound::ThreadClock::start();
    assert_eq!(harvest(&store, folder, messages.clone()), count);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(60), "{took:?}");

    assert_eq!(store.unscanned_total().unwrap(), 1);
    let (mut daemon, address) = daemon(dir.path());
    let started = Instant::now();
    let read = opened(address, "relève");
    assert_eq!(read.len(), count);
    for it in &read {
        let body = it["body"].as_str().or_else(|| it["text"].as_str()).unwrap();
        assert!(body.contains("le texte se lit"), "{:.300}", it.to_string());
    }
    let took = started.elapsed();
    assert!(took < PATIENCE, "{took:?}");

    // La relève suivante, le démon ouvert : ce qui arrive après se range et s'ouvre.
    messages.push(message(50, "\r\nun pamplemousse\r\n"));
    assert_eq!(harvest(&store, folder, messages), 1);
    let deadline = Instant::now() + PATIENCE;
    while opened(address, "pamplemousse").len() != 1 {
        assert!(Instant::now() < deadline, "le démon ne voit pas le nouveau");
        std::thread::sleep(Duration::from_millis(200));
    }

    // La passe de fond du démon a lu celui qui joint un PDF.
    let deadline = Instant::now() + PATIENCE;
    while store.unscanned_total().unwrap() > 0 {
        assert!(Instant::now() < deadline, "la passe de fond n'avance plus");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(daemon.0.try_wait().unwrap().is_none(), "maild est mort");
}
