//! La recherche dans la fenêtre entière : la place qu'elle rend, Échap, et ce qu'elle annonce.

#![allow(clippy::unwrap_used)]

use super::answers::{Played, written};
use super::moving::tests::{played, row};
use super::seeking::tests::old_answer;
use super::*;
use crate::settle::tests::{click, key, place, texts_of};
use mailapi::dispatch::Sort;

pub(super) const WIDE: egui::Vec2 = egui::vec2(1_280.0, 720.0);
pub(super) const SMALL: egui::Vec2 = egui::vec2(620.0, 640.0);

pub(super) type Seen = Vec<(String, egui::Pos2)>;

/// La fenêtre, comme `Shell::ui` la dessine : les panneaux, puis le clavier.
pub(super) struct Window {
    pub(super) it: Played,
    pub(super) ctx: egui::Context,
    size: egui::Vec2,
    time: f64,
}

impl Window {
    /// Cent messages dans le dossier ouvert, aucun d'ouvert.
    pub(super) fn new(size: egui::Vec2) -> Self {
        let mut it = played();
        it.shell.close_message();
        it.shell.left_at = None;
        it.shell.rows = (1..=100).map(row).collect();
        let mut folders = it.shell.folders.clone();
        folders[0].total = 100;
        it.shell.know_folders(folders);
        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut window = Self {
            it,
            ctx,
            size,
            time: 10.0,
        };
        window.rest();
        window
    }

    pub(super) fn frame(&mut self, events: Vec<egui::Event>) -> Seen {
        self.time += 0.1;
        let input = egui::RawInput {
            time: Some(self.time),
            events,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            ..egui::RawInput::default()
        };
        let shell = &mut self.it.shell;
        let output = self.ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            shell.panes(ui);
            shell.keyboard(&ctx);
        });
        let texts = texts_of(&output);
        output.drop_without_applying_deltas();
        texts
    }

    pub(super) fn rest(&mut self) -> Seen {
        for _ in 0..3 {
            self.frame(Vec::new());
        }
        self.frame(Vec::new())
    }

    pub(super) fn press(&mut self, it: egui::Key) -> Seen {
        self.frame(vec![key(it, true), key(it, false)]);
        self.rest()
    }

    pub(super) fn click(&mut self, label: &str) -> Seen {
        let at = place(&self.rest(), label);
        self.frame(click(at));
        self.frame(vec![egui::Event::PointerGone]);
        self.rest()
    }

    /// Fait défiler la liste vers le bas.
    pub(super) fn scroll(&mut self, by: f32) -> Seen {
        // Au milieu : la première est peut-être à moitié sous ce qui est au-dessus de la liste.
        let shown = lines(&self.rest());
        let over = shown[shown.len() / 2].1;
        self.frame(vec![
            egui::Event::PointerMoved(over),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -by),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        for _ in 0..20 {
            self.frame(Vec::new());
        }
        self.frame(vec![egui::Event::PointerGone]);
        self.rest()
    }

    /// Tape cette recherche dans le champ, et la lance.
    pub(super) fn search(&mut self, words: &str) {
        self.press(egui::Key::Slash);
        self.it.shell.query.clear();
        self.frame(vec![egui::Event::Text(words.to_owned())]);
        self.press(egui::Key::Enter);
        assert_eq!(self.it.shell.query, words, "le témoin : la saisie");
        assert!(
            self.it.shell.searching.is_some(),
            "le témoin : rien ne part"
        );
    }

    fn answer(&mut self, words: &str, ids: std::ops::RangeInclusive<i64>, cut: bool) -> Seen {
        let scored = |id| dto::Row {
            score: Some(1.0),
            ..row(id)
        };
        self.answer_in(words, false, ids.map(scored).collect(), cut)
    }

    /// `newest` : l'ordre demandé, et non celui des lignes.
    fn answer_in(&mut self, words: &str, newest: bool, rows: Vec<dto::Row>, cut: bool) -> Seen {
        let results = dto::Results {
            count: rows.len(),
            truncated: cut,
            rows,
            search_available: true,
            semantic: None,
        };
        self.it.say(old_answer(words, newest, &results));
        self.rest()
    }

    /// Les recherches demandées depuis la dernière fois, et leur ordre.
    fn asked(&self) -> Vec<(String, bool)> {
        let search = |it| match it {
            Request::Search(it) => Some((it.query, it.sort == Sort::Date)),
            _ => None,
        };
        self.it.take().into_iter().filter_map(search).collect()
    }
}

