//! Choisir plusieurs messages, pour les ranger ensemble.
//!
//! Le choix vaut pour **la liste où il a été fait** : changer de dossier, chercher ou écrire le
//! défait. Et ne se range que ce qui se voit : un message choisi qu'une relecture a retiré de la
//! liste n'est ni compté ni touché.

use std::collections::HashSet;

use super::moving::Shown;
use super::{SECONDARY_TEXT, Shell, View, dto, rows};

pub(super) const PICK_KEY: egui::Key = egui::Key::X;

/// Au-delà, les expéditeurs se comptent sans se nommer.
const NAMED: usize = 60;

#[derive(Debug, Default)]
pub(super) struct Picking {
    /// La liste où l'on choisit. `None` : on ne choisit pas.
    shown: Option<Shown>,
    ids: HashSet<i64>,
    /// D'où part Maj+clic.
    anchor: Option<i64>,
    /// Demandé par le menu ou sa touche : reste, même sans rien de choisi.
    asked: bool,
}

impl Picking {
    pub(super) fn has(&self, id: i64) -> bool {
        self.ids.contains(&id)
    }
}

impl Shell {
    pub(super) fn is_picking(&self) -> bool {
        self.view == View::Messages
            && self
                .picking
                .shown
                .as_ref()
                .is_some_and(|it| *it == self.shown_now())
    }

    /// Le choix d'une autre liste ne revient pas quand on y retourne.
    pub(super) fn follow_picking(&mut self) {
        if self.picking.shown.is_some() && !self.is_picking() {
            self.picking = Picking::default();
        }
    }

    pub(super) fn stop_picking(&mut self) {
        self.picking = Picking::default();
    }

    /// Les messages choisis, dans l'ordre de la liste.
    pub(super) fn picked(&self) -> Vec<&dto::Row> {
        self.visible()
            .iter()
            .filter(|it| self.picking.has(it.id))
            .collect()
    }

    /// Commence, avec le message ouvert. Faux si une signature à moitié saisie pose sa question.
    fn start_picking(&mut self) -> bool {
        if self.is_picking() {
            return true;
        }
        // Aucun message n'a ce numéro : ce qu'on écrivait se range, même sous le message ouvert.
        if !self.makes_room_for(i64::MIN) {
            return false;
        }
        let open = self
            .selected
            .filter(|id| self.visible().iter().any(|it| it.id == *id));
        self.picking = Picking {
            shown: Some(self.shown_now()),
            ids: open.into_iter().collect(),
            anchor: open,
            asked: false,
        };
        true
    }

    /// X, ou « Choisir plusieurs messages ».
    pub(super) fn ask_to_pick(&mut self) {
        if self.view == View::Messages && self.start_picking() {
            self.picking.asked = true;
        }
    }

    /// Ctrl+clic : celui-ci en plus, ou en moins.
    pub(super) fn pick(&mut self, id: i64) {
        if !self.start_picking() {
            return;
        }
        if !self.picking.ids.remove(&id) {
            self.picking.ids.insert(id);
        }
        self.picking.anchor = Some(id);
        if self.picking.ids.is_empty() && !self.picking.asked {
            self.stop_picking();
        }
    }

    /// Maj+clic : tous, du dernier choisi jusqu'à celui-ci.
    pub(super) fn pick_to(&mut self, id: i64) {
        if !self.start_picking() {
            return;
        }
        let rank = |id: i64| self.visible().iter().position(|it| it.id == id);
        let Some(to) = rank(id) else {
            return;
        };
        let from = self.picking.anchor.and_then(rank).unwrap_or(to);
        let range = from.min(to)..=from.max(to);
        let ids: Vec<i64> = self.visible()[range].iter().map(|it| it.id).collect();
        self.picking.ids.extend(ids);
        self.picking.anchor.get_or_insert(id);
    }

    /// Maj+flèche : le voisin en plus.
    pub(super) fn pick_next(&mut self, down: bool) {
        if !self.start_picking() {
            return;
        }
        let rows = self.visible();
        let at = self
            .picking
            .anchor
            .or(self.left_at)
            .and_then(|id| rows.iter().position(|it| it.id == id));
        let next = match at {
            Some(at) if down => at + 1,
            Some(at) => at.saturating_sub(1),
            None => 0,
        };
        let Some(id) = rows.get(next).map(|it| it.id) else {
            return;
        };
        self.picking.ids.insert(id);
        self.picking.anchor = Some(id);
        self.reveal = Some(id);
    }

    /// Ceux qui n'ont pas pu être rangés restent choisis : on dit où, sans les chercher.
    pub(super) fn pick_again(&mut self, ids: &[i64]) {
        self.picking = Picking {
            shown: Some(self.shown_now()),
            ids: ids.iter().copied().collect(),
            anchor: ids.last().copied(),
            asked: false,
        };
    }

    /// Le volet pendant qu'on choisit : combien, et de qui.
    pub(super) fn picked_pane(&self, ui: &mut egui::Ui) {
        let picked = self.picked();
        let title = match picked.len() {
            0 => "Choisir plusieurs messages".to_owned(),
            1 => "1 message choisi".to_owned(),
            many => format!("{many} messages choisis"),
        };
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(title)
                .strong()
                .size(super::SUBJECT_TEXT),
        );
        ui.add_space(4.0);
        let help = "Cliquez d'autres messages pour les ajouter ou les retirer.";
        ui.add(egui::Label::new(egui::RichText::new(help).weak()).wrap());
        ui.add_space(14.0);
        let mut senders: Vec<(&str, usize)> = Vec::new();
        let mut rank = std::collections::HashMap::new();
        for row in picked {
            let who = rows::sender(row);
            let at = *rank.entry(who).or_insert_with(|| {
                senders.push((who, 0));
                senders.len() - 1
            });
            if let Some(it) = senders.get_mut(at) {
                it.1 += 1;
            }
        }
        egui::ScrollArea::vertical()
            .id_salt("choisis")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (who, count) in senders.iter().take(NAMED) {
                    ui.horizontal(|ui| {
                        ui.set_height(26.0);
                        let ink = ui.visuals().strong_text_color();
                        ui.add(egui::Label::new(egui::RichText::new(*who).color(ink)).truncate());
                        if *count > 1 {
                            ui.weak(format!("{count} messages"));
                        }
                    });
                }
                let more = senders.len().saturating_sub(NAMED);
                if more > 0 {
                    let said = super::plural(more, "autre expéditeur", "autres expéditeurs");
                    ui.label(egui::RichText::new(said).weak().size(SECONDARY_TEXT));
                }
            });
    }
}

/// La coche d'une ligne choisie, à la place du point.
pub(super) fn tick(painter: &egui::Painter, center: egui::Pos2, color: egui::Color32) {
    let at = |x: f32, y: f32| center + egui::vec2(x, y);
    let points = vec![at(-5.0, 0.5), at(-1.5, 4.0), at(5.0, -4.0)];
    painter.add(egui::Shape::line(points, egui::Stroke::new(2.0, color)));
}

#[cfg(test)]
#[path = "picking_tests.rs"]
mod tests;
