//! Les dernières recherches, sous le champ vide.
//!
//! **En mémoire seulement** : ce qu'on cherche dit ce qu'on a reçu. Rien n'en va sur le disque, ni dans
//! le journal, et la liste le dit elle-même.

use std::collections::VecDeque;

use mailapi::dispatch::Sort;
use mailapi::souvenir::{Params, Source};

use super::Shell;
use crate::theme;

/// Combien se retiennent. Zéro : aucune, et rien ne se propose.
const KEPT: usize = 5;

#[derive(Debug, Default)]
pub(super) struct Recalled {
    /// La plus récente d'abord : son nom à l'écran, et la demande.
    last: VecDeque<(String, Params)>,
    open: bool,
    /// Le champ avait le focus à l'image d'avant.
    held: bool,
    /// Celle que les flèches désignent.
    at: Option<usize>,
}

impl Recalled {
    /// La liste est à l'écran.
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    fn keep(&mut self, name: String, asked: Params) {
        self.last.retain(|it| it.0 != name);
        self.last.push_front((name, asked));
        self.last.truncate(KEPT);
    }
}

impl Shell {
    /// Retient la recherche affichée, sous ce qu'on y lit : ses mots, et ce qui a été choisi.
    pub(super) fn remember_search(&mut self) {
        let said = &self.found.said;
        let chosen = said.understood.iter().flat_map(|it| &it.applied);
        let chosen = chosen
            .filter(|it| it.source == Source::Filter)
            .map(super::refining::label);
        let typed = Some(said.asked.query.clone()).filter(|it| !it.is_empty());
        let name: Vec<String> = typed.into_iter().chain(chosen).collect();
        if !name.is_empty() {
            let asked = said.asked.clone();
            self.recalled.keep(name.join(", "), asked);
        }
    }

    /// Avant le champ, qui prendrait ces touches : les flèches choisissent, Entrée relance.
    pub(super) fn recall_keys(&mut self, ui: &egui::Ui) {
        if !self.recalled.open {
            return;
        }
        let pressed = |key| ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, key));
        let count = self.recalled.last.len();
        if pressed(egui::Key::ArrowDown) {
            let next = self.recalled.at.map_or(0, |it| it + 1);
            self.recalled.at = Some(next.min(count.saturating_sub(1)));
        }
        if pressed(egui::Key::ArrowUp) {
            self.recalled.at = self.recalled.at.and_then(|it| it.checked_sub(1));
        }
        if let Some(at) = self.recalled.at
            && pressed(egui::Key::Enter)
        {
            self.recall(at);
            ui.ctx().memory_mut(egui::Memory::stop_text_input);
        }
    }

    /// Les dernières recherches, sous le champ qu'on vient de prendre et où rien n'est écrit.
    pub(super) fn recall_list(&mut self, field: &egui::Response) {
        let taken = field.has_focus();
        if (taken && !self.recalled.held) || field.clicked() {
            self.recalled.open = true;
            self.recalled.at = None;
        }
        self.recalled.held = taken;
        if !self.query.is_empty() || self.recalled.last.is_empty() {
            self.recalled.open = false;
        }
        if !self.recalled.open {
            return;
        }
        let mut chosen = None;
        egui::Popup::from_response(field)
            .id(egui::Id::new("recherches-recentes"))
            .open(true)
            .gap(2.0)
            .width(field.rect.width())
            .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
            .show(|ui| {
                ui.spacing_mut().interact_size.y = super::panes::CONTROL;
                ui.label(egui::RichText::new("Recherches récentes").small().weak());
                for (rank, (name, _)) in self.recalled.last.iter().enumerate() {
                    let button = egui::Button::new(name).truncate();
                    let line = ui
                        .with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                            theme::marked(ui, button, self.recalled.at == Some(rank))
                        })
                        .inner;
                    if line.clicked() {
                        chosen = Some(rank);
                    }
                }
                let note = "Oubliées quand mailcore se ferme.";
                ui.label(egui::RichText::new(note).small().weak());
            });
        // Presser une ligne quitte le champ : elle reste là jusqu'à ce qu'on relâche.
        let pressing = field.ctx.input(|it| it.pointer.any_down());
        if let Some(rank) = chosen {
            self.recall(rank);
        } else if !taken && !pressing {
            self.recalled.open = false;
        }
    }

    fn recall(&mut self, rank: usize) {
        self.recalled.open = false;
        let Some((_, asked)) = self.recalled.last.get(rank).cloned() else {
            return;
        };
        self.query.clone_from(&asked.query);
        let newest = asked.sort == Sort::Date;
        self.refining.recall(asked);
        self.run_search_as(newest);
    }
}
