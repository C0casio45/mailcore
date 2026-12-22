//! La colonne de gauche : les boîtes, les comptes et leurs dossiers.

use super::rows::{cell, cell_from_right};
use super::{HOME, Shell, View, fill_panel};
use crate::theme::{self, ROW_HEIGHT};

/// Ce qu'une ligne de la colonne de gauche a reçu.
struct SideDone {
    open: bool,
    fold: bool,
}

/// Une ligne de la colonne de gauche : toute sa largeur se clique, sa flèche la déplie.
fn side_line(ui: &mut egui::Ui, line: &crate::side::Line, here: Option<i64>) -> SideDone {
    let size = egui::vec2(ui.available_width(), ROW_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &line.label));
    #[allow(clippy::cast_precision_loss)]
    let left = rect.left() + 4.0 + line.depth as f32 * 12.0;
    let arrow = egui::Rect::from_min_size(
        egui::pos2(left, rect.top()),
        egui::vec2(SIDE_ARROW, ROW_HEIGHT),
    );
    let fold = line.open.map(|open| {
        let arrow = ui
            .interact(arrow, response.id.with("plier"), egui::Sense::click())
            .on_hover_text(if open { "Replier" } else { "Déplier" });
        let label = if open { "Replier" } else { "Déplier" };
        arrow.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
        (arrow, open)
    });
    // Un compte déplié montre sa boîte de réception dessous : c'est elle qui est choisie.
    let selected =
        here.is_some() && line.folder == here && !(line.account && line.open == Some(true));
    let hovered = ui.rect_contains_pointer(rect);
    if selected || hovered {
        let fill = if selected {
            ui.visuals().selection.bg_fill
        } else {
            ui.visuals().widgets.hovered.weak_bg_fill
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, fill);
    }
    if let Some((arrow, open)) = &fold {
        let small = egui::Rect::from_center_size(arrow.rect.center(), egui::Vec2::splat(10.0));
        let icon = arrow.clone().with_new_rect(small);
        let openness = if *open { 1.0 } else { 0.0 };
        egui::collapsing_header::paint_default_icon(ui, openness, &icon);
    }
    let mut right = rect.right() - 6.0;
    // Déplié, le compte laisse sa boîte de réception porter le nombre.
    if line.unread > 0 && !(line.account && line.open == Some(true)) {
        let count = egui::RichText::new(line.unread.to_string())
            .strong()
            .color(theme::accent(ui.ctx()));
        right = cell_from_right(ui, rect, right, count, None);
    }
    let text = egui::RichText::new(&line.label);
    let text = if line.unread > 0 || line.account {
        text.strong()
    } else {
        text
    };
    let start = left + SIDE_ARROW + 2.0;
    cell(ui, rect, start, (right - start).max(0.0), text);
    let folded = fold.is_some_and(|(arrow, _)| arrow.clicked());
    // Un compte sans boîte de réception n'a rien à ouvrir : son nom le déplie.
    let nothing = line.folder.is_none();
    let clicked = response.clicked() && !folded;
    SideDone {
        open: clicked && !nothing,
        fold: folded || (clicked && nothing),
    }
}

/// La place de la flèche.
const SIDE_ARROW: f32 = 14.0;

impl Shell {
    /// Le panneau des dossiers, groupés par compte.
    ///
    /// 96 dossiers sur 11 comptes, et `INBOX` existe dans presque chacun : une liste plate de
    /// chemins complets donne des entrées indiscernables. Le compte en intitulé, le dernier
    /// segment indenté selon la profondeur.
    pub(super) fn folders_pane(&mut self, ui: &mut egui::Ui) {
        fill_panel(ui);
        let mut to_open = None;
        let mut to_show = None;
        let mut to_fold = None;
        let in_messages = self.view == View::Messages;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if self.folders.is_empty() {
                    ui.add_space(6.0);
                    ui.weak(format!(
                        "Aucun dossier. {}",
                        self.where_to_set("Ajouter un compte…")
                    ));
                }
                let here = self
                    .current
                    .filter(|_| in_messages && self.results.is_none());
                if let Some(home) = &self.home {
                    let line = crate::side::Line {
                        key: String::new(),
                        label: home.path.clone(),
                        folder: Some(HOME),
                        unread: home.unread,
                        total: home.total,
                        depth: 0,
                        open: None,
                        account: false,
                    };
                    if side_line(ui, &line, here).open {
                        to_open = Some(HOME);
                    }
                    ui.add_space(8.0);
                }
                for line in &self.side {
                    let done = side_line(ui, line, here);
                    if done.open {
                        to_open = line.folder;
                    }
                    if done.fold {
                        to_fold = Some(line.key.clone());
                    }
                }

                // **Ce qui n'est pas encore parti**, et seulement quand il y en a : le reste se
                // consulte par le menu. Une ligne vide en permanence est une ligne à lire.
                let waiting = self
                    .outbox
                    .iter()
                    .filter(|it| {
                        it.state == "queued"
                            || it.state == "sending"
                            || it.state == "failed"
                            || it.in_flight
                    })
                    .count();
                let doubtful = self.outbox.iter().filter(|it| it.doubtful).count();
                let running = self
                    .jobs
                    .iter()
                    .filter(|job| job.state == "running")
                    .count();
                let entries = [
                    (
                        View::Outbox,
                        "File d'envoi",
                        // Le doute passe devant le compte en attente : c'est le seul état qui
                        // demande une décision, et il ne doit pas se noyer dans un nombre.
                        match (waiting, doubtful) {
                            (_, 1..) => Some((format!("⚠ {doubtful}"), theme::warn(ui.ctx()))),
                            (0, 0) => None,
                            (n, 0) => Some((n.to_string(), ui.visuals().weak_text_color())),
                        },
                    ),
                    (
                        View::Drafts,
                        "Brouillons en cours",
                        (!self.drafts.is_empty()).then(|| {
                            (
                                self.drafts.len().to_string(),
                                ui.visuals().weak_text_color(),
                            )
                        }),
                    ),
                    (
                        View::Activity,
                        "Activité",
                        if running > 0 {
                            Some((
                                format!("{running} en cours"),
                                ui.visuals().weak_text_color(),
                            ))
                        } else if self.catching_up() {
                            // Pas une tâche — rien à annuler —, mais du travail de fond qu'on
                            // doit pouvoir voir sans chercher : la vue dit lequel.
                            Some((
                                self.background_label().to_owned(),
                                ui.visuals().weak_text_color(),
                            ))
                        } else {
                            None
                        },
                    ),
                ];
                let entries = entries
                    .into_iter()
                    .filter(|(view, _, badge)| self.view == *view || badge.is_some());
                for (index, (view, name, badge)) in entries.enumerate() {
                    if index == 0 {
                        ui.add_space(8.0);
                    }
                    ui.horizontal(|ui| {
                        ui.set_height(ROW_HEIGHT);
                        if ui.selectable_label(self.view == view, name).clicked() {
                            to_show = Some(view);
                        }
                        if let Some((text, color)) = badge {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.colored_label(color, egui::RichText::new(text).strong());
                                },
                            );
                        }
                    });
                }
            });
        if let Some(key) = to_fold {
            self.folds.toggle(&key);
            self.side = crate::side::lines(&self.folders, &self.folds);
        }
        if let Some(id) = to_open {
            self.open_folder(id);
        }
        if let Some(view) = to_show {
            self.show_view(view);
        }
    }
}
