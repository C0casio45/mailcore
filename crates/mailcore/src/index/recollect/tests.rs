//! Une petite boîte inventée, et ce qu'on y retrouve. Aujourd'hui : 29 décembre 2026.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::model::{AuthKind, MessageFlags, Security, Server};
use crate::store::write::NewMessage;

const TODAY: Day = mailcal::time::days_from_civil(2026, 12, 29);
const ME: &str = "camille@perso.invalid";

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    searcher: Searcher,
    ids: Vec<MessageId>,
}

/// Expéditeur, destinataire, jour, sujet, corps, pièce, dossier.
type Line = (
    &'static str,
    &'static str,
    (i32, u32, u32),
    &'static str,
    &'static str,
    bool,
    FolderKind,
);

const PAUL: &str = "\"Paul Durand\" <paul.durand@exemple.invalid>";
const OTHER_PAUL: &str = "\"Paul Lemoine\" <p.lemoine@atelier.invalid>";
const MARTINE: &str = "\"Martine Petit\" <mpetit@famille.invalid>";
const CAMILLE: &str = "\"Camille\" <camille@perso.invalid>";

const LINES: [Line; 10] = [
    // 0 : ce que « facture de Paul l'an dernier » cherche.
    (
        PAUL,
        CAMILLE,
        (2025, 5, 2),
        "Garage",
        "La facture du garage.",
        false,
        FolderKind::Inbox,
    ),
    // 1 : la bonne personne, la mauvaise année.
    (
        PAUL,
        CAMILLE,
        (2022, 5, 2),
        "Garage",
        "La facture du garage.",
        false,
        FolderKind::Inbox,
    ),
    // 2 : la bonne année, une autre personne, et tous les mots.
    (
        MARTINE,
        CAMILLE,
        (2025, 6, 2),
        "Facture",
        "Facture de Paul, comme l'an dernier.",
        false,
        FolderKind::Inbox,
    ),
    // 3 : l'homonyme.
    (
        OTHER_PAUL,
        CAMILLE,
        (2025, 9, 1),
        "Cadres",
        "La facture des cadres.",
        true,
        FolderKind::Inbox,
    ),
    // 4 : écrit à Martine, sans son nom.
    (
        CAMILLE,
        "mpetit@famille.invalid",
        (2026, 7, 10),
        "Vacances",
        "Tout va bien.",
        false,
        FolderKind::Sent,
    ),
    // 5 : une marque.
    (
        PAUL,
        CAMILLE,
        (2019, 1, 8),
        "Goûter",
        "Des barres mars pour le goûter.",
        false,
        FolderKind::Inbox,
    ),
    // 6 : reçu en mars.
    (
        MARTINE,
        CAMILLE,
        (2026, 3, 8),
        "Goûter",
        "Des barres au chocolat.",
        false,
        FolderKind::Trash,
    ),
    // 7 : sans date.
    (
        PAUL,
        CAMILLE,
        (1970, 1, 1),
        "Garage",
        "La facture du garage.",
        false,
        FolderKind::Inbox,
    ),
    // 8 : une adresse qui finit comme celle de Paul.
    (
        "\"Autre\" <jean.paul.durand@exemple.invalid>",
        CAMILLE,
        (2024, 1, 5),
        "Divers",
        "Une facture.",
        false,
        FolderKind::Inbox,
    ),
    (
        CAMILLE,
        PAUL,
        (2024, 2, 5),
        "Réponse",
        "Merci pour tout.",
        false,
        FolderKind::Sent,
    ),
];

fn boxed() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
    let mut ids = Vec::new();
    let writer = store.writer().unwrap();
    let account = writer
        .upsert_imap_account(
            "Personnel",
            &Server {
                host: "imap.perso.invalid".to_owned(),
                port: 993,
                username: ME.to_owned(),
                auth: AuthKind::Password,
                security: Security::Tls,
            },
        )
        .unwrap();
    for (at, (from, to, (year, month, day), subject, body, piece, kind)) in LINES.iter().enumerate()
    {
        let date = mailcal::time::days_from_civil(*year, *month, *day) * 86_400;
        let raw = format!(
            "From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\r\n{body} [{at}]\r\n"
        );
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let (name, address) = from.split_once(" <").unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: None,
                date,
                from_addr: address.trim_end_matches('>'),
                from_name: Some(name.trim_matches('"')),
                subject,
                size: raw.len() as u64,
                has_attachments: *piece,
            })
            .unwrap();
        let folder = writer.upsert_folder(account, kind.as_str(), *kind).unwrap();
        writer
            .insert_ref(id, folder, date, MessageFlags::empty())
            .unwrap();
        ids.push(id);
    }
    writer.commit().unwrap();
    crate::contacts::update(&store, &crate::Progress::new()).unwrap();
    crate::index::update(&store, &crate::Progress::new()).unwrap();
    let (index, _) = crate::index::open_or_create(&store).unwrap();
    let searcher = Searcher::open(&index).unwrap();
    Fixture {
        _dir: dir,
        store,
        searcher,
        ids,
    }
}

