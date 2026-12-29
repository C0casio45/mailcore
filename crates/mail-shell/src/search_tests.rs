//! La recherche dans la fenêtre entière : la place qu'elle rend, Échap, et ce qu'elle annonce.

#![allow(clippy::unwrap_used)]

use super::answers::{Played, written};
use super::moving::tests::{played, row};
use super::*;
use crate::settle::tests::{click, key, place, texts_of};

const WIDE: egui::Vec2 = egui::vec2(1_280.0, 720.0);
const SMALL: egui::Vec2 = egui::vec2(620.0, 640.0);

type Seen = Vec<(String, egui::Pos2)>;

/// La fenêtre, comme `Shell::ui` la dessine : les panneaux, puis le clavier.
struct Window {
    it: Played,
    ctx: egui::Context,
    size: egui::Vec2,
    time: f64,
}

impl Window {
    /// Cent messages dans le dossier ouvert, aucun d'ouvert.
    fn new(size: egui::Vec2) -> Self {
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

    fn frame(&mut self, events: Vec<egui::Event>) -> Seen {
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

    fn rest(&mut self) -> Seen {
        for _ in 0..3 {
            self.frame(Vec::new());
        }
        self.frame(Vec::new())
    }

    fn press(&mut self, it: egui::Key) -> Seen {
        self.frame(vec![key(it, true), key(it, false)]);
        self.rest()
    }

    fn click(&mut self, label: &str) -> Seen {
        let at = place(&self.rest(), label);
        self.frame(click(at));
        self.frame(vec![egui::Event::PointerGone]);
        self.rest()
    }

    /// Fait défiler la liste vers le bas.
    fn scroll(&mut self, by: f32) -> Seen {
        let over = lines(&self.rest())[0].1;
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
    fn search(&mut self, words: &str) {
        self.press(egui::Key::Slash);
        self.it.shell.query.clear();
        self.frame(vec![egui::Event::Text(words.to_owned())]);
        self.press(egui::Key::Enter);
        assert_eq!(self.it.shell.query, words, "le témoin : la saisie");
        assert!(self.it.shell.searching.is_some(), "le témoin : rien ne part");
    }

    fn answer(&mut self, words: &str, ids: std::ops::RangeInclusive<i64>, cut: bool) -> Seen {
        self.it.say(Reply::Search {
            query: words.to_owned(),
            results: Box::new(dto::Results {
                count: ids.clone().count(),
                truncated: cut,
                rows: ids.map(row).collect(),
                search_available: true,
                semantic: None,
            }),
        });
        self.rest()
    }
}

/// Les lignes à l'écran, et où.
fn lines(texts: &Seen) -> Seen {
    let mut lines = texts.clone();
    lines.retain(|it| it.0.starts_with("Sujet "));
    lines
}

fn says(texts: &Seen, label: &str) -> bool {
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
        window.it.shell.ask_search("facture".to_owned());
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
    assert!(says(&texts, "Les 200 messages les plus proches de « livre »."));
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
