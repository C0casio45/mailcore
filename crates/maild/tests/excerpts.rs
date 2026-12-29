//! `search.excerpts` : le passage à montrer sous un résultat, et tout ce qui ne doit pas en sortir.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use camino::Utf8PathBuf;
use mailapi::souvenir::{Excerpt, Excerpts};
use mailcore::attachtext::PdfState;
use mailcore::store::pdfs::PdfRecord;
use mailcore::store::write::NewMessage;
use mailcore::{FolderKind, Mailbox, MessageFlags, MessageId, Progress, Store};
use maild::api::jsonrpc::Api;
use serde_json::{Value, json};

struct Served {
    _dir: tempfile::TempDir,
    root: Utf8PathBuf,
    mailbox: Arc<Mutex<Mailbox>>,
    api: Api,
}

const PLAIN: &str = "Content-Type: text/plain; charset=utf-8\r\n\r\n";
const HTML: &str = "Content-Type: text/html; charset=utf-8\r\n\r\n";

/// Une boîte de ces messages : les en-têtes de contenu et le corps de chacun, et le texte d'un PDF joint.
fn served(messages: &[(Vec<u8>, Option<&str>)]) -> Served {
    let dir = tempfile::tempdir().unwrap();
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
    let store = Store::open(&root).unwrap();
    for (at, (rest, pdf)) in messages.iter().enumerate() {
        let mut raw = format!(
            "From: Paul <paul@exemple.invalid>\r\nTo: camille@perso.invalid\r\nSubject: Sujet {at}\r\n\
             MIME-Version: 1.0\r\n"
        )
        .into_bytes();
        raw.extend_from_slice(rest);
        let blob = store.blobs().put(&raw).unwrap().hash;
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
                from_addr: "paul@exemple.invalid",
                from_name: Some("Paul"),
                subject: "Sujet",
                size: raw.len() as u64,
                has_attachments: pdf.is_some(),
            })
            .unwrap();
        writer
            .insert_ref(id, folder, 1_700_000_000, MessageFlags::SEEN)
            .unwrap();
        writer.commit().unwrap();
        assert_eq!(id, MessageId(i64::try_from(at).unwrap() + 1));
        if let Some(text) = pdf {
            store
                .record_scan(
                    id,
                    blob,
                    &[PdfRecord::Read {
                        rank: 0,
                        hash: *blob.as_bytes(),
                        state: PdfState::Text,
                        revision: 1,
                        size: 9,
                        text: Some((*text).to_owned()),
                    }],
                )
                .unwrap();
        }
    }
    mailcore::index::update(&store, &Progress::new()).unwrap();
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

fn message(head: &str, body: &str) -> (Vec<u8>, Option<&'static str>) {
    (format!("{head}{body}").into_bytes(), None)
}

async fn call(api: &Api, method: &str, params: Value) -> Value {
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let text = api.handle_message(&request.to_string()).await.unwrap();
    serde_json::from_str(&text).unwrap()
}

/// Les extraits de tous ces messages, redemandés jusqu'au dernier.
async fn excerpts(api: &Api, ids: std::ops::RangeInclusive<i64>, words: &[&str]) -> Vec<Excerpt> {
    let mut left: Vec<i64> = ids.collect();
    let mut out = Vec::new();
    while !left.is_empty() {
        let response = call(api, "search.excerpts", json!({"ids": left, "words": words})).await;
        let said: Excerpts = serde_json::from_value(response["result"].clone())
            .unwrap_or_else(|why| panic!("{why} : {response}"));
        assert!(!said.excerpts.is_empty(), "aucun progrès");
        left = said.pending;
        out.extend(said.excerpts);
    }
    out
}

fn marked(it: &Excerpt) -> Vec<&str> {
    let text = it.text.as_deref().unwrap_or_default();
    it.marks
        .iter()
        .map(|(from, to)| &text[*from..*to])
        .collect()
}

fn text(it: &Excerpt) -> &str {
    it.text.as_deref().unwrap_or_default()
}

/// Deux corps dont l'écran montre le second.
fn alternative(plain: &str, html: &str) -> String {
    format!(
        "Content-Type: multipart/alternative; boundary=\"b\"\r\n\r\n--b\r\n{PLAIN}{plain}\r\n--b\r\n\
         {HTML}{html}\r\n--b--\r\n"
    )
}

