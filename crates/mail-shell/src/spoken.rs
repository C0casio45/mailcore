//! Ce qu'un lecteur d'écran reçoit et qu'egui ne donne pas seul : le nom d'un champ, une phrase dite
//! quand elle arrive, et le curseur posé dans le premier champ d'un formulaire.

use eframe::egui;

pub trait Spoken {
    /// Le nom de ce champ. egui n'en connaît que le contenu et l'exemple en gris : l'étiquette dessinée
    /// à côté n'est, pour lui, qu'un autre texte.
    #[must_use]
    fn named(self, name: &str) -> Self;

    /// Cette phrase se dit quand elle apparaît ou change, sans qu'on aille la chercher. `urgent` coupe
    /// la parole.
    #[must_use]
    fn announced(self, text: &str, urgent: bool) -> Self;

    /// Prend le curseur quand il apparaît, et seulement là.
    #[must_use]
    fn first(self) -> Self;
}

impl Spoken for egui::Response {
    fn named(self, name: &str) -> Self {
        self.ctx
            .accesskit_node_builder(self.id, |node| node.set_label(name));
        self
    }

    fn announced(self, text: &str, urgent: bool) -> Self {
        let id = self.id.with("dit");
        // Un compte à rebours change chaque seconde : il se dit une fois, pas dix.
        let before: Option<String> = self.ctx.data(|it| it.get_temp(id));
        let said = before
            .filter(|it| same_but_for_numbers(it, text))
            .unwrap_or_else(|| text.to_owned());
        self.ctx.data_mut(|it| it.insert_temp(id, said.clone()));
        let live = if urgent {
            egui::accesskit::Live::Assertive
        } else {
            egui::accesskit::Live::Polite
        };
        self.ctx.accesskit_node_builder(self.id, |node| {
            node.set_value(said);
            node.set_live(live);
        });
        self
    }

    fn first(self) -> Self {
        let id = self.id.with("arrivé");
        let frame = self.ctx.cumulative_frame_nr();
        let before: Option<u64> = self.ctx.data(|it| it.get_temp(id));
        self.ctx.data_mut(|it| it.insert_temp(id, frame));
        if before.is_none_or(|it| it + 1 < frame) {
            self.request_focus();
        }
        self
    }
}

fn same_but_for_numbers(a: &str, b: &str) -> bool {
    let words = |it: &str| -> String { it.chars().filter(|c| !c.is_ascii_digit()).collect() };
    a != b && words(a) == words(b)
}

/// Le focus, d'avant une question ou un menu jusqu'après. egui l'oublie avec ce qui se ferme : Tab
/// repartait du haut de la fenêtre.
#[derive(Debug, Default)]
pub struct Under {
    covered: bool,
    held: Option<egui::Id>,
    /// Vient de se fermer. Le focus de ce qui a disparu ne tombe qu'à la fin de cette image.
    returning: bool,
}

impl Under {
    /// À chaque image, avant de dessiner. `covered` : une question ou un menu est ouvert.
    pub fn follow(&mut self, ctx: &egui::Context, covered: bool, menu: bool) {
        let focused = ctx.memory(egui::Memory::focused);
        match (std::mem::replace(&mut self.covered, covered), covered) {
            (false, false) if self.returning => {
                self.returning = false;
                // Un geste du menu a pu placer le curseur lui-même.
                if let (None, Some(held)) = (focused, self.held) {
                    ctx.memory_mut(|it| it.request_focus(held));
                }
            }
            (false, false) => self.held = focused,
            // Un menu ouvert à la souris a retiré le focus : le rendre au champ d'avant ferait taper
            // les raccourcis dedans.
            (false, true) if menu && focused.is_none() => self.held = None,
            (true, false) => {
                self.returning = true;
                ctx.request_repaint();
            }
            (_, true) => {}
        }
    }
}

/// Un lien écrit dans un texte ou une image, pour Tab et pour un lecteur d'écran. Vrai quand on l'a
/// choisi. Il ne prend **que le focus**, jamais la souris : `around` couvre aussi ses voisins.
pub fn link(
    ui: &egui::Ui,
    id: egui::Id,
    around: egui::Rect,
    lines: impl Iterator<Item = egui::Rect>,
    name: impl Fn() -> String,
) -> bool {
    let response = ui.interact(around, id, egui::Sense::focusable_noninteractive());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Link, ui.is_enabled(), name())
    });
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.add_action(egui::accesskit::Action::Click);
    });
    if !ui.is_enabled() {
        return false;
    }
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    // Lu avant `input` : les deux prennent le même verrou.
    let focused = response.has_focus();
    if focused {
        for line in lines {
            ui.painter().rect_stroke(
                line.expand(2.0),
                0,
                egui::Stroke::new(2.0, crate::theme::accent(ui.ctx())),
                egui::StrokeKind::Outside,
            );
        }
    }
    ui.input(|input| {
        let fresh = |event: &egui::Event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    repeat: false,
                    ..
                }
            )
        };
        (focused && input.events.iter().any(fresh))
            || input.has_accesskit_action_request(response.id, egui::accesskit::Action::Click)
    })
}
