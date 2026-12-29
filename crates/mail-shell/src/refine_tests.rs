//! La recherche d'un service qui comprend la demande, et celle d'un service qui ne sait pas.

#![allow(clippy::unwrap_used)]

use mailapi::souvenir::{self, KindName, Params, Recollected, RoleName};
use serde_json::{Value, json};

use super::moving::tests::row;
use super::search_tests::{SMALL, WIDE, Window, says};
use super::*;
use crate::settle::tests::click;

/// Ce qu'un service annonce.
fn announce(window: &mut Window, features: &[&str]) {
    window.it.say(Reply::Hello(dto::Hello {
        search_features: features.iter().map(|it| (*it).to_owned()).collect(),
        ..super::panes::tests::hello()
    }));
}

/// La fenêtre devant un service d'aujourd'hui.
fn modern(size: egui::Vec2) -> Window {
    let mut window = Window::new(size);
    announce(&mut window, &souvenir::FEATURES);
    window
}

/// Les demandes de recherche parties depuis la dernière fois.
fn sent(window: &Window) -> Vec<Params> {
    let search = |it| match it {
        Request::Search(it) => Some(*it),
        _ => None,
    };
    window.it.take().into_iter().filter_map(search).collect()
}

/// La réponse telle qu'elle arrive, à la recherche en attente.
fn answer(window: &mut Window, answer: Value) -> Vec<(String, egui::Pos2)> {
    let asked = window.it.shell.searching.clone().unwrap();
    let results: Recollected = serde_json::from_value(answer).unwrap();
    window.it.say(Reply::Search {
        asked: Box::new(asked),
        results: Box::new(results),
    });
    window.rest()
}

/// Une ligne, et où elle est rangée : le dossier, son chemin, son rôle, le compte.
fn line(id: i64, place: Option<(i64, &str, &str, i64)>) -> Value {
    let mut out = serde_json::to_value(row(id)).unwrap();
    if let Some((folder, path, kind, account)) = place {
        out["places"] = json!([{
            "folder": folder, "path": path, "kind": kind,
            "account": format!("compte-{account}"), "account_id": account,
        }]);
    }
    out
}

/// Le dossier se lit sur la ligne, corbeille et indésirables compris ; la réception, non.
#[test]
fn a_result_says_where_it_is_kept() {
    for size in [WIDE, SMALL] {
        let mut window = modern(size);
        window.search("facture");
        assert!(sent(&window)[0].places, "le dossier se demande");
        let rows = json!([
            line(201, Some((6, "Trash", "trash", 1))),
            line(202, Some((7, "Clients/Fontaine", "other", 1))),
            line(203, Some((14, "INBOX", "inbox", 2))),
            line(204, None),
        ]);
        let found = json!({"rows": rows, "count": 4, "truncated": false, "search_available": true});
        let texts = answer(&mut window, found);
        // La colonne de gauche nomme aussi les comptes.
        let near = |label: &str, subject: &str| {
            let at = |it: &str| {
                let found = texts.iter().filter(|t| t.0.contains(it));
                found.map(|it| it.1.y).collect::<Vec<f32>>()
            };
            let lines = at(subject);
            let near = |a: &f32| lines.iter().any(|b| (a - b).abs() < 6.0);
            at(label).iter().any(near)
        };
        assert!(
            near("compte-1, Corbeille", "Sujet 201"),
            "{size:?} {texts:?}"
        );
        assert!(
            near("compte-1, Fontaine", "Sujet 202")
                && near("compte-2", "Sujet 203")
                && !says(&texts, "Clients/"),
            "{size:?} {texts:?}"
        );
        assert!(!says(&texts, "INBOX"));
    }
}

/// Un service ancien : la demande d'avant, au mot près, et rien d'inventé à l'écran.
#[test]
fn an_old_service_keeps_the_search_of_before() {
    let mut window = Window::new(WIDE);
    announce(&mut window, &[]);
    window.search("facture 2023");
    let asked = sent(&window).remove(0);
    let (_, method, params) = crate::worker::describe(&Request::Search(Box::new(asked)));
    assert_eq!(method, mailapi::method::SEARCH_QUERY);
    assert_eq!(params, json!({"query": "facture 2023", "limit": 200}));
    let old = json!({"rows": [line(201, None)], "count": 1, "truncated": false,
        "search_available": true});
    let texts = answer(&mut window, old);
    assert!(
        says(&texts, "1 message contient « facture 2023 »"),
        "{texts:?}"
    );
    assert!(window.it.shell.found.said.places.is_empty());
}

/// Un morceau compris.
fn applied(kind: &str, text: &str, span: (usize, usize), more: Value) -> Value {
    let mut out = json!({"kind": kind, "source": "query", "clear": true, "text": text,
        "span": [span.0, span.1]});
    for (key, value) in more.as_object().unwrap() {
        out[key] = value.clone();
    }
    out
}

fn claire(text: &str, span: (usize, usize)) -> Value {
    let people = json!([{"name": "Claire Fontaine", "address": "claire@exemple.invalid"}]);
    applied(
        "person",
        text,
        span,
        json!({"role": "from", "people": people}),
    )
}

fn of_2023(span: (usize, usize)) -> Value {
    let days = json!({"since": "2023-01-01", "until": "2024-01-01"});
    applied("period", "2023", span, days)
}

/// Des lignes de ces numéros, qui ont cela de la demande.
fn matching(ids: impl IntoIterator<Item = i64>, matched: &str) -> Vec<Value> {
    let one = |id| {
        let mut out = line(id, Some((14, "INBOX", "inbox", 2)));
        out["match"] = json!(matched);
        out["unread"] = json!(false);
        out
    };
    ids.into_iter().map(one).collect()
}

