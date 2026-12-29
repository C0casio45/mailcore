//! La liste des messages : virtualisée, parcourue au clavier, et la même que l'on cherche ou non.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use mailapi::dispatch::Sort;
use mailapi::dto;
use mailapi::souvenir::Params;

use super::rows::{Around, MARK, RowAction, WIDEST, row_widget};
use super::seeking::Said;
use super::{Phase, Shell, dates, empty_state, semantic_banner};
use crate::spans::{self, Spans};
use crate::theme;
use crate::worker::HOME;

/// Le blanc au-dessus de la première ligne et sous la dernière.
const PAD: f32 = 6.0;

/// Combien de lignes avant la fin des résultats la suite se demande.
const AHEAD: usize = 30;

const NOT_ALL_INDEXED: &str = "Des messages ne sont pas encore indexés : ce que vous cherchez y est \
                               peut-être. Échap revient au dossier.";

/// Un problème de la liste, et « Réessayer ». Vrai quand on le demande.
pub(super) fn trouble(ui: &mut egui::Ui, text: String) -> bool {
    let frame = egui::Frame::NONE.inner_margin(egui::Margin {
        left: 28,
        right: 12,
        top: 6,
        bottom: 8,
    });
    // La forme de la ligne de problème : même hauteur de bouton, à côté de la phrase.
    let again = frame.show(ui, |ui| {
        ui.spacing_mut().interact_size.y = super::panes::CONTROL;
        ui.spacing_mut().button_padding.x = 14.0;
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(theme::warn(ui.ctx()), text);
            ui.add_space(8.0);
            ui.button("Réessayer").clicked()
        })
        .inner
    });
    again.inner
}

/// Ce qui se déduit d'une réponse de recherche, une fois et pas à chaque image.
#[derive(Debug, Default)]
pub(super) struct Found {
    groups: Vec<(usize, String)>,
    spans: Spans,
    /// Les mots cherchés, repliés, pour les montrer dans l'objet.
    words: Vec<String>,
    /// Le dossier des résultats que la liste ouverte connaissait : la recherche n'en donne pas.
    folders: HashMap<i64, i64>,
    /// Ceux que cette liste montrait non lus. Le service rend tout résultat « non lu », faute de
    /// dossier où lire le drapeau : croire la réponse mettrait toute la recherche en demi-gras.
    unread: HashSet<i64>,
    /// Le service a rempli la limite : il y en a sans doute d'autres. Posé avant
    /// [`Shell::show_results`], et gardé quand une ligne part ou revient.
    pub(super) cut: bool,
    /// Du plus récent au plus ancien, et le service l'a vraiment fait.
    pub(super) newest: bool,
    /// Ce que la réponse a dit, gardé quand une ligne part ou revient.
    pub(super) said: Said,
    /// Un résultat de chaque dossier : leurs noms font la largeur de la colonne.
    one_of_each: Vec<i64>,
}

impl Found {
    /// Le dossier d'un résultat, quand la liste ouverte le connaissait.
    pub(super) fn folder_of(&self, id: i64) -> Option<i64> {
        self.folders.get(&id).copied()
    }
}

