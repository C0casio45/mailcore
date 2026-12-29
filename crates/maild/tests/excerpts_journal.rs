//! Ce qu'une demande d'extraits laisse dans le journal : rien, un message abîmé compris.
//!
//! Un exécutable à part : le journal est global au processus, et la lecture se fait sur d'autres fils.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write;
use std::sync::{Arc, Mutex};

use camino::Utf8PathBuf;
use mailcore::store::write::NewMessage;
use mailcore::{FolderKind, Mailbox, MessageFlags, Progress, Store};
use maild::api::jsonrpc::Api;
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn asking_for_excerpts_leaves_nothing_in_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
    let store = Store::open(&root).unwrap();
    for body in ["le diagnostic est là", "diagnostic perdu"] {
        let raw = format!("From: a@exemple.invalid\r\nSubject: s\r\n\r\n{body}\r\n");
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("mbox", "Personnel").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: None,
                date: 1_700_000_000,
                from_addr: "a@exemple.invalid",
                from_name: None,
                subject: "s",
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(id, folder, 1_700_000_000, MessageFlags::SEEN)
            .unwrap();
        writer.commit().unwrap();
        if body.contains("perdu") {
            mailcore::index::update(&store, &Progress::new()).unwrap();
            assert!(store.blobs().delete(blob).unwrap());
        }
    }
    drop(store);
    let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
    let jobs = maild::jobs::Jobs::start(
        Arc::clone(&mailbox),
        root,
        maild::jobs::Sources::new(Vec::new()),
    );
    let api = Api::new(mailbox, jobs);
    let captured = Captured::default();
    let said = || String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let ask = |method: &'static str, params: Value| {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let api = api.clone();
        async move { api.handle_message(&request.to_string()).await.unwrap() }
    };

    let words = json!({"ids": [1, 2, 3], "words": ["diagnostic"]});
    // La première demande ouvre la connexion à part, ce qui se note : le chemin du store, rien d'autre.
    ask("search.excerpts", words.clone()).await;
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(captured.clone())
        .init();
    let answer = ask("search.excerpts", words).await;
    assert!(answer.contains("le diagnostic est là"), "{answer}");
    let log = said();
    for quiet in ["diagnostic", "WARN", "ERROR", "INFO", "mailcore", "maild"] {
        assert!(!log.contains(quiet), "{quiet} : {log}");
    }
    // Le journal écoute bien : ouvrir le message perdu, lui, se note.
    ask("messages.get", json!({"id": 2})).await;
    assert!(said().contains("WARN"), "{}", said());
}