/// Une réponse qui a compris.
fn understood(rows: Vec<Value>, applied: Value, words: Value, complete: u64, total: u64) -> Value {
    json!({"rows": rows, "count": rows.len(), "truncated": false, "search_available": true,
        "interpretation": {"applied": applied, "words": words},
        "total": total, "total_exact": true, "complete": complete})
}

/// « facture de claire 2023 », comprise et affichée.
fn labelled(size: egui::Vec2) -> (Window, Vec<(String, egui::Pos2)>) {
    let mut window = modern(size);
    window.search("facture de claire 2023");
    let first = sent(&window).remove(0);
    assert!(first.interpret && first.filters.is_none(), "{first:?}");
    let mut rows = matching(201..=202, "all");
    rows.extend(matching(211..=213, "some"));
    let labels = json!([claire("de claire", (8, 17)), of_2023((18, 22))]);
    let texts = answer(
        &mut window,
        understood(rows, labels, json!(["facture"]), 2, 3 + 2),
    );
    (window, texts)
}

fn at(texts: &[(String, egui::Pos2)], label: &str) -> egui::Pos2 {
    crate::settle::tests::place(texts, label)
}

/// Ce qui a été compris se lit, et la liste sépare ce qui a tout de ce à quoi il manque quelque chose.
#[test]
fn what_was_understood_is_shown_above_two_groups() {
    for size in [WIDE, SMALL] {
        let (_, texts) = labelled(size);
        for label in ["De : Claire Fontaine", "2023", "Préciser"] {
            assert!(at(&texts, label).y < at(&texts, "Sujet 201").y, "{label}");
        }
        let all = at(&texts, "2 messages où tout y est").y;
        let some = at(&texts, "3 messages où il manque quelque chose").y;
        assert!(all < at(&texts, "Sujet 201").y && at(&texts, "Sujet 202").y < some);
        assert!(some < at(&texts, "Sujet 211").y);
    }
}

/// Retirée à la souris, l'étiquette relance avec ses mots à la lettre ; le texte, lui, ne bouge pas.
#[test]
fn a_label_taken_away_searches_its_words_as_written() {
    let (mut window, texts) = labelled(WIDE);
    let label = at(&texts, "De : Claire Fontaine");
    let cross = texts
        .iter()
        .filter(|it| it.0 == "×" && (it.1.y - label.y).abs() < 8.0)
        .min_by(|a, b| a.1.x.total_cmp(&b.1.x))
        .unwrap()
        .1;
    window.frame(click(cross));
    window.rest();
    let asked = sent(&window);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].as_words, [KindName::Person]);
    assert_eq!(asked[0].query, "facture de claire 2023");
    // La suivante, le même texte : c'est encore à la lettre. Un autre texte repart de rien.
    window.it.shell.run_search();
    assert_eq!(sent(&window)[0].as_words, [KindName::Person]);
    window.search("facture de claire");
    assert!(sent(&window)[0].as_words.is_empty());
}

/// Suppr retire l'étiquette qui a le focus, et ne met aucun message à la corbeille.
#[test]
fn the_delete_key_on_a_label_files_nothing() {
    let (mut window, _) = labelled(WIDE);
    window.it.shell.selected = Some(201);
    let focus = |window: &Window| {
        window.ctx.memory(egui::Memory::focused).is_some()
            && !window.it.shell.row_focused
            && !window.ctx.text_edit_focused()
    };
    // Tab jusqu'à un élément de la ligne des étiquettes.
    let mut tries = 0;
    let removed = loop {
        window.press(egui::Key::Tab);
        tries += 1;
        assert!(tries < 40, "aucune étiquette ne se prend avec Tab");
        if !focus(&window) || !window.it.shell.refining.on_a_label() {
            continue;
        }
        window.press(egui::Key::Delete);
        break window.it.take();
    };
    assert!(
        removed.iter().any(|it| matches!(it, Request::Search(_))),
        "{removed:?}"
    );
    assert!(!removed.iter().any(|it| matches!(it, Request::Moves(_))));
}

/// Une lecture douteuse se montre comme telle, et ne dit pas que rien d'autre n'existe.
#[test]
fn a_doubtful_reading_says_so() {
    let mut window = modern(WIDE);
    window.search("rue Paul Bert");
    let people = json!([{"name": "Paul Bert", "address": "paul@exemple.invalid"}]);
    let more = json!({"clear": false, "role": "with", "people": people});
    let labels = json!([applied("person", "Paul Bert", (4, 13), more)]);
    let rows = matching(201..=201, "all");
    let texts = answer(&mut window, understood(rows, labels, json!(["rue"]), 1, 1));
    assert!(says(&texts, "Avec : Paul Bert, peut-être"), "{texts:?}");
    assert!(says(&texts, "1 message où tout y est"));
}

/// Les deux ordres de grandeur : le total est celui de la liste, et la suite s'ajoute dessous.
#[test]
fn the_next_page_comes_by_scrolling_and_the_total_was_already_right() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    let mut first = understood(
        matching(201..=400, "all"),
        json!([]),
        json!(["facture"]),
        1_230,
        1_234,
    );
    first["next"] = json!("7-200");
    first["truncated"] = json!(true);
    let texts = answer(&mut window, first);
    assert!(
        says(&texts, "1\u{202f}230 messages contiennent « facture »"),
        "{texts:?}"
    );
    assert!(
        sent(&window).is_empty(),
        "la suite ne part pas avant qu'on y aille"
    );
    window.scroll(200.0 * 28.0);
    let asked = sent(&window);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].after.as_deref(), Some("7-200"));
    // Une ligne archivée pendant ce temps : la page qui arrive est encore la bonne.
    let mut second = understood(
        matching(400..=450, "all"),
        json!([]),
        json!(["facture"]),
        1_230,
        1_234,
    );
    second["rows"]
        .as_array_mut()
        .unwrap()
        .extend(matching(500..=503, "some"));
    page(&mut window, asked[0].clone(), second);
    let shown = window.it.shell.visible().iter().map(|it| it.id);
    let shown: Vec<i64> = shown.collect();
    assert_eq!(shown.len(), 254, "le 400 ne revient pas deux fois");
    assert_eq!(shown[199..202], [400, 401, 402]);
    window.scroll(300.0 * 28.0);
    assert!(says(&window.rest(), "4 messages avec une partie des mots"));
    assert!(sent(&window).is_empty(), "la liste est finie");
}

