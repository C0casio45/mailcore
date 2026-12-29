//! Aucun contenu de message au journal, **quel que soit `RUST_LOG`** — sur le vrai binaire.
//!
//! Le journal est celui de `maild`, monté par son `main` : un test de bibliothèque monterait le
//! sien, et ne dirait rien de ce qu'un opérateur lit après avoir posé `RUST_LOG=trace`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdout, Command, Stdio};

use camino::{Utf8Path, Utf8PathBuf};
use mailcore::{FolderKind, MessageFlags, NewMessage, Store};

const BODY: &str = "SENTINELLECORPS7f3a";
const SUBJECT: &str = "SENTINELLESUJET91bc";
const QUERY: &str = "SENTINELLERECHERCHE5d20";
const FROM: &str = "sentinelle.expediteur@exemple.invalid";
const USER: &str = "sentinelle.compte@exemple.invalid";
const TYPED: &str = "sentinelle.destinataire@exemple.invalid";
const TOKEN: &str = "jeton-sentinelle-suffisamment-long-pour-etre-realiste";

/// Tué et attendu à la fin du test, quoi qu'il arrive.
struct Maild(Child);

impl Drop for Maild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Un store avec un message en HTML : du texte brut n'atteindrait jamais l'analyseur HTML.
fn store() -> (tempfile::TempDir, Utf8PathBuf, i64) {
    let raw = format!(
        "Message-ID: <un@exemple.invalid>\r\nFrom: {FROM}\r\n\
         To: destinataire@exemple.fr\r\nSubject: {SUBJECT}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\r\n\
         <table><p>{BODY}</p></table>\r\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
    let store = Store::open(&root).unwrap();
    let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("imap", "compte").unwrap();
    let folder = writer
        .upsert_folder(account, "INBOX", FolderKind::Inbox)
        .unwrap();
    let (id, _) = writer
        .insert_message(&NewMessage {
            blob,
            rfc822_id: Some("<un@exemple.invalid>"),
            date: 1_700_000_000,
            from_addr: FROM,
            from_name: None,
            subject: SUBJECT,
            size: raw.len() as u64,
            has_attachments: false,
        })
        .unwrap();
    writer
        .insert_ref(id, folder, 1_700_000_000, MessageFlags::empty())
        .unwrap();
    writer.commit().unwrap();
    mailcore::index::update(&store, &mailcore::Progress::new()).unwrap();
    (dir, root, id.0)
}

fn response(stdout: &mut BufReader<ChildStdout>, id: u64) -> serde_json::Value {
    let mut line = String::new();
    loop {
        line.clear();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "maild a fermé");
        let value: serde_json::Value = serde_json::from_str(&line).expect(&line);
        if value["id"] == id {
            return value;
        }
    }
}

/// Ouvre un message et cherche des mots par MCP, sous ce `RUST_LOG`, et rend le journal.
fn journal_of(root: &Utf8Path, message: i64, rust_log: &str) -> String {
    let mut maild = Maild(
        Command::new(env!("CARGO_BIN_EXE_maild"))
            .args(["--store", root.as_str(), "stdio"])
            .env("RUST_LOG", rust_log)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    // Dans un fil : en `trace`, un tuyau que personne ne vide bloquerait le processus.
    let mut stderr = maild.0.stderr.take().unwrap();
    let journal = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let mut stdin = maild.0.stdin.take().unwrap();
    let mut stdout = BufReader::new(maild.0.stdout.take().unwrap());
    let mut send = |message: serde_json::Value| writeln!(stdin, "{message}").unwrap();

    send(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" } }
    }));
    response(&mut stdout, 1);
    send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "get_message", "arguments": { "message_id": message } }
    }));
    let opened = response(&mut stdout, 2).to_string();
    // Sans ça, un outil qui échoue rendrait un journal propre qui ne prouverait rien.
    assert!(
        opened.contains(BODY) && opened.contains(SUBJECT),
        "{opened}"
    );
    send(serde_json::json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": { "name": "search_mail", "arguments": { "query": QUERY } }
    }));
    response(&mut stdout, 3);

    // La fin de l'entrée arrête le processus, donc ferme son journal.
    drop(stdin);
    drop(stdout);
    maild.0.wait().unwrap();
    journal.join().unwrap()
}

/// Rien de ce que les essais lisent, tapent ou présentent n'est dans ce journal.
fn carries_nothing(journal: &str, rust_log: &str) {
    for (what, sentinel) in [
        ("corps", BODY),
        ("sujet", SUBJECT),
        ("recherche", QUERY),
        ("expéditeur", FROM),
        ("compte", USER),
        ("destinataire", TYPED),
        ("jeton", TOKEN),
    ] {
        let leaks: Vec<&str> = journal
            .lines()
            .filter(|line| line.contains(sentinel))
            .map(|line| line.get(..160).unwrap_or(line))
            .collect();
        assert!(leaks.is_empty(), "{what}, RUST_LOG={rust_log} : {leaks:#?}");
    }
}