impl Fixture {
    fn ask(&self, query: &str, change: impl FnOnce(&mut Ask<'_>)) -> Recollection {
        let filters = Filters::default();
        let mut ask = Ask {
            query,
            as_words: &[],
            filters: &filters,
            order: Order::Relevance,
            limit: 100,
        };
        change(&mut ask);
        self.searcher
            .recollect(&self.store, &Clock::utc(TODAY), &ask)
            .unwrap()
    }

    fn filtered(&self, query: &str, filters: &Filters) -> Vec<usize> {
        let ask = Ask {
            query,
            as_words: &[],
            filters,
            order: Order::Relevance,
            limit: 100,
        };
        self.lines(
            &self
                .searcher
                .recollect(&self.store, &Clock::utc(TODAY), &ask)
                .unwrap(),
        )
    }

    fn lines(&self, found: &Recollection) -> Vec<usize> {
        found
            .found
            .iter()
            .map(|it| self.ids.iter().position(|id| *id == it.id).unwrap())
            .collect()
    }
}

#[test]
fn a_person_and_a_year_come_first_and_nothing_is_lost() {
    let it = boxed();
    let found = it.ask("facture de Paul l'an dernier", |_| {});
    let lines = it.lines(&found);
    // Les deux Paul de 2025, et le message qui porte tous les mots, avant tout le reste.
    let mut head = lines[..3].to_vec();
    head.sort_unstable();
    assert_eq!(head, [0, 2, 3], "{lines:?}");
    assert_ne!(lines[0], 2, "la lecture claire commence : {lines:?}");
    assert_eq!(found.complete, 3);
    assert!(found.found[..3].iter().all(|it| it.all));
    assert!(found.found[3..].iter().all(|it| !it.all));
    assert_eq!(found.total, found.found.len() as u64);
    // L'invariant : rien de ce que les mots seuls trouvent ne manque.
    for hit in it
        .searcher
        .search("facture de Paul l'an dernier", 100)
        .unwrap()
    {
        assert!(found.found.iter().any(|it| it.id == hit.id));
    }
}

#[test]
fn a_doubtful_reading_leaves_the_first_result_where_it_was() {
    let it = boxed();
    let lines = it.lines(&it.ask("barres mars", |_| {}));
    assert_eq!(lines, [5, 6]);
    // Le contrôle inverse : dite clairement, l'époque passe devant.
    let lines = it.lines(&it.ask("barres en mars", |_| {}));
    assert_eq!(lines, [6, 5]);
    // Et rendue à la lettre, elle n'est plus lue.
    let found = it.ask("barres en mars", |ask| ask.as_words = &[Kind::Period]);
    assert!(found.understood.is_empty());
    assert_eq!(it.lines(&found), [5, 6]);
}

#[test]
fn namesakes_are_all_searched_and_all_named() {
    let it = boxed();
    let found = it.ask("facture de Paul", |_| {});
    let What::Person { role, people, .. } = &found.understood[0].what else {
        panic!("une personne");
    };
    assert_eq!(*role, Role::From);
    let mut names: Vec<_> = people.iter().map(|it| it.address.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["p.lemoine@atelier.invalid", "paul.durand@exemple.invalid"]
    );
    let lines = it.lines(&found);
    assert!(
        [0, 1, 3, 7].iter().all(|line| lines[..6].contains(line)),
        "{lines:?}"
    );
}

#[test]
fn a_recipient_without_a_name_is_found_by_the_name_the_book_knows() {
    let it = boxed();
    let found = it.ask("ce que j'ai envoyé à Martine cet été", |_| {});
    assert_eq!(it.lines(&found)[0], 4);
    assert_eq!(found.understood.len(), 3);
    assert_eq!(found.words.len(), 0);
}

#[test]
fn operators_are_never_interpreted() {
    let it = boxed();
    for query in [
        "\"de Paul\"",
        "from:paul facture",
        "facture -garage",
        "+facture +2025",
    ] {
        let found = it.ask(query, |_| {});
        let plain: Vec<MessageId> = it
            .searcher
            .search(query, 100)
            .unwrap()
            .iter()
            .map(|hit| hit.id)
            .collect();
        let ids: Vec<MessageId> = found.found.iter().map(|it| it.id).collect();
        assert_eq!(ids, plain, "{query}");
        assert!(found.understood.is_empty(), "{query}");
        assert_eq!(found.total, plain.len() as u64);
    }
}

#[test]
fn what_is_chosen_by_hand_filters() {
    let it = boxed();
    let paul = |role| Filters {
        person: Some((
            Target::Address("paul.durand@exemple.invalid".to_owned()),
            role,
        )),
        ..Filters::default()
    };
    let mut lines = it.filtered("facture", &paul(Role::From));
    lines.sort_unstable();
    // Ni l'homonyme, ni l'adresse qui finit pareil.
    assert_eq!(lines, [0, 1, 7]);
    assert_eq!(it.filtered("", &paul(Role::To)), [9]);
    let sender = Filters {
        person: Some((Target::Message(it.ids[3]), Role::From)),
        ..Filters::default()
    };
    assert_eq!(it.filtered("", &sender), [3]);
    // Une époque : du plus récent au plus ancien, et rien sans date.
    let old = Filters {
        until: Some(mailcal::time::days_from_civil(2023, 1, 1)),
        ..Filters::default()
    };
    assert_eq!(it.filtered("", &old), [1, 5]);
    let piece = Filters {
        attachment: Some(Piece::Any),
        ..Filters::default()
    };
    assert_eq!(it.filtered("facture", &piece), [3]);
    let clean = Filters {
        without_bin: true,
        ..Filters::default()
    };
    assert_eq!(it.filtered("barres", &clean), [5]);
    // Un filtre tient aussi devant une requête à opérateurs, et le genre choisi n'est plus lu.
    assert_eq!(it.filtered("+facture", &sender), [3]);
    assert!(it.filtered("", &Filters::default()).is_empty());
}

#[test]
fn by_date_the_newest_first_and_the_undated_last() {
    let it = boxed();
    let found = it.ask("facture", |ask| ask.order = Order::Date);
    assert_eq!(it.lines(&found), [3, 2, 0, 8, 1, 7]);
    let cut = it.ask("facture", |ask| {
        ask.order = Order::Date;
        ask.limit = 2;
    });
    assert_eq!((it.lines(&cut), cut.total), (vec![3, 2], 6));
    let none = it.ask("facture de Paul", |ask| ask.limit = 0);
    assert!(none.found.is_empty());
}

#[test]
fn neighbours_by_meaning_obey_what_was_understood() {
    let it = boxed();
    let found = it.ask("facture de Paul l'an dernier", |_| {});
    let near = [it.ids[1], it.ids[3], it.ids[4], it.ids[0]];
    assert_eq!(
        it.searcher.among(&found, &near).unwrap(),
        [it.ids[3], it.ids[0]]
    );
    // Rien de compris : rien n'est écarté.
    let found = it.ask("facture", |_| {});
    assert_eq!(it.searcher.among(&found, &near).unwrap(), near);
}

/// Une saisie hostile ou absurde rend une réponse ou un refus, jamais une panique.
#[test]
fn hostile_queries_are_bounded() {
    let it = boxed();
    for query in [
        "de Paul ".repeat(120),
        "l'l'l'l'l' d'd'd'".to_owned(),
        "à\u{a0}Paul\u{2003}l\u{2019}an dernier 🙂".to_owned(),
        "il y a 99 ans".to_owned(),
        "31 février 2024".to_owned(),
        "en en en en au au mars mars".to_owned(),
        "dans le dossier".to_owned(),
        "@ @a a@ a@b.".to_owned(),
        "que j'ai".to_owned(),
        "entre et".to_owned(),
        "…".to_owned(),
    ] {
        let found = it.ask(&query, |_| {});
        for one in &found.understood {
            assert!(query.get(one.span.clone().unwrap()).is_some(), "{query}");
        }
    }
    let ask = Ask {
        query: &"a".repeat(1_001),
        as_words: &[],
        filters: &Filters::default(),
        order: Order::Relevance,
        limit: 10,
    };
    assert!(
        it.searcher
            .recollect(&it.store, &Clock::utc(TODAY), &ask)
            .is_err()
    );
}

#[test]
fn a_message_knows_where_it_is_kept() {
    let it = boxed();
    let places = it.store.places(it.ids[4]).unwrap();
    assert_eq!(places.len(), 1);
    assert_eq!(places[0].folder.kind, FolderKind::Sent);
    assert_eq!(places[0].account, "Personnel");
}