fn page(window: &mut Window, asked: Params, results: Value) {
    window.it.say(Reply::Search {
        asked: Box::new(asked),
        results: Box::new(serde_json::from_value(results).unwrap()),
    });
    window.rest();
}

/// Deux cents lignes, et une suite.
fn long(window: &mut Window) {
    let mut first = understood(
        matching(201..=400, "all"),
        json!([]),
        json!(["facture"]),
        300,
        300,
    );
    first["next"] = json!("7-200");
    answer(window, first);
}

/// Une liste que le service ne garde plus se redemande une fois, puis le dit. Elle ne se vide pas.
#[test]
fn a_list_the_service_forgot_is_asked_again_once() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    let lost = |window: &mut Window, transport: bool| {
        window.scroll(200.0 * 28.0);
        let asked = sent(window);
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].after.is_some());
        window.it.say(Reply::MoreLost {
            asked: Box::new(asked[0].clone()),
            message: "oubliée".to_owned(),
            transport,
        });
        window.rest();
        assert_eq!(window.it.shell.visible().len(), 200, "la liste reste");
    };
    lost(&mut window, false);
    let again = sent(&window);
    assert!(again.len() == 1 && again[0].after.is_none(), "{again:?}");
    long(&mut window);
    lost(&mut window, false);
    assert!(sent(&window).is_empty(), "une fois, pas sans fin");
    assert!(says(
        &window.rest(),
        "La suite de la liste n'a pas pu être lue"
    ));
    window.click("Réessayer");
    lost_again(&mut window);
    assert!(sent(&window)[0].after.is_none(), "un geste la redemande");
}

/// La suite que « Réessayer » vient de demander est refusée elle aussi.
fn lost_again(window: &mut Window) {
    let asked = sent(window).remove(0);
    assert!(asked.after.is_some());
    window.it.say(refused(asked));
    window.rest();
}

/// Coupée, la suite attend le retour du service au lieu de se redemander à chaque image.
#[test]
fn a_cut_during_the_next_page_waits_for_the_service() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    window.scroll(200.0 * 28.0);
    let asked = sent(&window).remove(0);
    window.it.say(Reply::MoreLost {
        asked: Box::new(asked),
        message: "coupé".to_owned(),
        transport: true,
    });
    window.rest();
    assert!(window.it.shell.offline.is_some());
    assert!(sent(&window).is_empty());
    window.it.say(Reply::Online);
    window.rest();
    assert_eq!(sent(&window).len(), 1);
}

/// La suite d'une liste ne s'ajoute jamais à une autre.
#[test]
fn the_next_page_of_another_list_is_dropped() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    window.scroll(200.0 * 28.0);
    let late = sent(&window).remove(0);
    window.it.shell.newest = false;
    window.search("devis");
    let other = understood(
        matching(601..=602, "all"),
        json!([]),
        json!(["devis"]),
        2,
        2,
    );
    answer(&mut window, other);
    let page_of_the_first = understood(matching(401..=450, "all"), json!([]), json!([]), 300, 300);
    page(&mut window, late, page_of_the_first);
    assert_eq!(window.it.shell.visible().len(), 2);
}

/// Ce que le sens a trouvé passe avant ceux à qui il manque des mots, une fois seulement.
#[test]
fn the_meaning_is_not_lost_behind_partial_matches() {
    let mut window = modern(WIDE);
    window.search("facture mars");
    let mut rows = matching(201..=201, "all");
    rows.extend(matching(211..=212, "some"));
    let mut found = understood(rows, json!([]), json!(["facture", "mars"]), 1, 3);
    found["by_meaning"] = json!(matching([221, 212], "meaning"));
    let texts = answer(&mut window, found);
    let shown: Vec<i64> = window.it.shell.visible().iter().map(|it| it.id).collect();
    assert_eq!(shown, [201, 221, 211, 212]);
    assert!(says(&texts, "1 message sur le même sujet"), "{texts:?}");
    assert!(says(&texts, "2 messages avec une partie des mots"));
}

/// Un geste retire une ligne : le nombre suit, la suite et les dossiers restent.
#[test]
fn a_message_filed_from_the_results_leaves_the_rest_as_it_was() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    window.it.shell.selected = Some(201);
    window.it.shell.file_aimed(super::moving::Goal::Archive);
    let texts = window.rest();
    assert!(says(&texts, "299 messages contiennent"), "{texts:?}");
    assert!(window.it.shell.found.said.continues());
    assert!(!window.it.shell.found.said.places.is_empty());
}

/// « Préciser » : la corbeille reste comprise, et l'année va du premier janvier au suivant exclu.
#[test]
fn a_year_chosen_by_hand_filters_and_leaves_the_text() {
    let (mut window, _) = labelled(WIDE);
    let last = dates::this_year() - 1;
    window.click("Préciser");
    window.click("Une période");
    window.click(&last.to_string());
    let asked = sent(&window).remove(0);
    // « 2023 » était compris : il laisse sa place, sinon il se chercherait comme un mot.
    assert_eq!(asked.query, "facture de claire");
    assert_eq!(window.it.shell.query, "facture de claire");
    let filters = serde_json::to_value(&asked).unwrap()["filters"].clone();
    let wanted = json!({"since": format!("{last}-01-01"), "until": format!("{}-01-01", last + 1),
        "bin": true});
    assert_eq!(filters, wanted);
    // Le choix reste quand les mots changent, et s'en va avec « Effacer ».
    window.search("devis");
    assert!(sent(&window)[0].filters.is_some());
    window.it.shell.clear_search();
    window.search("devis");
    assert!(sent(&window)[0].filters.is_none());
}