#[test]
fn no_level_puts_a_message_in_the_journal() {
    let (_dir, root, message) = store();
    for rust_log in [
        "trace",
        // Une cible plus précise qu'une directive ajoutée après coup, qui l'emporterait sur elle.
        "trace,rmcp::service=trace,html5ever::tree_builder=trace",
        "info",
    ] {
        let journal = journal_of(&root, message, rust_log);
        carries_nothing(&journal, rust_log);
        // Le journal a bien été capté, et la variable règle toujours le niveau de notre code.
        assert_eq!(
            journal.contains("store ouvert en lecture"),
            rust_log != "info",
            "RUST_LOG={rust_log} :\n{journal}"
        );
        assert!(journal.contains("MCP sur stdio"), "{journal}");
    }
}

/// Un compte dont l'identifiant est une adresse, comme chez tout le monde. Sans secret au trousseau :
/// rien ne part sur le réseau, et chaque relève échoue, ce qui se journalise.
fn account(root: &Utf8Path) -> i64 {
    let server = |port| mailcore::Server {
        host: "courrier.exemple.invalid".to_owned(),
        port,
        username: USER.to_owned(),
        auth: mailcore::AuthKind::Password,
        security: mailcore::Security::Tls,
    };
    let store = Store::open(root).unwrap();
    let writer = store.writer().unwrap();
    let id = writer.upsert_imap_account(USER, &server(993)).unwrap();
    writer.set_submission(id, Some(&server(465))).unwrap();
    writer.commit().unwrap();
    id.0
}

/// La même règle par l'API, celle de la coquille distante : elle sert plus que MCP — une adresse
/// tapée, un brouillon, un envoi — et ne passe pas par la même bibliothèque.
#[test]
fn no_level_puts_what_the_api_serves_in_the_journal() {
    use serde_json::json;

    let (_dir, root, message) = store();
    let account = account(&root);
    for rust_log in ["trace", "info"] {
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let mut maild = Maild(
            Command::new(env!("CARGO_BIN_EXE_maild"))
                .args(["--store", root.as_str(), "http", "--listen", &address])
                .env("RUST_LOG", rust_log)
                .env("MAILCORE_TOKEN", TOKEN)
                .env("MAILCORE_VECTORS_DELAY_MS", "3600000")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut stderr = maild.0.stderr.take().unwrap();
        let journal = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        let mut client = (0..6_000)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                mailapi::client::Client::connect(&address, TOKEN).ok()
            })
            .expect("le démon n'a pas ouvert sa socket");

        let opened = client
            .call("messages.get", json!({"id": message}))
            .unwrap()
            .to_string();
        assert!(opened.contains(BODY) && opened.contains(FROM), "{opened}");
        let accounts = client.call("accounts.list", json!(null)).unwrap();
        assert!(accounts.to_string().contains(USER), "{accounts}");
        let typed = json!({"account": account, "to": [TYPED], "subject": SUBJECT, "text": BODY});
        let queued = client.call("outbox.send", typed).unwrap();
        client
            .call("outbox.cancel", json!({"id": queued["id"]}))
            .unwrap();
        // Des appels refusés aussi : une erreur est ce qu'on est tenté de journaliser en entier.
        for (method, params) in [
            ("search.query", json!({"query": QUERY, "limit": 5})),
            (
                "search.query",
                json!({"query": format!("from:{FROM}"), "limit": 5}),
            ),
            ("contacts.complete", json!({"prefix": TYPED, "limit": 5})),
            ("messages.get", json!({"id": TYPED})),
            (
                "outbox.send",
                json!({"account": 999, "to": [TYPED], "text": BODY}),
            ),
            ("inconnue", json!({"query": QUERY})),
        ] {
            let _ = client.call(method, params);
        }

        drop(client);
        maild.0.kill().unwrap();
        maild.0.wait().unwrap();
        let journal = journal.join().unwrap();
        carries_nothing(&journal, rust_log);
        assert!(journal.contains("service HTTP"), "{journal}");
        assert_eq!(
            journal.contains("appel refusé"),
            rust_log == "trace",
            "{journal}"
        );
    }
}

/// Une panique **du vrai programme** : la sortie est un tuyau que personne ne lit plus, et `println!`
/// panique avec un message formaté. `tests/panique.rs` essaie la règle ; ici, que `main` la pose.
#[test]
fn a_panic_of_the_real_program_leaves_only_its_place() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let ended = Command::new(env!("CARGO_BIN_EXE_maild"))
        .arg("token")
        .stdin(Stdio::null())
        .stdout(writer)
        .output()
        .unwrap();
    assert!(!ended.status.success());
    let journal = String::from_utf8_lossy(&ended.stderr);
    assert!(journal.contains("non recopié"), "{journal}");
    assert!(!journal.contains("failed printing"), "{journal}");
}
