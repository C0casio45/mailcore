//! `search.query` compris, page à page, et inchangé pour qui ne le demande pas.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use camino::Utf8PathBuf;
use mailapi::souvenir::{EXPIRED, FEATURES, KindName, Recollected};
use mailcore::store::write::NewMessage;
use mailcore::{FolderKind, Mailbox, MessageFlags, Progress, Store};
use maild::api::jsonrpc::Api;
use serde_json::{Value, json};

const DAY: i64 = 86_400;
/// Le 1ᵉʳ mars 2024, midi.
const MARCH_2024: i64 = 1_709_294_400;

fn insert(store: &Store, at: i64, subject: &str, from: (&str, &str)) {
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("mbox", "Personnel").unwrap();
    let folder = writer
        .upsert_folder(account, "INBOX", FolderKind::Inbox)
        .unwrap();
    let raw = format!(
        "From: \"{}\" <{}>\r\nTo: camille@perso.invalid\r\nSubject: {subject}\r\n\r\nBonjour {at}.\r\n",
        from.0, from.1
    );
    let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
    let (id, _) = writer
        .insert_message(&NewMessage {
            blob,
            rfc822_id: None,
            date: at,
            from_addr: from.1,
            from_name: Some(from.0),
            subject,
            size: raw.len() as u64,
            has_attachments: false,
        })
        .unwrap();
    writer
        .insert_ref(id, folder, at, MessageFlags::SEEN)
        .unwrap();
    writer.commit().unwrap();
}

fn derive(store: &Store) {
    mailcore::contacts::update(store, &Progress::new()).unwrap();
    mailcore::index::update(store, &Progress::new()).unwrap();
}

struct Served {
    _dir: tempfile::TempDir,
    root: Utf8PathBuf,
    mailbox: Arc<Mutex<Mailbox>>,
    api: Api,
}

/// Trente factures de Paul en mars 2024, et une d'une autre personne, plus tard.
fn served() -> Served {
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
    let store = Store::open(&root).unwrap();
    for day in 0..30 {
        insert(
            &store,
            MARCH_2024 + day * DAY,
            "Votre facture",
            ("Paul Durand", "paul@exemple.invalid"),
        );
    }
    insert(
        &store,
        MARCH_2024 + 400 * DAY,
        "Votre facture",
        ("Nadia Benali", "nadia@exemple.invalid"),
    );
    derive(&store);
    drop(store);
    let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
    let jobs = maild::jobs::Jobs::start(
        Arc::clone(&mailbox),
        root.clone(),
        maild::jobs::Sources::new(Vec::new()),
    );
    Served {
        _dir: dir,
        root,
        api: Api::new(Arc::clone(&mailbox), jobs),
        mailbox,
    }
}

async fn call(api: &Api, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let text = api.handle_message(&request.to_string()).await.unwrap();
    serde_json::from_str(&text).unwrap()
}

async fn page(api: &Api, params: Value) -> Recollected {
    let response = call(api, "search.query", params).await;
    serde_json::from_value(response["result"].clone())
        .unwrap_or_else(|why| panic!("{why} : {response}"))
}

/// Un client d'avant ne voit aucune différence ; `server.hello` annonce ce qui s'ajoute.
#[tokio::test]
async fn a_client_that_asks_nothing_new_gets_the_former_answer() {
    let it = served();
    let answer = call(
        &it.api,
        "search.query",
        json!({"query": "facture mars 2024"}),
    )
    .await;
    let mut keys: Vec<&String> = answer["result"].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["count", "rows", "search_available", "truncated"]);
    let row = answer["result"]["rows"][0].as_object().unwrap();
    assert!(!row.contains_key("match") && !row.contains_key("places"));
    let hello = call(&it.api, "server.hello", Value::Null).await;
    assert_eq!(hello["result"]["search_features"], json!(FEATURES));
}

#[tokio::test]
async fn the_answer_says_what_was_applied_and_counts_everything() {
    let it = served();
    let ask = json!({"query": "facture de Paul en mars 2024", "interpret": true, "limit": 10,
        "zone": "Europe/Paris"});
    let found = page(&it.api, ask).await;
    let read = found.interpretation.unwrap();
    assert_eq!(read.words, ["facture"]);
    let kinds: Vec<KindName> = read.applied.iter().map(|it| it.kind).collect();
    assert_eq!(kinds, [KindName::Person, KindName::Period]);
    assert_eq!(read.applied[0].text.as_deref(), Some("de Paul"));
    assert_eq!(read.applied[0].span, Some((8, 15)));
    assert_eq!(read.applied[1].since.as_deref(), Some("2024-03-01"));
    assert_eq!((found.total, found.complete), (Some(31), Some(30)));
    assert!(found.total_exact && found.truncated);
    assert_eq!(found.rows[0].places[0].path, "INBOX");
    assert!(
        !found.rows[0].row.unread,
        "les drapeaux viennent des copies"
    );
}