/// Chaque genre se choisit, au clavier comme à la souris, et rien d'autre ne part.
#[test]
fn every_kind_can_be_chosen() {
    for (path, wanted) in [
        (
            ["Une personne", "sender"],
            json!({"person": {"address": "x", "role": "from"}}),
        ),
        (
            ["Une pièce jointe", "Avec un PDF"],
            json!({"attachment": "pdf"}),
        ),
        (["Un dossier", "compte-1, Factures"], json!({"folder": 8})),
    ] {
        let (mut window, _) = labelled(WIDE);
        let sender = window.it.shell.visible()[0].clone();
        window.click("Préciser");
        window.click(path[0]);
        let last = if path[1] == "sender" {
            sender.sender().to_owned()
        } else {
            path[1].to_owned()
        };
        // Le nom d'un expéditeur est aussi dans la liste, dessous : celui du menu est le dernier peint.
        let texts = window.rest();
        let place = texts.iter().rfind(|it| it.0.trim_end() == last);
        let place = place.unwrap_or_else(|| panic!("{last} : {texts:?}")).1;
        window.frame(click(place));
        window.rest();
        let filters = serde_json::to_value(sent(&window).remove(0)).unwrap()["filters"].clone();
        let mut wanted = wanted;
        wanted["bin"] = json!(true);
        if path[1] == "sender" {
            wanted["person"]["address"] = json!(sender.from);
        }
        assert_eq!(filters, wanted);
    }
}

/// Le service annonçait les filtres et ne les a pas appliqués : la liste n'est pas donnée pour filtrée.
#[test]
fn a_filter_the_answer_does_not_repeat_is_given_up() {
    let (mut window, _) = labelled(WIDE);
    window
        .it
        .shell
        .choose(&super::refining::Choice::Folder(8), false);
    assert!(sent(&window)[0].filters.is_some());
    let old = json!({"rows": [line(201, None)], "count": 1, "truncated": false,
        "search_available": true});
    let texts = answer(&mut window, old);
    assert!(
        !says(&texts, "Dossier") && !says(&texts, "Préciser"),
        "{texts:?}"
    );
    assert!(
        says(&texts, "doit être mis à jour pour préciser une recherche"),
        "{texts:?}"
    );
    window.search("devis");
    assert!(
        !sent(&window)[0].interpret,
        "il ne sait pas : rien de neuf ne part plus"
    );
}

/// Tous les messages d'un expéditeur : filtrés par un service d'aujourd'hui, demandés dans la
/// grammaire d'avant à un service ancien.
#[test]
fn every_message_of_a_sender_can_be_listed() {
    for known in [true, false] {
        let mut window = Window::new(WIDE);
        announce(&mut window, if known { &souvenir::FEATURES } else { &[] });
        let from = "claire@exemple.invalid";
        let mut message = super::tests::opened(from, Some("Claire"), &[], "corps");
        message.row.id = 2;
        window.it.shell.selected = Some(2);
        window.it.shell.message = Some(Box::new(message));
        window.it.take();
        window.press(egui::Key::H);
        let asked = sent(&window).remove(0);
        if known {
            assert!(asked.query.is_empty());
            let person = asked.filters.unwrap().person.unwrap();
            assert_eq!(person.address.as_deref(), Some(from));
            assert_eq!(person.role, RoleName::From);
            let mut label = claire("", (0, 0));
            label["source"] = json!("filter");
            let found = understood(matching(201..=203, "all"), json!([label]), json!([]), 3, 3);
            let texts = answer(&mut window, found);
            assert!(says(&texts, "3 messages") && says(&texts, "De : Claire Fontaine"));
            assert!(!says(&texts, "Trier par"), "sans mots, c'est déjà par date");
        } else {
            assert_eq!(asked.query, format!("from:{from}"));
            assert!(asked.filters.is_none() && !asked.interpret);
        }
    }
}

/// Des résultats compris et rien d'autre à l'écran, pour les essais de chaque bouton. `lost` : la suite
/// a été refusée deux fois.
pub(super) fn labels_on(shell: &mut Shell, lost: bool) {
    shell.close_message();
    shell.hello = Some(dto::Hello {
        search_features: souvenir::FEATURES.map(str::to_owned).into(),
        ..super::panes::tests::hello()
    });
    shell.query = "facture de claire 2023".to_owned();
    shell.run_search();
    let asked = shell.searching.clone().unwrap();
    let labels = json!([claire("de claire", (8, 17)), of_2023((18, 22))]);
    let mut found = understood(matching(201..=203, "all"), labels, json!(["facture"]), 3, 9);
    if lost {
        found["next"] = json!("7-3");
    }
    shell.searched_for(asked, serde_json::from_value(found).unwrap());
    if lost {
        shell.found.said.lose("la base est occupée");
    }
}

const DAY: i64 = 86_400;
/// Le 1er mars 2024, midi.
const MARCH_2024: i64 = 1_709_294_400;