#[tokio::test]
async fn the_excerpt_is_what_the_screen_shows_and_never_what_a_message_hides() {
    let it = served(&[
        message(
            PLAIN,
            "Bonjour,\r\n\r\nvoici la facture du ramoneur.\r\n> Merci",
        ),
        message(
            HTML,
            "<p>Votre <b>facture</b> est <a href=\"https://piste.invalid/ramoneur\">ici</a>.</p>\
             <div style=\"display:none\">ramoneur caché</div><p style=\"font-size:0\">ramoneur nul</p>\
             <!-- ramoneur commenté --><title>ramoneur titre</title>",
        ),
        message(
            "",
            &alternative("la facture du ramoneur", "<p>Rien à voir.</p>"),
        ),
        message(HTML, "<title>facture</title><style>.facture{}</style>"),
    ]);
    let said = excerpts(&it.api, 1..=4, &["factures", "ramoneur"]).await;
    assert_eq!(
        text(&said[0]),
        "Bonjour, voici la facture du ramoneur. Merci"
    );
    assert_eq!(marked(&said[0]), ["facture", "ramoneur"]);
    assert_eq!(text(&said[1]), "Votre facture est ici.");
    assert_eq!(marked(&said[1]), ["facture"]);
    // La recherche les trouve pourtant : l'index prend tous les mots.
    let found = call(&it.api, "search.query", json!({"query": "ramoneur"})).await;
    assert_eq!(found["result"]["count"], 3, "{found}");
    for hidden in &said[2..] {
        assert_eq!((text(hidden), hidden.in_attachment), ("", false));
    }
    // Ce qui est montré est dans le corps que l'application affiche.
    for (id, said) in (1..).zip(&said[..2]) {
        let shown = call(&it.api, "messages.get", json!({"id": id})).await;
        let body = shown["result"]["body"].as_str().unwrap().to_owned();
        for word in marked(said) {
            assert!(body.contains(word), "{word} : {body}");
        }
    }
}

#[tokio::test]
async fn a_word_in_a_pdf_is_a_yes_and_its_text_never_leaves() {
    let mixed = "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n\
                 Content-Type: text/plain; charset=utf-8\r\n\r\nLe devis est joint.\r\n--b\r\n\
                 Content-Type: application/pdf; name=\"d.pdf\"\r\n\r\nx\r\n--b--\r\n";
    let secret = Some("Devis secret : ramonage du conduit, quatre cents euros");
    let it = served(&[
        (mixed.as_bytes().to_vec(), secret),
        message(PLAIN, "Le devis, sans pièce."),
        // Un mot que seul un HTML cache n'est pas « dans une pièce jointe ».
        message(HTML, "<p>Bonjour</p><p style=\"display:none\">ramonage</p>"),
    ]);
    let said = excerpts(&it.api, 1..=3, &["devis", "ramonage"]).await;
    assert_eq!(text(&said[0]), "Le devis est joint.");
    assert!(said[0].in_attachment);
    assert!(!said[1].in_attachment && !said[2].in_attachment);
    let raw = call(
        &it.api,
        "search.excerpts",
        json!({"ids": [1], "words": ["ramonage"]}),
    )
    .await;
    assert_eq!(
        raw["result"],
        json!({"excerpts": [{"id": 1, "in_attachment": true}]})
    );
}

/// Un message hostile ou absent ne montre rien, et les autres si. Rien n'en est dit au journal.
#[tokio::test]
async fn a_broken_message_costs_only_itself_and_says_nothing() {
    let nested = format!("{}<p>devis</p>", "<div><table><tr><td>".repeat(20_000));
    let boundary = "--b\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n".repeat(3_000);
    let it = served(&[
        message(PLAIN, "le devis est là"),
        (
            b"\xff\xfe\0\0\r\n\r\n\xc3\x28 devis \xf0\x9f".to_vec(),
            None,
        ),
        message(HTML, &nested),
        message(
            HTML,
            &format!("<p>devis {}</p>", "<b>x</b>&amp;".repeat(300_000)),
        ),
        message(
            "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
            &boundary,
        ),
        message(
            "Content-Type: text/html; charset=utf-7\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n",
            "PHA+ZGV2aXM8L3A+===*",
        ),
        message(PLAIN, &"devis ".repeat(400_000)),
        message(PLAIN, "le devis est là aussi"),
        message(PLAIN, "devis effacé"),
        message(PLAIN, "devis abîmé"),
    ]);
    let store = Store::open_reader(&it.root).unwrap();
    let file = |id| {
        let hash = store.message(MessageId(id)).unwrap().unwrap().blob;
        let name = hash.to_string();
        walk(&it.root).into_iter().find(|path| {
            let path = path.as_str().replace(['\\', '/'], "");
            path.contains(&name) || path.contains(&name[2..])
        })
    };
    std::fs::remove_file(file(9).unwrap()).unwrap();
    std::fs::write(file(10).unwrap(), b"pas du zstd").unwrap();

    let started = Instant::now();
    let said = excerpts(&it.api, 1..=11, &["devis"]).await;
    assert_eq!(said.len(), 11);
    assert_eq!(text(&said[0]), "le devis est là");
    assert_eq!(text(&said[7]), "le devis est là aussi");
    for missing in &said[8..] {
        assert_eq!(text(missing), "", "{}", missing.id);
    }
    // Large : la machine d'essai compile autre chose. Une lecture sans borne se compterait en minutes.
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
}