/// Les lignes à l'écran, et où.
fn lines(texts: &Seen) -> Seen {
    let mut lines = texts.clone();
    lines.retain(|it| it.0.starts_with("Sujet "));
    lines
}

pub(super) fn says(texts: &Seen, label: &str) -> bool {
    texts.iter().any(|it| it.0.contains(label))
}

#[test]
fn a_search_gives_back_the_place_in_the_folder() {
    for size in [WIDE, SMALL] {
        let mut window = Window::new(size);
        let top = lines(&window.rest());
        let before = lines(&window.scroll(1_000.0));
        assert_ne!(top, before, "le témoin : rien n'a défilé");
        window.search("facture");
        // Tant qu'on attend, c'est encore le dossier : il ne bouge pas.
        assert_eq!(lines(&window.rest()), before, "en attendant, {size:?}");
        let found = lines(&window.answer("facture", 201..=280, false));
        assert_eq!(found[0].0, "Sujet 201");
        assert_eq!(lines(&window.click("Effacer")), before, "{size:?}");
    }
}

#[test]
fn a_new_search_starts_at_the_top() {
    let mut window = Window::new(WIDE);
    window.search("facture");
    let top = lines(&window.answer("facture", 201..=280, false));
    let down = lines(&window.scroll(700.0));
    assert_ne!(top, down, "le témoin");
    // Une autre recherche, depuis les résultats.
    window.search("facture mars");
    assert_eq!(lines(&window.rest()), down, "la liste d'avant ne bouge pas");
    assert_eq!(lines(&window.answer("facture mars", 201..=280, false)), top);
    // Et après être revenu au dossier.
    window.scroll(700.0);
    window.click("Effacer");
    window.search("facture");
    assert_eq!(lines(&window.answer("facture", 201..=280, false)), top);
}

/// Une réponse vue depuis une autre page n'emporte pas le dossier en haut.
#[test]
fn results_nobody_saw_do_not_move_the_folder() {
    let mut window = Window::new(WIDE);
    let before = lines(&window.scroll(1_000.0));
    window.search("facture");
    window.it.shell.show_view(View::Drafts);
    window.answer("facture", 201..=280, false);
    window.it.shell.clear_search();
    window.it.shell.show_view(View::Messages);
    assert_eq!(lines(&window.rest()), before);
}

#[test]
fn closing_a_result_comes_back_to_the_same_lines() {
    for size in [WIDE, SMALL] {
        let mut window = Window::new(size);
        window.search("facture");
        window.answer("facture", 201..=280, false);
        let before = lines(&window.scroll(700.0));
        let wanted = before[before.len() / 2].0.clone();
        window.click(&wanted);
        assert!(window.it.shell.selected.is_some(), "le témoin");
        window.press(egui::Key::Escape);
        assert_eq!(lines(&window.rest()), before, "{size:?}");
        assert!(window.it.shell.results.is_some());
        // Le sens arrivé pendant la lecture ne déplace rien non plus.
        window.click(&wanted);
        window
            .it
            .shell
            .ask_search(super::seeking::tests::plain("facture", false));
        window.answer("facture", 201..=290, false);
        window.press(egui::Key::Escape);
        assert_eq!(lines(&window.rest()), before, "après le sens, {size:?}");
    }
}