/// Deux cent trente factures de Paul en 2024, une de Nadia l'année d'après, et un devis de Paul.
fn stored(store: &mailcore::Store) {
    use mailcore::store::write::NewMessage;
    let writer = store.writer().unwrap();
    let account = writer.upsert_account("mbox", "Personnel").unwrap();
    let inbox = writer
        .upsert_folder(account, "INBOX", mailcore::FolderKind::Inbox)
        .unwrap();
    let trash = writer
        .upsert_folder(account, "Trash", mailcore::FolderKind::Trash)
        .unwrap();
    let paul = ("Paul Durand", "paul@exemple.invalid");
    let nadia = ("Nadia Benali", "nadia@exemple.invalid");
    let bills = (0..230).map(|it| (MARCH_2024 + it * DAY, "Votre facture", paul, inbox));
    let others = [
        (MARCH_2024 + 400 * DAY, "Votre facture", nadia, trash),
        (MARCH_2024 + 401 * DAY, "Un devis", paul, inbox),
    ];
    for (at, subject, from, folder) in bills.chain(others) {
        let raw = format!(
            "From: \"{}\" <{}>\r\nTo: camille@perso.invalid\r\nSubject: {subject}\r\n\r\nLe {at}.\r\n",
            from.0, from.1
        );
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let message = NewMessage {
            blob,
            rfc822_id: None,
            date: at,
            from_addr: from.1,
            from_name: Some(from.0),
            subject,
            size: raw.len() as u64,
            has_attachments: false,
        };
        let (id, _) = writer.insert_message(&message).unwrap();
        let seen = mailcore::MessageFlags::SEEN;
        writer.insert_ref(id, folder, at, seen).unwrap();
    }
    writer.commit().unwrap();
    let progress = mailcore::Progress::new();
    mailcore::contacts::update(store, &progress).unwrap();
    mailcore::index::update(store, &progress).unwrap();
}

/// Contre le vrai service : ce qu'il comprend, ce qu'il filtre, sa suite et ses dossiers, lus par
/// l'écran tels qu'ils arrivent.
#[test]
fn the_real_service_is_understood() {
    let mut real = super::answers::Real::filled(stored);
    real.it.shell.worker.ask(Request::Hello);
    real.it.shell.worker.ask(Request::Bootstrap { limit: PAGE });
    real.serve_the_rest();
    // L'index du service s'ouvre dans un fil.
    for _ in 0..200 {
        if !real.it.shell.hello.as_ref().unwrap().search_opening {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        real.it.shell.worker.ask(Request::Hello);
        real.serve_the_rest();
    }
    assert!(real.it.shell.understands());
    let look = |shell: &mut Shell| -> Vec<(String, egui::Pos2)> {
        crate::settle::tests::settled(&mut crate::settle::tests::Screen::new(), |ui| {
            shell.list_pane(ui);
        })
    };
    real.it.shell.query = "facture de paul 2024".to_owned();
    real.it.shell.run_search();
    real.serve_the_rest();
    let texts = look(&mut real.it.shell);
    assert!(says(&texts, "De : Paul Durand"), "{texts:?}");
    assert!(says(&texts, "230 messages où tout y est"), "{texts:?}");
    assert_eq!(real.it.shell.visible().len(), super::seeking::RESULTS);
    while real.it.shell.found.said.continues() {
        real.it.shell.ask_for_more();
        real.serve_the_rest();
    }
    // La suite entière : tous, une seule fois chacun.
    let mut ids: Vec<i64> = real.it.shell.visible().iter().map(|it| it.id).collect();
    let shown = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        (ids.len(), shown),
        (232, 232),
        "aucun perdu, aucun deux fois"
    );

    // Rendu à la lettre, « de paul » se cherche comme des mots.
    let label = real.it.shell.found.said.understood.clone().unwrap().applied[0].clone();
    real.it.shell.remove_label(&label);
    real.serve_the_rest();
    let kinds = |shell: &Shell| -> Vec<KindName> {
        let said = shell.found.said.understood.as_ref().unwrap();
        said.applied.iter().map(|it| it.kind).collect()
    };
    assert_eq!(kinds(&real.it.shell), [KindName::Period]);

    // Choisi à la main, il filtre, corbeille comprise et nommée.
    real.it.shell.clear_search();
    real.it.shell.query = "facture".to_owned();
    real.it.shell.run_search();
    real.serve_the_rest();
    let year =
        super::refining::Choice::Period(Some("2025-01-01".into()), Some("2026-01-01".into()));
    real.it.shell.choose(&year, false);
    real.serve_the_rest();
    let texts = look(&mut real.it.shell);
    assert!(says(&texts, "1 message contient « facture »"), "{texts:?}");
    assert!(
        says(&texts, "2025") && says(&texts, "Corbeille"),
        "{texts:?}"
    );

    // Tous ceux d'un expéditeur, sans un mot.
    let mut message = super::tests::opened("paul@exemple.invalid", None, &[], "corps");
    message.row.id = 1;
    real.it.shell.message = Some(Box::new(message));
    real.it.shell.all_from_sender();
    real.serve_the_rest();
    let texts = look(&mut real.it.shell);
    assert!(says(&texts, "231 messages"), "{texts:?}");

    // Une liste que le service ne garde plus : redemandée, et complète.
    real.it.shell.found.said.forge("1-200");
    real.it.shell.ask_for_more();
    real.serve_the_rest();
    while real.it.shell.found.said.continues() {
        real.it.shell.ask_for_more();
        real.serve_the_rest();
    }
    assert_eq!(real.it.shell.visible().len(), 231);
}

