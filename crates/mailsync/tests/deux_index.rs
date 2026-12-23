//! Le courrier récupéré après coup et le texte des PDF, **pendant** la construction de l'index
//! tolérant et après : les deux index le reçoivent, et ni les filtres ni la purge n'en sont dérangés.
//!
//! Le serveur est `mailfake`, qui annonce un message sans le rendre, puis guérit. Le reste est ce
//! que `maild` enchaîne après une moisson : les filtres, puis l'index.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;
use std::net::TcpStream;

use camino::Utf8Path;
use mailcore::attachtext::PdfState;
use mailcore::filters::FilterStats;
use mailcore::index::upgrade::{Pace, Pass, advance, create_former_in, finish};
use mailcore::index::{Searcher, open_existing_in, pending};
use mailcore::store::filters::{Condition, Field, FilterSpec, Operator};
use mailcore::store::pdfs::{PdfRecord, Recorded};
use mailcore::{BlobHash, MessageId, Progress, Store};
use mailfake::{Config, Fault, Mailbox, Message, Omission, Server};
use mailsync::AccountReport;
use mailsync::client::Client;

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
    let writer = store.writer().unwrap();
    writer
        .upsert_imap_account(
            "Perso",
            &mailcore::Server {
                host: "imap.exemple.fr".to_owned(),
                port: 993,
                username: "marie@exemple.fr".to_owned(),
                auth: mailcore::AuthKind::Password,
                security: mailcore::Security::Tls,
            },
        )
        .unwrap();
    writer.commit().unwrap();
    create_former_in(&store.former_search_dir()).unwrap();
    (dir, store)
}

/// Les messages qui portent un PDF : la moisson marque les autres lus d'office.
const WITH_PDF: [u32; 2] = [82, 84];

fn message(n: u32) -> Message {
    let subject = format!("m{n:03}");
    let mut message = Message::simple(n, &subject);
    if WITH_PDF.contains(&n) {
        message.body = format!(
            "From: Marie <marie@exemple.fr>\r\nTo: Jean <jean@exemple.fr>\r\n\
             Subject: {subject}\r\nDate: Tue, 1 Sep 2026 10:00:00 +0200\r\n\
             Message-ID: <{n}@exemple.fr>\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"x\"\r\n\r\n\
             --x\r\nContent-Type: text/plain\r\n\r\nBonjour.\r\n\
             --x\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
             Content-Disposition: attachment; filename=\"a.pdf\"\r\n\r\n%PDF-1.4\r\n--x--\r\n"
        )
        .into_bytes();
    }
    message
}

/// La boîte de réception de 1 à `last`, moins `gone`, et des archives. `omitted` est annoncé et
/// jamais rendu.
fn server(last: u32, gone: Option<u32>, omitted: Option<u32>) -> Server {
    let inbox = (1..=last)
        .filter(|n| Some(*n) != gone)
        .map(message)
        .collect();
    let mut config = Config::with_inbox().with_move().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, inbox),
        Mailbox::new("Archives", 3_000, gone.into_iter().map(message).collect()),
    ]);
    if let Some(uid) = omitted {
        config = config.with_fault(Fault::OmitsBody {
            uid,
            how: Omission::Nil,
            once: false,
        });
    }
    Server::start(config).unwrap()
}

/// Ce que le job de synchronisation de `maild` fait : la moisson, les filtres, l'index.
fn pass(server: &Server, store: &Store) -> (AccountReport, FilterStats) {
    let stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(120)))
        .unwrap();
    let mut client = Client::greet(stream).unwrap();
    client.login("marie@exemple.fr", "secret").unwrap();
    let account = store.full_accounts().unwrap()[0].id;
    let report =
        mailsync::sync_account_over(&mut client, store, account, &Progress::new()).unwrap();
    let filtered = mailcore::filters::update(store, None, 1_000).unwrap();
    mailcore::index::update(store, &Progress::new()).unwrap();
    (report, filtered)
}

fn found_in(dir: &Utf8Path, query: &str) -> Vec<MessageId> {
    let (index, _) = open_existing_in(dir).unwrap();
    let hits = Searcher::open(&index).unwrap().search(query, 10).unwrap();
    hits.into_iter().map(|hit| hit.id).collect()
}

/// Le seul message que l'index d'avant trouve.
fn in_former(store: &Store, query: &str) -> MessageId {
    let hits = found_in(&store.former_search_dir(), query);
    assert_eq!(hits.len(), 1, "« {query} » dans l'index d'avant");
    hits[0]
}

/// Le même message, trouvé par les deux index.
fn in_both(store: &Store, query: &str) -> MessageId {
    let id = in_former(store, query);
    assert_eq!(
        found_in(&store.search_dir(), query),
        [id],
        "« {query} » dans l'index neuf"
    );
    id
}