fn walk(dir: &camino::Utf8Path) -> Vec<Utf8PathBuf> {
    let mut out = Vec::new();
    for entry in dir.read_dir_utf8().unwrap() {
        let path = entry.unwrap().into_path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// Lu en partie, un message ne montre que ce dont on est sûr que l'écran le montre.
#[tokio::test]
async fn a_huge_message_shows_its_html_and_never_the_text_part_alone() {
    let piece = "QUJD".repeat(1_500_000);
    let with = |first: &str| {
        format!(
            "Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n{first}\r\n--b\r\n\
             Content-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n\r\n{piece}\r\n--b\r\n\
             {HTML}<p>L'écran montre ceci.</p>\r\n--b--\r\n"
        )
    };
    let it = served(&[
        message("", &with(&format!("{HTML}<p>le devis</p>"))),
        message("", &with(&format!("{PLAIN}le devis"))),
    ]);
    let said = excerpts(&it.api, 1..=2, &["devis"]).await;
    assert_eq!(text(&said[0]), "le devis");
    assert_eq!(text(&said[1]), "");
}

#[tokio::test]
async fn what_is_asked_is_bounded_and_the_capability_is_announced() {
    let it = served(&[message(PLAIN, "le devis")]);
    let ask = |ids: Vec<i64>, words: Value| {
        call(
            &it.api,
            "search.excerpts",
            json!({"ids": ids, "words": words}),
        )
    };
    assert!(ask((1..=21).collect(), json!(["devis"])).await["error"]["code"] == -32602);
    assert!(ask(vec![1], json!(["x".repeat(2_000)])).await["error"]["code"] == -32602);
    assert!(ask(vec![1], json!("devis")).await["error"]["code"] == -32602);
    let said = ask(vec![1, 1, -4, i64::MAX], json!(["devis"])).await;
    let said: Excerpts = serde_json::from_value(said["result"].clone()).unwrap();
    let ids: Vec<i64> = said.excerpts.iter().map(|it| it.id).collect();
    assert_eq!(ids, [1, 1, -4, i64::MAX]);
    assert_eq!(text(&said.excerpts[2]), "");
    // Aucun mot : rien, et aucun message n'est lu.
    let said = ask(vec![1], json!([])).await;
    assert_eq!(said["result"], json!({"excerpts": [{"id": 1}]}));
    let hello = call(&it.api, "server.hello", Value::Null).await;
    let features = hello["result"]["search_features"].as_array().unwrap();
    assert!(features.contains(&json!("excerpts")));
}

/// Ni la boîte ni la recherche n'attendent les extraits ; eux n'attendent la boîte que pour l'index.
#[tokio::test(flavor = "multi_thread")]
async fn excerpts_are_read_without_the_mailbox() {
    let heavy = format!(
        "<p>devis</p>{}",
        "<p>du texte <b>gras</b></p>".repeat(30_000)
    );
    let messages: Vec<_> = (0..20).map(|_| message(HTML, &heavy)).collect();
    let it = served(&messages);
    // La connexion à part s'ouvre à la première demande.
    let _ = excerpts(&it.api, 1..=1, &["devis"]).await;
    let api = it.api.clone();
    // Un seul appel : sur plusieurs, une boîte tenue le temps de chacun paraîtrait libre.
    let ask = json!({"ids": (1..=20).collect::<Vec<i64>>(), "words": ["devis"]});
    let reading = tokio::spawn(async move { call(&api, "search.excerpts", ask).await });
    let mut longest = Duration::ZERO;
    let mut tries = 0;
    let started = Instant::now();
    while !reading.is_finished() {
        let at = Instant::now();
        drop(it.mailbox.lock().unwrap());
        longest = longest.max(at.elapsed());
        tries += 1;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let whole = started.elapsed();
    let said = reading.await.unwrap();
    assert!(
        !said["result"]["excerpts"].as_array().unwrap().is_empty(),
        "{said}"
    );
    assert!(tries > 5, "les extraits sont finis trop vite pour l'essai");
    assert!(
        longest < whole / 4,
        "la boîte est restée prise {longest:?} sur {whole:?}"
    );
}