/// Les dernières recherches se retrouvent sous le champ vide, avec ce qui les précisait, et la flèche
/// puis Entrée en relancent une.
#[test]
fn the_last_searches_come_back_under_the_empty_field() {
    let mut window = modern(WIDE);
    for words in ["un", "deux", "trois", "quatre", "cinq", "six"] {
        window.search(words);
        let found = understood(matching(201..=202, "all"), json!([]), json!([words]), 2, 2);
        answer(&mut window, found);
    }
    window
        .it
        .shell
        .choose(&super::refining::Choice::Folder(8), false);
    let label =
        json!({"kind": "folder", "source": "filter", "clear": true, "folders": ["Factures"]});
    let found = understood(
        matching(201..=202, "all"),
        json!([label]),
        json!(["six"]),
        2,
        2,
    );
    answer(&mut window, found);
    window.it.shell.clear_search();
    assert!(!says(&window.rest(), "Recherches récentes"));
    let texts = window.press(egui::Key::Slash);
    assert!(
        says(&texts, "Oubliées quand mailcore se ferme."),
        "{texts:?}"
    );
    assert!(says(&texts, "six, Dossier : Factures") && !says(&texts, "deux"));
    window.it.take();
    window.press(egui::Key::ArrowDown);
    window.press(egui::Key::Enter);
    let asked = sent(&window).remove(0);
    assert_eq!(asked.query, "six");
    assert_eq!(asked.filters.unwrap().folder, Some(8));
    // À la souris aussi, et Échap referme sans rien lancer.
    window.it.shell.clear_search();
    window.press(egui::Key::Slash);
    window.press(egui::Key::Escape);
    assert!(!says(&window.rest(), "Recherches récentes"));
    assert!(sent(&window).is_empty());
    window.press(egui::Key::Slash);
    window.click("quatre");
    assert_eq!(sent(&window).remove(0).query, "quatre");
}

/// Une recherche faite puis effacée, et le champ repris : la liste des dernières est ouverte.
pub(super) fn searched_once(shell: &mut Shell) {
    labels_on(shell, false);
    shell.clear_search();
    shell.focus_search = true;
}

/// Échap ferme ce qui s'est ouvert par-dessus, et ni le message ni la recherche dessous.
#[test]
fn escape_closes_only_what_is_on_top() {
    for over in ["De : Claire Fontaine", "Préciser", "récentes"] {
        let (mut window, _) = labelled(WIDE);
        let mut message = super::tests::opened("claire@exemple.invalid", None, &[], "corps");
        message.row.id = 201;
        window.it.shell.selected = Some(201);
        window.it.shell.message = Some(Box::new(message));
        if over == "récentes" {
            window.press(egui::Key::Slash);
            window.it.shell.query.clear();
            window.click("Rechercher");
        } else {
            window.click(over);
        }
        assert!(
            window.it.shell.is_covered(),
            "{over} : rien ne s'est ouvert"
        );
        window.press(egui::Key::Escape);
        assert!(!window.it.shell.is_covered(), "{over} : encore là");
        assert_eq!(window.it.shell.selected, Some(201), "{over}");
        assert!(window.it.shell.results.is_some(), "{over}");
        assert_eq!(window.it.shell.query, "facture de claire 2023", "{over}");
    }
}

/// Le vrai moteur, à qui un service ancien n'a rien annoncé : les mêmes demandes qu'avant, et rien à
/// l'écran de ce qu'il ne sait pas faire.
#[test]
fn a_service_that_announces_nothing_is_asked_as_before() {
    let mut real = super::answers::Real::filled(stored);
    real.it.shell.worker.ask(Request::Hello);
    real.it.shell.worker.ask(Request::Bootstrap { limit: PAGE });
    real.serve_the_rest();
    for _ in 0..200 {
        if !real.it.shell.hello.as_ref().unwrap().search_opening {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        real.it.shell.worker.ask(Request::Hello);
        real.serve_the_rest();
    }
    let hello = real.it.shell.hello.as_mut().unwrap();
    hello.search_features.clear();
    let shown = |shell: &mut Shell| -> Vec<(String, egui::Pos2)> {
        let texts = crate::settle::tests::settled(&mut crate::settle::tests::Screen::new(), |ui| {
            shell.list_pane(ui);
        });
        for new in ["De : ", "Préciser", "doit être mis à jour", "tout y est"] {
            assert!(!says(&texts, new), "{new} : {texts:?}");
        }
        texts
    };
    real.it.shell.query = "devis".to_owned();
    real.it.shell.run_search();
    real.serve_the_rest();
    assert!(!shown(&mut real.it.shell).is_empty());
    assert_eq!(real.it.shell.visible().len(), 1);

    let mut message = super::tests::opened("paul@exemple.invalid", None, &[], "corps");
    message.row.id = 1;
    real.it.shell.message = Some(Box::new(message));
    real.it.shell.all_from_sender();
    real.serve_the_rest();
    shown(&mut real.it.shell);
    let from: Vec<&str> = real
        .it
        .shell
        .visible()
        .iter()
        .map(|it| it.from.as_str())
        .collect();
    assert!(from.len() >= 200, "{}", from.len());
    assert!(from.iter().all(|it| *it == "paul@exemple.invalid"));
}

/// Relancée par l'utilisateur, une recherche montre ce qui est neuf, même après deux pages lues ; la
/// reprise du sens, elle, garde la suite déjà lue.
#[test]
fn the_same_search_run_again_shows_what_is_new() {
    for (pages, by_hand) in [(1, true), (2, true), (2, false)] {
        let mut window = modern(WIDE);
        window.search("facture");
        window.it.take();
        long(&mut window);
        if pages == 2 {
            window.scroll(200.0 * 28.0);
            let asked = sent(&window).remove(0);
            let rows = matching(401..=450, "all");
            let second = understood(rows, json!([]), json!(["facture"]), 300, 300);
            page(&mut window, asked, second);
            assert_eq!(window.it.shell.visible().len(), 250);
        }
        if by_hand {
            window.search("facture");
        } else {
            let again = window.it.shell.found.said.asked.clone();
            window.it.shell.ask_search(again);
        }
        assert_eq!(sent(&window).len(), 1);
        let rows = matching(std::iter::once(999).chain(201..=399), "all");
        let mut fresh = understood(rows, json!([]), json!(["facture"]), 301, 301);
        fresh["next"] = json!("8-200");
        let texts = answer(&mut window, fresh);
        let new = window.it.shell.visible().iter().any(|it| it.id == 999);
        assert_eq!(new, by_hand, "{pages} pages, à la main : {by_hand}");
        if by_hand {
            assert!(says(&texts, "301 messages"), "{texts:?}");
            assert!(says(&texts, "Sujet 999"), "la liste remonte : {texts:?}");
        } else {
            assert_eq!(window.it.shell.visible().len(), 250);
        }
    }
}

/// Répond à tout ce qui part, sans aucun geste, et dit combien de demandes sont parties.
fn asked_without_a_gesture(window: &mut Window, reply: impl Fn(Params) -> Reply) -> usize {
    let mut count = 0;
    for _ in 0..40 {
        let all = sent(window);
        if all.is_empty() {
            break;
        }
        for asked in all {
            count += 1;
            window.it.say(reply(asked));
        }
        window.rest();
    }
    count
}

fn refused(asked: Params) -> Reply {
    let message = "refus".to_owned();
    if asked.after.is_some() {
        return Reply::MoreLost {
            asked: Box::new(asked),
            message,
            transport: false,
        };
    }
    Reply::Failed {
        what: "recherche",
        message,
        transport: false,
    }
}

/// La suite refusée, puis la première page aussi : c'est dit, avec « Réessayer », et rien ne repart seul.
#[test]
fn a_refused_renewal_is_said_and_does_not_loop() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    window.scroll(200.0 * 28.0);
    assert_eq!(asked_without_a_gesture(&mut window, refused), 2);
    let lost = "La suite de la liste n'a pas pu être lue";
    assert!(says(&window.rest(), lost));
    assert_eq!(window.it.shell.visible().len(), 200, "la liste reste");
    window.click("Réessayer");
    assert_eq!(asked_without_a_gesture(&mut window, refused), 2);
    // Le service va mieux, mais ne garde plus cette liste : le geste la reprend du début.
    window.click("Réessayer");
    window.it.say(refused(sent(&window).remove(0)));
    window.rest();
    let first = sent(&window);
    assert!(first.len() == 1 && first[0].after.is_none(), "{first:?}");
    long(&mut window);
    assert!(!says(&window.rest(), lost));
}