/// Range le texte d'un PDF, comme l'extracteur, puis suit comme `Kind::Follow`.
fn read_pdf(store: &Store, id: MessageId, uid: u32, words: &str) {
    let record = PdfRecord::Read {
        rank: 0,
        hash: *blake(uid).as_bytes(),
        state: PdfState::Text,
        revision: 1,
        size: 1_000,
        text: Some(words.to_owned()),
    };
    assert_eq!(
        store.record_scan(id, blake(uid), &[record]).unwrap(),
        Recorded::Done { remarked: true }
    );
    mailcore::index::update(store, &Progress::new()).unwrap();
}

/// L'empreinte du message `uid`, tel que le serveur le rend.
fn blake(uid: u32) -> BlobHash {
    BlobHash::of(&message(uid).body)
}

#[test]
fn recovered_mail_and_pdf_texts_reach_both_indexes_during_the_build_and_after() {
    let (dir, store) = store();
    pass(&server(80, None, None), &store);
    let folder = |path: &str| {
        let all = store.folders().unwrap();
        all.into_iter().find(|it| it.path == path).unwrap().id
    };
    store
        .save_filter(
            None,
            &FilterSpec {
                account: store.full_accounts().unwrap()[0].id,
                name: "rangé".to_owned(),
                enabled: true,
                match_all: true,
                conditions: vec![Condition {
                    field: Field::Subject,
                    operator: Operator::Contains,
                    value: "m081".to_owned(),
                }],
                target: folder("Archives"),
            },
            1_000,
        )
        .unwrap();

    // Au milieu de la construction, par une autre connexion : une moisson où 82 manque, puis celle
    // qui le récupère, puis le texte de son PDF. Une purge des orphelins est refusée entre-temps.
    let other = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
    other.blobs().put(b"plus personne ne le designe").unwrap();
    let asked = Cell::new(0);
    let meanwhile = || {
        asked.set(asked.get() + 1);
        if asked.get() != 60 {
            return false;
        }
        let (report, filtered) = pass(&server(83, None, Some(82)), &other);
        assert_eq!(report.missing, [("INBOX".to_owned(), 1)]);
        assert_eq!((filtered.examined, filtered.staged), (2, 1));
        assert!(found_in(&other.former_search_dir(), "m082").is_empty());

        let (report, filtered) = pass(&server(83, None, None), &other);
        assert!(report.missing.is_empty());
        // Sous le repère des filtres, qui a suivi 83 : un message récupéré reste où il est.
        assert_eq!((filtered.examined, filtered.staged), (0, 0));
        let late = in_former(&other, "m082");
        in_former(&other, "m081");
        read_pdf(&other, late, 82, "un palimpseste");
        assert_eq!(in_former(&other, "palimpseste"), late);
        assert!(other.purge_orphan_blobs().is_err(), "purgé sous la passe");
        false
    };
    let pace = Pace {
        busy: &meanwhile,
        stop: &|| false,
        free: &|_| Ok(u64::MAX),
    };
    assert_eq!(
        advance(&store, &Progress::new(), &pace).unwrap(),
        Pass::Ready
    );
    assert!(asked.get() >= 60, "rien n'est arrivé pendant");
    assert!(pending(&store));
    assert!(finish(&store, &Progress::new()).unwrap());
    assert!(!pending(&store));

    let late = in_both(&store, "m082");
    assert_eq!(in_both(&store, "palimpseste"), late);
    in_both(&store, "m081");
    in_both(&store, "m083");
    assert_eq!(store.unindexed_total().unwrap(), 0);

    // Après la mise en service, le même manque : 81 a rejoint les archives, 84 se fait attendre.
    pass(&server(85, Some(81), Some(84)), &store);
    in_both(&store, "m085");
    assert!(found_in(&store.search_dir(), "m084").is_empty());
    let (_, filtered) = pass(&server(85, Some(81), None), &store);
    assert_eq!((filtered.examined, filtered.staged), (0, 0));
    let late = in_both(&store, "m084");
    read_pdf(&store, late, 84, "un incunable");
    assert_eq!(in_both(&store, "incunable"), late);
    in_both(&store, "m081");

    // Seul, le store se purge : l'orphelin part, tout le courrier reste lisible et trouvé.
    drop(other);
    assert_eq!(store.purge_orphan_blobs().unwrap().removed, 1);
    for uid in 1..=85 {
        assert!(store.blobs().contains(blake(uid)).unwrap(), "m{uid:03}");
    }
    in_both(&store, "m001");
    assert_eq!(store.unindexed_total().unwrap(), 0);
}
