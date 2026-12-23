//! Les gestes par l'API : `messages.file`, `moves.undo`, `moves.attention` et les groupes, contre un
//! vrai service sur un store jetable. Le compte n'a pas de serveur : rien ne peut partir.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use mailcore::store::write::NewMessage;
use mailcore::{BlobHash, FolderKind, MessageFlags, RemoteCopy, Store, SyncState};
use serde_json::{Value, json};

struct World {
    _dir: tempfile::TempDir,
    service: maild::Service,
    store: Store,
    account: i64,
    inbox: i64,
    trash: i64,
    messages: Vec<i64>,
}

fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let root = camino::Utf8Path::from_path(dir.path()).unwrap();
    let store = Store::open(root).unwrap();
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("imap", "a").unwrap();
    let inbox = writer
        .upsert_folder(account, "INBOX", FolderKind::Inbox)
        .unwrap();
    let trash = writer
        .upsert_folder(account, "Corbeille", FolderKind::Trash)
        .unwrap();
    for folder in [inbox, trash] {
        writer
            .set_sync_state(
                folder,
                &SyncState {
                    remote_name: b"x".to_vec(),
                    uidvalidity: Some(7),
                    ..SyncState::default()
                },
            )
            .unwrap();
    }
    let mut messages = Vec::new();
    for uid in 1..=3_u32 {
        let subject = format!("sujet {uid}");
        let (message, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(subject.as_bytes()),
                rfc822_id: None,
                date: i64::from(uid),
                from_addr: "a@b.c",
                from_name: None,
                subject: &subject,
                size: 2,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(message, inbox, i64::from(uid), MessageFlags::empty())
            .unwrap();
        writer
            .record_copy(&RemoteCopy {
                folder: inbox,
                uid,
                message,
                flags: MessageFlags::empty(),
                modseq: None,
            })
            .unwrap();
        messages.push(message.0);
    }
    writer.commit().unwrap();
    let service =
        maild::Service::open(root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
    World {
        _dir: dir,
        service,
        store,
        account: account.0,
        inbox: inbox.0,
        trash: trash.0,
        messages,
    }
}

impl World {
    async fn answer(&self, method: &str, params: Value) -> Value {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let text = self
            .service
            .api
            .handle_message(&body.to_string())
            .await
            .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    async fn call(&self, method: &str, params: Value) -> Value {
        let answer = self.answer(method, params).await;
        assert!(answer.get("error").is_none(), "{method} : {answer}");
        answer["result"].clone()
    }

    fn syncs(&self) -> usize {
        self.service
            .jobs
            .list()
            .iter()
            .filter(|it| matches!(it.kind, maild::jobs::Kind::Sync { .. }))
            .count()
    }

    async fn subjects(&self) -> Vec<String> {
        let page = self
            .call("messages.page", json!({"folder": self.inbox}))
            .await;
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["subject"].as_str().unwrap().to_owned())
            .collect()
    }
}

#[tokio::test]
async fn a_held_gesture_hides_the_message_starts_nothing_and_its_receipt_undoes_it() {
    let w = world();
    let filed = w
        .call(
            "messages.file",
            json!({
                "items": [{"id": w.messages[0], "from": {"folder": w.inbox}}],
                "to": {"role": "trash"},
                "hold": true,
            }),
        )
        .await;
    assert_eq!(filed["hold"], json!(mailcore::store::filing::HOLD));
    assert_eq!(
        filed["receipt"],
        json!([{
            "message": w.messages[0], "folder": w.inbox,
            "to": {"folder": w.trash}, "copies": 1,
        }])
    );
    assert_eq!(filed["jobs"], json!([]));
    assert_eq!(w.syncs(), 0, "une synchronisation pendant la retenue");
    assert_eq!(w.subjects().await, ["sujet 3", "sujet 2"]);

    // Le reçu revient tel quel.
    let undone = w
        .call("moves.undo", json!({"receipt": filed["receipt"]}))
        .await;
    assert_eq!(
        undone["restored"],
        json!([{"message": w.messages[0], "folder": w.inbox}])
    );
    assert_eq!(w.subjects().await.len(), 3);
    assert_eq!(w.syncs(), 0);
    w.service.stop();
}

#[tokio::test]
async fn without_the_hold_one_sync_is_asked_and_the_gesture_is_already_due() {
    let w = world();
    let filed = w
        .call(
            "messages.file",
            json!({
                "items": w.messages.iter().map(|id| json!({"id": id, "from": "inboxes"}))
                    .collect::<Vec<_>>(),
                "to": {"folder": w.trash},
                "hold": false,
            }),
        )
        .await;
    assert_eq!(filed["hold"], json!(0));
    assert_eq!(filed["receipt"].as_array().unwrap().len(), 3);
    assert_eq!(filed["jobs"].as_array().unwrap().len(), 1);
    // Une, ou deux : le berger, s'il finit de démarrer après le geste, le prend pour un reste d'avant
    // et demande la sienne. En oublier un serait pire.
    assert!((1..=2).contains(&w.syncs()));
    w.service.stop();
}

#[tokio::test]
async fn the_shepherd_asks_for_the_sync_when_the_hold_ends() {
    let w = world();
    w.call(
        "messages.file",
        json!({
            "items": [{"id": w.messages[0], "from": "anywhere"}],
            "to": {"role": "trash"},
            "hold": true,
        }),
    )
    .await;
    let at = std::time::Instant::now();
    while w.syncs() == 0 {
        assert!(
            at.elapsed() < std::time::Duration::from_secs(300),
            "aucune synchronisation après la retenue"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        at.elapsed() > std::time::Duration::from_secs(8),
        "demandée pendant la retenue"
    );
    w.service.stop();
}

#[tokio::test]
async fn a_missing_folder_is_undecided_and_a_whole_refusal_writes_nothing() {
    let w = world();
    let filed = w
        .call(
            "messages.file",
            json!({
                "items": [{"id": w.messages[0], "from": "inboxes"}],
                "to": {"role": "archive"},
                "hold": true,
            }),
        )
        .await;
    assert_eq!(
        filed["undecided"],
        json!([{
            "account": w.account, "role": "archive", "candidates": [],
            "messages": [w.messages[0]],
            "reason": "Ce compte n'a pas de dossier d'archive : choisissez où ranger. Rien n'a été déplacé.",
        }])
    );
    assert_eq!(filed["receipt"], json!([]));

    let many: Vec<Value> = (0..1_001)
        .map(|_| json!({"id": w.messages[0], "from": "inboxes"}))
        .collect();
    let answer = w
        .answer(
            "messages.file",
            json!({"items": many, "to": {"role": "trash"}, "hold": true}),
        )
        .await;
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("1000 messages au plus")
    );
    // Une cible ambiguë, ou un reçu qui n'en est pas un.
    for (method, params) in [
        (
            "messages.file",
            json!({"items": [], "to": {"role": "trash", "folder": 1}, "hold": true}),
        ),
        ("moves.undo", json!({"receipt": [{"message": 1}]})),
        ("moves.cancel_many", json!({"id": 1})),
    ] {
        let answer = w.answer(method, params).await;
        assert_eq!(answer["error"]["code"], json!(-32_602), "{method}");
    }
    assert!(w.store.all_moves().unwrap().is_empty());
    assert_eq!(w.subjects().await.len(), 3);
    w.service.stop();
}

#[tokio::test]
async fn refused_moves_are_listed_with_their_message_then_retried_or_forgotten_together() {
    let w = world();
    w.call(
        "messages.file",
        json!({
            "items": w.messages.iter().map(|id| json!({"id": id, "from": "inboxes"}))
                .collect::<Vec<_>>(),
            "to": {"role": "trash"},
            "hold": true,
        }),
    )
    .await;
    let rows = w.store.all_moves().unwrap();
    w.store.refuse_moves(&rows, "quota plein", 1).unwrap();

    let shown = w.call("moves.attention", Value::Null).await;
    assert_eq!(shown.as_array().unwrap().len(), 3);
    assert_eq!(shown[0]["subject"], json!("sujet 1"));
    assert_eq!(shown[0]["last_error"], json!("quota plein"));
    assert_eq!(shown[0]["retryable"], json!(true));

    let ids: Vec<i64> = rows.iter().map(|it| it.id.0).collect();
    let retried = w.call("moves.retry_many", json!({"ids": ids[..2]})).await;
    assert_eq!(retried["retried"], json!(ids[..2]));
    assert_eq!(retried["jobs"].as_array().unwrap().len(), 1);
    let cancelled = w.call("moves.cancel_many", json!({"ids": ids[2..]})).await;
    assert_eq!(cancelled["cancelled"], json!(ids[2..]));
    assert_eq!(cancelled["copy_may_exist"], json!([]));
    w.service.stop();
}