/// Les mots à montrer : ni les guillemets, ni `from:quelqu'un`.
fn words_of(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter(|it| !it.contains(':'))
        .map(|it| {
            it.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|it| it.chars().count() > 1)
        .collect()
}

impl Shell {
    /// Les résultats d'une recherche prennent la place de la liste.
    pub(super) fn show_results(&mut self, mut rows: Vec<dto::Row>) {
        let understood = self.found.said.understood.is_some();
        if understood {
            self.found.said.arrange(&mut rows);
        } else {
            spans::words_first(&mut rows);
        }
        let (cut, newest) = (self.found.cut, self.found.newest);
        // Une ligne remise par « Annuler » revient à sa date, et pas au rang qu'elle avait dans
        // l'autre ordre. Trouvée par le sens seul, elle n'est pas de cette liste.
        if newest {
            rows.retain(|it| it.found_by != Some(dto::FoundBy::Meaning));
            rows.sort_by_key(|it| std::cmp::Reverse(it.date));
        }
        let groups = if understood {
            self.found.said.titles(&rows, newest)
        } else {
            spans::groups(&rows, &self.searched, cut, newest)
        };
        let words = words_of(&match self.found.said.shown_words() {
            Some(it) => it,
            None => self.searched.clone(),
        });
        let before: Vec<usize> = groups.iter().map(|it| it.0).collect();
        let wanted: HashSet<i64> = rows.iter().map(|it| it.id).collect();
        let said = std::mem::take(&mut self.found.said);
        let mut seen = HashSet::new();
        let first = |it: &dto::Row| said.places.get(&it.id).and_then(|it| it.first());
        let one_of_each = rows
            .iter()
            .filter(|it| first(it).is_some_and(|it| seen.insert(it.folder)))
            .map(|it| it.id)
            .collect();
        self.found = Found {
            cut,
            newest,
            said,
            one_of_each,
            spans: Spans::titled(&before),
            groups,
            words,
            unread: self
                .rows
                .iter()
                .filter(|it| it.unread && wanted.contains(&it.id))
                .map(|it| it.id)
                .collect(),
            folders: self
                .rows
                .iter()
                .filter(|it| wanted.contains(&it.id))
                .filter_map(|it| {
                    Some((it.id, it.folder.or(self.current.filter(|it| *it != HOME))?))
                })
                .collect(),
        };
        self.results = Some(rows);
    }

    /// L'ordre d'une réponse. Un service ancien ignore la demande de tri et rend le plus pertinent
    /// d'abord : ses lignes ont alors un score, qu'un tri par date ne donne pas. Le dire, et ne pas
    /// ranger ici : il ne rendrait que les plus pertinents, pas les plus récents.
    pub(super) fn learn_the_order(&mut self, asked: bool, rows: &[dto::Row]) {
        self.found.newest = asked && rows.iter().all(|it| it.score.is_none());
        if asked && !self.found.newest {
            self.newest = false;
            self.sort_unknown = true;
            // La même liste qu'avant : elle ne bouge pas.
            self.to_top = false;
            self.say(
                theme::Tone::Attention,
                "Le service mailcore doit être mis à jour pour trier par date.",
            );
        }
    }

    /// Refait la recherche affichée, dans l'autre ordre.
    fn turn_the_order(&mut self) {
        self.newest = !self.found.newest;
        self.fresh_search = true;
        let sort = if self.newest {
            Sort::Date
        } else {
            Sort::Relevance
        };
        let asked = Params {
            sort,
            ..self.found.said.asked.clone()
        };
        self.ask_search(asked);
    }

    /// Le geste du tri, quand il y a de quoi trier et un service qui sait le faire.
    fn sort_button(&self, ui: &mut egui::Ui) -> bool {
        let (what, why) = if self.found.newest {
            ("Trier par pertinence", "Les plus proches des mots d'abord")
        } else {
            ("Trier par date", "Les plus récents d'abord")
        };
        ui.spacing_mut().interact_size.y = 0.0;
        ui.spacing_mut().button_padding = egui::vec2(0.0, 2.0);
        let text = egui::RichText::new(what).size(theme::SMALL_SIZE);
        let button = theme::quiet(ui, text, false);
        ui.add(button).on_hover_text(why).clicked()
    }

    /// La hauteur de la liste affichée : ce qu'un banc parcourt.
    pub(super) fn list_height(&self) -> f32 {
        self.spans_shown().height(self.total()) + 2.0 * PAD
    }

    fn spans_shown(&self) -> &Spans {
        if self.results.is_some() {
            &self.found.spans
        } else {
            &self.spans
        }
    }

    /// Le compte d'une ligne, quand la liste en réunit plusieurs, et le dossier d'un résultat quand le
    /// service le dit. `Some("")` : on ne sait pas.
    fn account_of(&self, row: &dto::Row) -> Option<Cow<'_, str>> {
        let found = self.results.is_some();
        if found && !self.found.said.places.is_empty() {
            let place = self.place_of(row.id, self.has_a_pane());
            return Some(place.unwrap_or_default().into());
        }
        let mixed = found || self.current == Some(HOME);
        if !mixed || !self.names.several() {
            return None;
        }
        let folder = row
            .folder
            .or_else(|| self.found.folder_of(row.id))
            .and_then(|id| self.folders.iter().find(|it| it.id == id));
        let account = folder.map_or("", |it| self.names.short(it.account_id, &it.account));
        Some(account.into())
    }

    /// La largeur de la colonne des comptes : le plus long des noms, dans des bornes.
    fn account_room(&self, ui: &egui::Ui) -> f32 {
        let font = egui::FontId::proportional(theme::SMALL_SIZE);
        let wide = |name: &str| {
            let color = egui::Color32::PLACEHOLDER;
            let shown = ui
                .painter()
                .layout_no_wrap(name.to_owned(), font.clone(), color);
            shown.size().x
        };
        if self.results.is_some() && !self.found.one_of_each.is_empty() {
            let tight = self.has_a_pane();
            let ids = self.found.one_of_each.iter();
            let named = ids.filter_map(|id| self.place_of(*id, tight));
            return super::rows::place_room(named.map(|it| wide(&it)).fold(0.0, f32::max));
        }
        let widest = self.names.shown().map(wide).fold(0.0, f32::max);
        super::rows::account_room(widest)
    }

    /// La ligne où l'on en est : celle du message ouvert, ou du dernier refermé.
    pub(super) fn place_in_list(&self) -> Option<usize> {
        let id = self.selected.or(self.left_at)?;
        self.visible().iter().position(|it| it.id == id)
    }

    /// Referme le message. La liste retrouve sa largeur, et le clavier repart d'où il en était.
    pub(super) fn close_message(&mut self) {
        self.left_at = self.selected.take();
        // Ce qu'on écrit garde la place : en fenêtre étroite, il disparaîtrait avec le message.
        self.reader_front = self.compose.is_some() || self.editor.is_some();
        self.message = None;
        self.reading_closed();
        self.body.clear();
        self.thread.clear();
        self.open_error = None;
        self.opening = false;
        self.behind = None;
    }

    /// Ce que la recherche par le sens a à dire. **Sous les résultats quand il y en a** : on lit
    /// d'abord ce qu'on cherchait. Sans résultat, au-dessus : c'est peut-être l'explication.
    fn about_meaning(&self, ui: &mut egui::Ui, below: bool) {
        use dto::SemanticState::{Disabled, Ready};
        let Some(semantic) = self.semantic.as_ref().filter(|_| self.results.is_some()) else {
            return;
        };
        if matches!(semantic.state, Ready | Disabled) {
            return;
        }
        let frame = egui::Frame::NONE.inner_margin(egui::Margin {
            left: 28,
            right: 12,
            top: 6,
            bottom: 8,
        });
        let say = |ui: &mut egui::Ui| semantic_banner(ui, semantic);
        if below {
            egui::Panel::bottom("sens")
                .frame(frame)
                .resizable(false)
                .show(ui, say);
        } else {
            frame.show(ui, say);
        }
    }

    /// Rien ne répond. Ce que l'écran en sait, et pas plus : un message pas encore indexé, ou une demande
    /// mal comprise, ne se devine pas d'ici.
    fn nothing_found(&self, ui: &mut egui::Ui) {
        let said = &self.found.said;
        let labelled = (said.understood.as_ref()).is_some_and(|it| !it.applied.is_empty());
        if !labelled {
            empty_state(
                ui,
                &format!("Rien ne contient « {} ».", self.searched),
                if said.is_partial() {
                    NOT_ALL_INDEXED
                } else {
                    "Essayez moins de mots, ou from: pour un expéditeur. Échap revient au dossier."
                },
            );
            return;
        }
        empty_state(
            ui,
            "Aucun message trouvé avec ces étiquettes.",
            if said.is_partial() {
                NOT_ALL_INDEXED
            } else {
                "Retirez-en une, ou essayez moins de mots. Échap revient au dossier."
            },
        );
    }

    /// La page que le service a refusée, et de quoi la redemander : elle ne se redemande pas seule.
    fn refused_page(&mut self, ui: &mut egui::Ui) {
        let Some(why) = self
            .page_refused
            .as_ref()
            .filter(|_| self.results.is_none())
        else {
            return;
        };
        if trouble(ui, format!("⚠ La liste n'a pas pu être lue : {why}")) {
            self.page_refused = None;
            self.request_page();
        }
    }

    /// La liste, virtualisée.
    pub(super) fn list_pane(&mut self, ui: &mut egui::Ui) {
        let total = self.total();
        self.about_meaning(ui, total > 0);
        self.refused_page(ui);
        self.labels_line(ui);
        self.lost_line(ui);
        // Une étiquette retirée a pu vider la recherche.
        let total = self.total().min(total);
        // Rien n'est chargé : « Aucun message ici » serait faux.
        if self.results.is_none() && self.page_refused.is_some() && self.rows.is_empty() {
            return;
        }

        // Par date, il faut tous les mots : l'autre ordre trouve peut-être ce qui manque ici.
        if total == 0 && self.results.is_some() && self.found.newest {
            let margin = egui::Margin {
                left: 28,
                top: 12,
                ..egui::Margin::ZERO
            };
            let frame = egui::Frame::NONE.inner_margin(margin);
            if frame.show(ui, |ui| self.sort_button(ui)).inner {
                self.turn_the_order();
            }
        }

        // **Un état vide qui dit quelque chose.** Une zone blanche ne distingue pas « rien
        // trouvé » de « pas encore répondu ».
        // Une recherche a sa réponse même si le dossier qu'elle recouvre se charge encore.
        let answered = self.results.is_some() || !self.loading_page;
        if total == 0 && self.searching.is_none() && answered {
            if self.results.is_some() && self.search_broken {
                empty_state(
                    ui,
                    "La recherche ne marche pas pour l'instant.",
                    "Pour la réparer : Paramètres → Entretien → « Reconstruire l'index ».",
                );
            } else if self.results.is_some() {
                self.nothing_found(ui);
            } else if self.current.is_some() {
                empty_state(ui, "Aucun message ici.", "");
            }
            return;
        }

        if self.results.is_none() {
            self.spans.follow(&self.rows, dates::day_of);
        }
        let can_mark = self.results.is_none() && self.current.is_some();
        let mut to_open = None;
        let mut to_toggle = None;
        let mut to_turn = false;
        let sortable = self.results.is_some()
            && total > 1
            && !self.sort_unknown
            && self.found.said.can_be_sorted();
        let mut need_more = false;
        let mut focused = false;
        let place = self.place_in_list();
        let reveal = self
            .reveal
            .take()
            .and_then(|id| self.visible().iter().position(|it| it.id == id));
        let follow = std::mem::take(&mut self.follow_focus);
        let to_top = std::mem::take(&mut self.to_top);
        // Sans message à côté, une ligne n'a pas à traverser un grand écran.
        let widest = if self.narrow || self.has_a_pane() {
            f32::INFINITY
        } else {
            WIDEST
        };
        let groups: &[(usize, String)] = if self.results.is_some() {
            &self.found.groups
        } else {
            &[]
        };
        let words: &[String] = if self.results.is_some() {
            &self.found.words
        } else {
            &[]
        };
        let places = self.spans_shown();
        let account_room = self.account_room(ui);
        let picking = self.is_picking();

        let mut area = egui::ScrollArea::vertical()
            // Deux défilements : quitter une recherche ramène où l'on était dans le dossier.
            .id_salt(if self.results.is_some() {
                "résultats"
            } else {
                "lignes"
            })
            .auto_shrink([false, false])
            .animated(false);
        if to_top {
            area = area.vertical_scroll_offset(0.0);
        }
        if self.bench_state.phase == Phase::Scrolling {
            area = area.vertical_scroll_offset(self.bench_state.offset);
        }
        area.show_viewport(ui, |ui, viewport| {
            ui.set_height(places.height(total) + 2.0 * PAD);
            ui.set_width(ui.available_width());
            let origin = ui.max_rect().min + egui::vec2(0.0, PAD);
            let width = ui.max_rect().width().min(widest);
            let rect_of = |rank: usize| {
                egui::Rect::from_min_size(
                    origin + egui::vec2(0.0, places.top(rank)),
                    egui::vec2(width, spans::ROW),
                )
            };
            if let Some(rank) = reveal {
                ui.scroll_to_rect(rect_of(rank).expand2(egui::vec2(0.0, PAD)), None);
            }
            let range = places.visible(viewport.min.y - PAD, viewport.max.y - PAD, total);
            let ahead = self.results.is_some() && range.end + AHEAD >= total;
            if range.end > self.visible().len() || (ahead && self.found.said.continues()) {
                need_more = true;
            }
            // **Une seule ligne se prend avec Tab** : celle où l'on en est, ou la première. Les
            // flèches font le reste ; sinon, atteindre le message demanderait trente Tab.
            let reachable = place.filter(|it| range.contains(it)).unwrap_or(range.start);
            for (at, title) in groups {
                let first = rect_of(*at);
                let line = egui::Rect::from_min_max(
                    egui::pos2(first.left() + MARK, first.top() - spans::GROUP + 10.0),
                    egui::pos2(first.right(), first.top()),
                );
                if ui.is_rect_visible(line) {
                    let builder = egui::UiBuilder::new().max_rect(line);
                    let text = egui::RichText::new(title).size(theme::SMALL_SIZE).weak();
                    let title = egui::Label::new(text).truncate();
                    ui.scope_builder(builder, |ui| {
                        if *at > 0 || !sortable {
                            ui.add(title);
                            return;
                        }
                        // Le geste d'abord, à droite : c'est le titre qui cède la place.
                        let layout = egui::Layout::right_to_left(egui::Align::Min);
                        ui.with_layout(layout, |ui| {
                            ui.add_space(12.0);
                            to_turn |= self.sort_button(ui);
                            ui.add_space(12.0);
                            let layout = egui::Layout::left_to_right(egui::Align::Min);
                            ui.with_layout(layout, |ui| ui.add(title));
                        });
                    });
                }
            }
            for rank in range {
                // Pas encore chargée : un vide. La barre de défilement reste juste.
                let Some(row) = self.visible().get(rank) else {
                    break;
                };
                let kept_in = self.account_of(row);
                let around = Around {
                    selected: !picking && self.selected == Some(row.id),
                    picked: picking && self.picking.has(row.id),
                    can_mark,
                    whole_date: self.results.is_some(),
                    read_unknown: self.results.is_some()
                        && self.found.said.understood.is_none()
                        && !self.found.unread.contains(&row.id),
                    account: kept_in.as_deref(),
                    account_room,
                    reachable: rank == reachable,
                    words,
                };
                let (response, action) = row_widget(ui, rect_of(rank), row, around);
                if follow && place == Some(rank) {
                    response.request_focus();
                }
                if response.has_focus() {
                    focused = true;
                    // Les flèches vont au message d'à côté, pas au bouton d'à côté.
                    let filter = egui::EventFilter {
                        vertical_arrows: true,
                        ..egui::EventFilter::default()
                    };
                    ui.memory_mut(|it| it.set_focus_lock_filter(response.id, filter));
                }
                match action {
                    Some(RowAction::Open) => to_open = Some(row.id),
                    Some(RowAction::ToggleRead) => to_toggle = Some(row.id),
                    None => {}
                }
            }
        });
        // Une ligne qu'on vient de choisir hors de l'écran n'a pas pu prendre le focus : il
        // l'attend à l'image suivante.
        self.row_focused = focused || (follow && place.is_some());
        if follow && !focused && place.is_some() {
            self.follow_focus = true;
            ui.ctx().request_repaint();
        }

        if need_more {
            self.request_page();
            if let Some(at) = self.page_retry {
                let wait = at.saturating_duration_since(Instant::now());
                ui.ctx().request_repaint_after(wait);
            }
        }
        if let Some(id) = to_open {
            self.follow_focus = self.row_focused;
            let held = ui.input(|it| it.modifiers);
            if held.shift {
                self.pick_to(id);
            } else if held.command || picking {
                self.pick(id);
            } else {
                self.open_message(id, false);
            }
        }
        if let Some(id) = to_toggle {
            self.toggle_read(id);
        }
        if to_turn {
            self.turn_the_order();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::{opened, reading};
    use super::*;
    use crate::settle::tests::{Screen, key, place, settled};

    fn row(id: i64, folder: Option<i64>) -> dto::Row {
        dto::Row {
            id,
            folder,
            subject: format!("Sujet {id}"),
            ..opened("a@exemple.fr", None, &[], "corps").row
        }
    }

    fn inbox(id: i64, account: i64) -> dto::Folder {
        dto::Folder {
            id,
            account: format!("imap.compte{account}.fr"),
            account_id: Some(account),
            path: "INBOX".to_owned(),
            kind: "inbox".to_owned(),
            total: 3,
            unread: 0,
        }
    }

    fn says(texts: &[(String, egui::Pos2)], label: &str) -> bool {
        texts.iter().any(|it| it.0 == label)
    }

    /// Le compte se lit là où plusieurs se mélangent, et nulle part ailleurs.
    #[test]
    fn the_account_is_named_only_where_several_are_mixed() {
        let mut shell = reading();
        shell.accounts.clear();
        shell.know_folders(vec![inbox(4, 1), inbox(6, 2)]);
        shell.current = Some(HOME);
        shell.rows = vec![row(1, Some(4)), row(2, Some(6))];
        shell.exhausted = true;
        let texts = settled(&mut Screen::new(), |ui| shell.list_pane(ui));
        assert!(says(&texts, "Compte1") && says(&texts, "Compte2"));
        // Un résultat que l'accueil montrait garde son compte ; un autre n'en invente pas.
        shell.searched = "sujet".to_owned();
        shell.show_results(vec![row(2, None), row(9, None)]);
        assert_eq!(shell.account_of(&row(2, None)).as_deref(), Some("Compte2"));
        assert_eq!(shell.account_of(&row(9, None)).as_deref(), Some(""));
        // Dans un dossier, il est écrit à gauche.
        shell.clear_search();
        shell.current = Some(4);
        assert_eq!(shell.account_of(&row(1, Some(4))), None);
        // Un seul compte : rien à distinguer.
        shell.know_folders(vec![inbox(4, 1)]);
        shell.current = Some(HOME);
        assert_eq!(shell.account_of(&row(1, Some(4))), None);
    }

    /// « Local Folders » était coupé à « Local Fold… ».
    #[test]
    fn a_long_account_name_widens_its_column_and_a_very_long_one_does_not_eat_the_subject() {
        let mut shell = reading();
        shell.accounts.clear();
        let mut wide = |name: &str| {
            let mut other = inbox(6, 2);
            other.account = name.to_owned();
            shell.know_folders(vec![inbox(4, 1), other]);
            let mut found = 0.0;
            settled(&mut Screen::new(), |ui| found = shell.account_room(ui));
            found
        };
        let usual = wide("Perso");
        let long = wide("Local Folders");
        assert!(long > usual, "{long} contre {usual}");
        assert_eq!(
            wide(&"Archives ".repeat(20)),
            super::super::rows::account_room(9_999.0)
        );
    }

    #[test]
    fn a_search_says_what_contains_the_words_and_what_does_not() {
        let mut shell = reading();
        shell.current = Some(4);
        let by = |id, by| dto::Row {
            found_by: Some(by),
            ..row(id, None)
        };
        shell.searched = "sujet".to_owned();
        shell.show_results(vec![
            by(1, dto::FoundBy::Meaning),
            by(2, dto::FoundBy::Words),
        ]);
        let texts = settled(&mut Screen::new(), |ui| shell.list_pane(ui));
        let exact = place(&texts, "1 message contient « sujet »");
        let near = place(&texts, "1 message sur le même sujet, sans ce mot");
        let (first, second) = (place(&texts, "Sujet 2"), place(&texts, "Sujet 1"));
        assert!(exact.y < first.y && first.y < near.y && near.y < second.y);
        // Rien trouvé : ce n'est pas un écran blanc.
        shell.show_results(Vec::new());
        let texts = settled(&mut Screen::new(), |ui| shell.list_pane(ui));
        assert!(says(&texts, "Rien ne contient « sujet »."));
    }

    /// Une recherche rend tout « non lu » : seul ce que la liste savait l'est se montre ainsi.
    #[test]
    fn a_result_is_unread_only_when_the_list_knew_it() {
        let mut shell = reading();
        shell.current = Some(4);
        shell.searched = "sujet".to_owned();
        let of = |id, unread| dto::Row {
            unread,
            ..row(id, None)
        };
        shell.rows = vec![of(1, true), of(2, false)];
        shell.show_results(vec![of(1, true), of(2, true), of(3, true)]);
        assert_eq!(shell.found.unread, HashSet::from([1]));
        // La ligne, elle, garde ce que le service a dit : l'ouvrir la marque lue.
        assert!(shell.visible().iter().all(|it| it.unread));
        let ctx = egui::Context::default();
        let mut dots = 0;
        let output = ctx.run_ui(egui::RawInput::default(), |ui| shell.list_pane(ui));
        for it in &output.shapes {
            dots += usize::from(matches!(&it.shape, egui::Shape::Circle(_)));
        }
        output.drop_without_applying_deltas();
        assert_eq!(dots, 1);
    }

    /// Ce qui manque à la recherche se lit après ce qu'elle a trouvé, et avant s'il n'y a rien.
    #[test]
    fn what_the_search_lacks_is_said_under_what_it_found() {
        let mut shell = reading();
        shell.current = Some(4);
        shell.searched = "sujet".to_owned();
        shell.semantic = Some(dto::Semantic {
            state: dto::SemanticState::ModelAbsent,
            sentence: "Aucun modèle.".to_owned(),
            gesture: None,
            attachments: None,
        });
        shell.show_results(vec![row(1, None)]);
        let texts = settled(&mut Screen::new(), |ui| shell.list_pane(ui));
        assert!(place(&texts, "Sujet 1").y < place(&texts, "Aucun modèle.").y);
        shell.show_results(Vec::new());
        let texts = settled(&mut Screen::new(), |ui| shell.list_pane(ui));
        let nothing = place(&texts, "Rien ne contient « sujet ».");
        assert!(place(&texts, "Aucun modèle.").y < nothing.y);
    }

    #[test]
    fn the_words_shown_are_the_words_typed() {
        assert_eq!(words_of("\"Facture  été\" from:lea a"), ["facture", "été"]);
    }

    /// Tab va à une ligne, une seule ; les flèches changent de message et le focus les suit.
    #[test]
    fn the_arrows_walk_the_list_from_a_focused_row() {
        let mut shell = reading();
        shell.know_folders(vec![inbox(4, 1)]);
        shell.folders[0].total = 100;
        shell.current = Some(4);
        shell.rows = (1..=100).map(|id| row(id, None)).collect();
        shell.exhausted = true;
        shell.selected = None;
        shell.message = None;
        let mut screen = Screen::new();
        let mut frame = |shell: &mut Shell, events: Vec<egui::Event>| {
            screen.frame(0.1, events, |ui| {
                shell.list_pane(ui);
                shell.keyboard(ui.ctx());
            })
        };
        let press = |pressed| vec![key(pressed, true), key(pressed, false)];
        frame(&mut shell, Vec::new());
        frame(&mut shell, press(egui::Key::Tab));
        frame(&mut shell, Vec::new());
        assert!(shell.row_focused, "Tab prend la première ligne");
        assert_eq!(shell.selected, None, "et n'ouvre rien");
        for wanted in 1..=60 {
            frame(&mut shell, press(egui::Key::ArrowDown));
            assert_eq!(shell.selected, Some(wanted));
            frame(&mut shell, Vec::new());
        }
        // Loin sous le bas de l'écran du départ : la ligne est en vue, et a toujours le focus.
        frame(&mut shell, Vec::new());
        let texts = frame(&mut shell, Vec::new());
        assert!(says(&texts, "Sujet 60") && !says(&texts, "Sujet 1"));
        assert!(shell.row_focused);
        // Refermé, le clavier repart de là.
        shell.close_message();
        frame(&mut shell, press(egui::Key::ArrowDown));
        assert_eq!(shell.selected, Some(61));
    }
}