/// Une page qui n'apporte rien, puis un refus, encore et encore : la liste ne se redemande qu'une fois.
#[test]
fn a_list_is_renewed_once_whatever_comes_between_two_refusals() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    window.scroll(200.0 * 28.0);
    let count = asked_without_a_gesture(&mut window, |asked| {
        if asked.after.as_deref() == Some("7-400") {
            return refused(asked);
        }
        let next = if asked.after.is_some() {
            "7-400"
        } else {
            "7-200"
        };
        let rows = matching(201..=400, "all");
        let mut found = understood(rows, json!([]), json!(["facture"]), 300, 300);
        found["next"] = json!(next);
        Reply::Search {
            asked: Box::new(asked),
            results: Box::new(serde_json::from_value(found).unwrap()),
        }
    });
    assert_eq!(count, 5, "suite, refus, début, suite, refus");
    assert!(says(&window.rest(), "La suite de la liste"));
}

/// La suite refusée pendant qu'on cherche autre chose ne prend pas la place de la nouvelle recherche.
#[test]
fn a_refused_page_does_not_take_over_a_newer_search() {
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    window.scroll(200.0 * 28.0);
    let late = sent(&window).remove(0);
    window.search("devis");
    window.it.say(refused(late));
    window.rest();
    let asked = window.it.shell.searching.clone().unwrap();
    assert_eq!(asked.query, "devis");

    // Effacée non plus ne la ramène pas.
    let mut window = modern(WIDE);
    window.search("facture");
    window.it.take();
    long(&mut window);
    window.scroll(200.0 * 28.0);
    let late = sent(&window).remove(0);
    window.it.shell.clear_search();
    window.it.say(refused(late));
    window.rest();
    assert!(sent(&window).is_empty() && window.it.shell.searching.is_none());
}

/// Refusé, un choix ne filtre pas la recherche suivante sans se voir : tout revient à ce que la liste
/// montre.
#[test]
fn a_refused_choice_does_not_stay() {
    let fail = |window: &mut Window| {
        let asked = sent(window).remove(0);
        window.it.say(refused(asked));
        window.rest();
    };
    let (mut window, _) = labelled(WIDE);
    let year =
        super::refining::Choice::Period(Some("2022-01-01".into()), Some("2023-01-01".into()));
    window.it.shell.choose(&year, false);
    assert_eq!(window.it.shell.query, "facture de claire");
    fail(&mut window);
    assert_eq!(window.it.shell.query, "facture de claire 2023");
    window.it.shell.run_search();
    let again = sent(&window).remove(0);
    assert_eq!(again, window.it.shell.found.said.asked, "la liste affichée");

    // Une étiquette retirée est encore là : ses mots ne se cherchent pas à la lettre.
    let (mut window, _) = labelled(WIDE);
    let label = window
        .it
        .shell
        .found
        .said
        .understood
        .clone()
        .unwrap()
        .applied[0]
        .clone();
    window.it.shell.remove_label(&label);
    assert!(
        !window
            .it
            .shell
            .searching
            .clone()
            .unwrap()
            .as_words
            .is_empty()
    );
    fail(&mut window);
    window.it.shell.run_search();
    assert!(sent(&window)[0].as_words.is_empty());

    // Un choix d'avant, que la liste montre, reste ; et ce qu'on a tapé aussi.
    let (mut window, _) = labelled(WIDE);
    window
        .it
        .shell
        .choose(&super::refining::Choice::Folder(8), false);
    let label =
        json!({"kind": "folder", "source": "filter", "clear": true, "folders": ["Factures"]});
    let found = understood(
        matching(201..=202, "all"),
        json!([label]),
        json!(["facture"]),
        2,
        2,
    );
    answer(&mut window, found);
    window.it.take();
    window.search("devis");
    fail(&mut window);
    assert_eq!(window.it.shell.query, "devis");
    window.it.shell.run_search();
    assert_eq!(sent(&window)[0].filters.as_ref().unwrap().folder, Some(8));

    // Sans liste dessous, rien ne le montrerait.
    let mut window = modern(WIDE);
    let mut message = super::tests::opened("claire@exemple.invalid", None, &[], "corps");
    message.row.id = 2;
    window.it.shell.message = Some(Box::new(message));
    window.it.take();
    window.it.shell.all_from_sender();
    fail(&mut window);
    window.search("devis");
    assert!(sent(&window)[0].filters.is_none());
}