/// La liste est figée : un message qui arrive entre deux pages ne répète ni ne saute une ligne.
#[tokio::test]
async fn pages_follow_each_other_while_mail_arrives() {
    let it = served();
    let mut ask = json!({"query": "facture", "interpret": true, "limit": 10, "sort": "date"});
    let mut seen = Vec::new();
    let mut pages = 0;
    loop {
        let found = page(&it.api, ask.clone()).await;
        seen.extend(found.rows.iter().map(|it| it.row.id));
        pages += 1;
        let Some(next) = found.next else { break };
        ask["after"] = json!(next);
        let store = Store::open(&it.root).unwrap();
        insert(
            &store,
            MARCH_2024 + 500 * DAY + pages,
            "Votre facture",
            ("Paul Durand", "paul@exemple.invalid"),
        );
        derive(&store);
    }
    assert_eq!((pages, seen.len()), (4, 31));
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 31);
}

#[tokio::test]
async fn a_cursor_reads_its_own_list_or_says_so() {
    let it = served();
    let ask = json!({"query": "facture", "interpret": true, "limit": 10});
    let next = page(&it.api, ask.clone()).await.next.unwrap();
    let after = |query: &str, cursor: &str| json!({"query": query, "interpret": true, "limit": 10, "after": cursor});
    let code = |answer: Value| answer["error"]["code"].as_i64().unwrap();
    // Un curseur d'une autre recherche, ou illisible, est refusé.
    let other = call(&it.api, "search.query", after("votre", &next)).await;
    assert_eq!(code(other), i64::from(mailapi::jsonrpc::INVALID_PARAMS));
    let broken = call(&it.api, "search.query", after("facture", "x")).await;
    assert_eq!(code(broken), i64::from(mailapi::jsonrpc::INVALID_PARAMS));
    // Seize autres listes chassent la première : le client l'apprend, et n'a pas une page vide.
    for limit in 1..=16 {
        let ask = json!({"query": "facture", "interpret": true, "limit": limit});
        page(&it.api, ask).await;
    }
    let gone = call(&it.api, "search.query", after("facture", &next)).await;
    assert_eq!(code(gone), i64::from(EXPIRED));
    // Le contrôle inverse : une liste relue reste.
    let next = page(&it.api, ask).await.next.unwrap();
    assert_eq!(page(&it.api, after("facture", &next)).await.rows.len(), 10);
}

/// La page suivante ne prend pas la boîte : elle répond pendant qu'un long travail la tient.
#[tokio::test(flavor = "multi_thread")]
async fn the_next_page_does_not_wait_for_the_mailbox() {
    let it = served();
    let ask = json!({"query": "facture", "interpret": true, "limit": 10});
    let next = page(&it.api, ask.clone()).await.next.unwrap();
    let mailbox = Arc::clone(&it.mailbox);
    let (held, holding) = std::sync::mpsc::channel();
    let (free, freed) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _box = mailbox.lock().unwrap();
        held.send(()).unwrap();
        let _ = freed.recv();
    });
    holding.recv().unwrap();
    let mut second = ask;
    second["after"] = json!(next);
    let answer = tokio::time::timeout(Duration::from_secs(20), page(&it.api, second)).await;
    free.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(answer.expect("la page a attendu la boîte").rows.len(), 10);
}

/// Un filtre seul, sans mot, et un filtre mal écrit.
#[tokio::test]
async fn filters_apply_or_are_refused() {
    let it = served();
    let ask = json!({"query": "", "filters": {"person": {"address": "nadia@exemple.invalid", "role": "from"}}});
    let found = page(&it.api, ask).await;
    assert_eq!((found.rows.len(), found.total), (1, Some(1)));
    let applied = &found.interpretation.unwrap().applied[0];
    assert_eq!(applied.source, mailapi::souvenir::Source::Filter);
    let bad = json!({"query": "facture", "filters": {"annee": 2024}});
    let answer = call(&it.api, "search.query", bad).await;
    assert_eq!(
        answer["error"]["code"].as_i64(),
        Some(i64::from(mailapi::jsonrpc::INVALID_PARAMS))
    );
}

/// Le dossier de chaque résultat, demandé seul : la réponse d'avant ne change en rien d'autre, dans les
/// deux ordres, et un client d'avant la lit toujours.
#[tokio::test]
async fn the_folder_of_each_result_is_an_addition_and_nothing_else() {
    let it = served();
    for sort in ["relevance", "date"] {
        let plain = json!({"query": "facture", "limit": 40, "sort": sort});
        let before = call(&it.api, "search.query", plain.clone()).await["result"].clone();
        let mut asked = plain;
        asked["places"] = json!(true);
        let mut after = call(&it.api, "search.query", asked).await["result"].clone();
        let read: Recollected = serde_json::from_value(after.clone()).unwrap();
        assert_eq!(read.rows.len(), 31);
        for row in &read.rows {
            assert_eq!(row.places.len(), 1);
            assert_eq!(row.places[0].path, "INBOX");
            assert_eq!(row.places[0].kind, "inbox");
            assert_eq!(row.places[0].account, "Personnel");
        }
        let former: Result<mailapi::dto::Results, _> = serde_json::from_value(after.clone());
        assert_eq!(former.unwrap().count, 31);
        for row in after["rows"].as_array_mut().unwrap() {
            row.as_object_mut().unwrap().remove("places");
        }
        assert_eq!(after, before);
    }
}