#[test]
fn escape_in_the_field_leaves_the_field_and_nothing_else() {
    let mut wrong = Vec::new();
    // Des résultats, et un message ouvert.
    let mut window = Window::new(WIDE);
    window.search("facture");
    window.answer("facture", 201..=280, false);
    window.click("Sujet 203");
    window.press(egui::Key::Slash);
    window.frame(vec![egui::Event::Text(" mars".to_owned())]);
    assert_eq!(window.it.shell.query, "facture mars", "le témoin");
    window.press(egui::Key::Escape);
    if window.it.shell.selected != Some(203) {
        wrong.push("le message s'est fermé");
    }
    if window.it.shell.query != "facture" {
        wrong.push("le champ ne dit pas ce qui est cherché");
    }
    // Puis, comme avant : le message, puis la recherche.
    window.it.shell.selected = Some(203);
    window.press(egui::Key::Escape);
    assert_eq!(window.it.shell.selected, None);
    window.press(egui::Key::Slash);
    window.press(egui::Key::Escape);
    if window.it.shell.results.is_none() {
        wrong.push("la recherche est perdue");
    } else {
        window.press(egui::Key::Escape);
        assert!(window.it.shell.results.is_none(), "le témoin");
    }
    // Une saisie jamais lancée s'efface, et ce qu'on écrit reste ouvert.
    let mut window = Window::new(WIDE);
    window.it.shell.open_compose(written("Bonjour", None, 1));
    window.rest();
    window.it.shell.focus_search = true;
    window.rest();
    window.frame(vec![egui::Event::Text("fact".to_owned())]);
    assert_eq!(window.it.shell.query, "fact", "le témoin");
    window.press(egui::Key::Escape);
    if window.it.shell.compose.is_none() {
        wrong.push("la rédaction s'est fermée");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(window.it.shell.query, "");
}

#[test]
fn a_cut_list_never_gives_its_limit_as_a_count() {
    let mut window = Window::new(WIDE);
    window.search("livre");
    let texts = window.answer("livre", 201..=400, true);
    assert!(!says(&texts, "200 messages contiennent"), "{texts:?}");
    assert!(says(
        &texts,
        "Les 200 messages les plus proches de « livre »."
    ));
    // Une ligne partie n'en fait pas un compte.
    let kept = window.it.shell.results.take().unwrap().split_off(1);
    window.it.shell.show_results(kept);
    assert!(says(&window.rest(), "Les 199 messages les plus proches"));
    // Le contrôle : entière, elle compte.
    window.search("facture");
    let texts = window.answer("facture", 201..=399, false);
    assert!(says(&texts, "199 messages contiennent « facture »"));
}

#[test]
fn a_result_says_its_whole_year() {
    let mut window = Window::new(WIDE);
    window.search("facture");
    let texts = window.answer("facture", 201..=202, false);
    assert!(says(&texts, "janv. 1970"), "{texts:?}");
}

/// Des lignes rangées par date, telles que le service les rend : sans score.
fn dated(ids: &[i64]) -> Vec<dto::Row> {
    ids.iter().copied().map(row).collect()
}

#[test]
fn sorting_by_date_asks_the_service_and_says_the_order() {
    let mut window = Window::new(WIDE);
    window.search("facture");
    assert_eq!(window.asked(), [("facture".to_owned(), false)]);
    window.answer("facture", 201..=280, false);
    // La saisie a changé sans être lancée : c'est la recherche affichée qui se range.
    window.it.shell.query = "autre chose".to_owned();
    let texts = window.click("Trier par date");
    assert_eq!(window.asked(), [("facture".to_owned(), true)]);
    assert!(says(&texts, "80 messages contiennent « facture »"));
    assert!(!says(&texts, "du plus récent"), "annoncé avant la réponse");
    let texts = window.answer_in("facture", true, dated(&[210, 220, 230]), false);
    assert!(says(
        &texts,
        "3 messages contiennent « facture », du plus récent au plus ancien"
    ));
    assert_eq!(lines(&texts)[0].0, "Sujet 210");
    // Et retour.
    window.click("Trier par pertinence");
    assert_eq!(window.asked(), [("facture".to_owned(), false)]);
    let texts = window.answer("facture", 201..=280, false);
    assert!(says(&texts, "Trier par date") && !says(&texts, "du plus récent"));
    // Une recherche neuve repart du plus pertinent, même lancée d'une liste rangée par date.
    window.click("Trier par date");
    window.answer_in("facture", true, dated(&[210, 220]), false);
    window.asked();
    window.search("devis");
    assert_eq!(window.asked(), [("devis".to_owned(), false)]);
}

/// Un service ancien ignore la demande : la liste ne prétend pas être rangée.
#[test]
fn a_service_that_ignores_the_order_is_not_believed() {
    let mut window = Window::new(WIDE);
    window.search("facture");
    window.answer("facture", 201..=280, false);
    window.click("Trier par date");
    let scored = |id| dto::Row {
        score: Some(1.0),
        ..row(id)
    };
    let rows = [203, 201, 202].map(scored).to_vec();
    let texts = window.answer_in("facture", true, rows, false);
    assert!(says(&texts, "3 messages contiennent « facture »"));
    assert!(!says(&texts, "du plus récent"), "{texts:?}");
    assert_eq!(lines(&texts)[0].0, "Sujet 203", "l'ordre du service");
    assert!(says(&texts, "doit être mis à jour pour trier par date"));
    assert!(!says(&texts, "Trier par"), "proposé encore");
    // Revenu, il sait peut-être.
    window.it.shell.ask_what_it_did_not_know();
    assert!(says(&window.rest(), "Trier par date"));
}

/// Deux ordres demandés coup sur coup : la réponse au premier ne passe pas pour le second.
#[test]
fn the_answer_in_the_other_order_is_not_taken() {
    let mut window = Window::new(WIDE);
    window.search("facture");
    window.answer("facture", 201..=280, false);
    window.click("Trier par date");
    window.search("facture");
    let texts = window.answer_in("facture", true, dated(&[210, 220]), false);
    assert!(says(&texts, "80 messages contiennent"), "{texts:?}");
    assert!(window.it.shell.searching.is_some());
    // Et un tri refusé laisse la liste telle qu'elle est, avec son geste.
    window.answer("facture", 201..=280, false);
    window.click("Trier par date");
    window.it.say(Reply::Failed {
        what: "recherche",
        message: "refusé".to_owned(),
        transport: false,
    });
    assert!(says(&window.rest(), "Trier par date"));
    assert!(!window.it.shell.newest);
}

/// Par date il faut tous les mots : une liste vide garde le chemin du retour.
#[test]
fn nothing_by_date_still_offers_the_other_order() {
    let mut window = Window::new(WIDE);
    window.search("facture mars");
    window.answer("facture mars", 201..=203, false);
    window.click("Trier par date");
    let texts = window.answer_in("facture mars", true, Vec::new(), false);
    assert!(says(&texts, "Rien ne contient"), "le témoin");
    window.asked();
    window.click("Trier par pertinence");
    assert_eq!(window.asked(), [("facture mars".to_owned(), false)]);
    // Le contrôle : rien trouvé dans l'ordre ordinaire, il n'y a rien à ranger.
    let texts = window.answer_in("facture mars", false, Vec::new(), false);
    assert!(!says(&texts, "Trier par"), "{texts:?}");
}

/// « Annuler » remet un message à sa date, même si l'ordre a changé depuis.
#[test]
fn a_message_put_back_keeps_a_dated_list_in_order() {
    let mut window = Window::new(WIDE);
    window.it.shell.searched = "facture".to_owned();
    window.it.shell.found.newest = true;
    let by_meaning = dto::Row {
        found_by: Some(dto::FoundBy::Meaning),
        ..row(204)
    };
    let mut rows = dated(&[205, 201, 203]);
    rows.push(by_meaning);
    window.it.shell.show_results(rows);
    let shown: Vec<i64> = window.it.shell.visible().iter().map(|it| it.id).collect();
    assert_eq!(shown, [201, 203, 205]);
}