/// Les marques demandées : lu ou non lu, le message et le dossier.
fn marks(window: &Window) -> Vec<(bool, i64, i64)> {
    let mark = |it| match it {
        Request::MarkRead { id, folder } => Some((true, id, folder)),
        Request::MarkUnread { id, folder } => Some((false, id, folder)),
        _ => None,
    };
    window.it.take().into_iter().filter_map(mark).collect()
}

/// Un résultat non lu, rangé à deux endroits, et un lu.
fn an_unread_result() -> Window {
    let mut window = modern(WIDE);
    window.search("facture");
    let mut rows = matching(201..=202, "all");
    rows[0]["unread"] = json!(true);
    let place = |folder: i64, path: &str| {
        json!({"folder": folder, "path": path, "kind": "other", "account": "compte-1",
            "account_id": 1})
    };
    rows[0]["places"] = json!([place(8, "Factures"), place(7, "Clients/Fontaine")]);
    let found = understood(rows, json!([]), json!(["facture"]), 2, 2);
    answer(&mut window, found);
    window.it.take();
    window
}

/// Ouvrir un résultat connu non lu le marque lu partout où il est rangé, et « U » le retourne : non lu,
/// c'est dans le premier dossier, celui que la ligne nomme.
#[test]
fn an_unread_result_opened_is_read_where_it_is_kept() {
    let mut window = an_unread_result();
    window.it.shell.open_message(201, false);
    assert_eq!(marks(&window), [(true, 201, 8), (true, 201, 7)]);
    assert!(!window.it.shell.visible()[0].unread, "la ligne suit");
    // Déjà lu : rien à dire.
    window.it.shell.open_message(201, false);
    window.it.shell.open_message(202, false);
    assert!(marks(&window).is_empty());

    window.it.shell.open_message(201, false);
    let mut message = super::tests::opened("claire@exemple.invalid", None, &[], "corps");
    message.row.id = 201;
    window.it.shell.opening = false;
    window.it.shell.message = Some(Box::new(message));
    window.rest();
    window.it.take();
    // Le même message, dans la liste du dossier ouvert dessous : ce n'est pas lui qui devient non lu.
    assert_ne!(window.it.shell.current, Some(8), "le témoin");
    window.it.shell.rows[0].id = 201;
    window.it.shell.rows[0].unread = false;
    window.press(egui::Key::U);
    assert_eq!(marks(&window), [(false, 201, 8)]);
    assert!(window.it.shell.visible()[0].unread);
    assert!(!window.it.shell.rows[0].unread, "la liste du dossier");
    window.press(egui::Key::U);
    assert_eq!(marks(&window), [(true, 201, 8), (true, 201, 7)]);
}

/// Ce qui n'est pas une lecture ne marque rien : une ligne prise au clavier, un message ouvert d'office,
/// une capture.
#[test]
fn a_result_nobody_opened_stays_unread() {
    let mut window = an_unread_result();
    for _ in 0..60 {
        window.press(egui::Key::Tab);
        if window.it.shell.row_focused {
            break;
        }
    }
    assert!(
        window.it.shell.row_focused,
        "le témoin : une ligne est prise"
    );
    assert!(marks(&window).is_empty(), "une ligne seulement surlignée");
    window.it.shell.open_quietly(201);
    assert!(marks(&window).is_empty(), "ouvert d'office");
    window.it.shell.capturing = true;
    window.it.shell.open_message(201, false);
    assert!(marks(&window).is_empty(), "une capture");
    window.it.shell.capturing = false;
    window.it.shell.open_message(201, false);
    assert_eq!(marks(&window).len(), 2, "le témoin : ouvert, il est lu");
}

/// Un service ancien ne dit pas où est un résultat, et les rend tous « non lu » : rien n'est marqué, pas
/// même dans le dossier d'où l'on a cherché.
#[test]
fn a_result_of_an_old_service_is_never_marked() {
    let mut window = Window::new(WIDE);
    announce(&mut window, &[]);
    window.search("facture");
    let mut rows = json!([line(201, None), line(202, None)]);
    rows[0]["unread"] = json!(true);
    let found = json!({"rows": rows, "count": 2, "truncated": false, "search_available": true});
    answer(&mut window, found);
    window.it.take();
    assert!(
        window.it.shell.current.is_some(),
        "le témoin : un dossier est ouvert"
    );
    // Le même message, non lu, dans la liste du dossier dessous : elle ne dit pas lu ce qui ne l'est pas.
    window.it.shell.rows[0].id = 201;
    window.it.shell.rows[0].unread = true;
    window.it.shell.open_message(201, false);
    window.it.shell.toggle_read(201);
    assert!(marks(&window).is_empty());
    assert!(window.it.shell.visible()[0].unread && window.it.shell.rows[0].unread);
    assert_eq!(
        window.it.shell.markable_folder(201),
        None,
        "« Plus » ne le propose pas"
    );
}
