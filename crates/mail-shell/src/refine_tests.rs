//! La recherche d'un service qui comprend la demande, et celle d'un service qui ne sait pas.

#![allow(clippy::unwrap_used)]

use mailapi::souvenir::{self, Params, Recollected};
use serde_json::{Value, json};

use super::moving::tests::row;
use super::search_tests::{SMALL, WIDE, Window, says};
use super::*;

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
