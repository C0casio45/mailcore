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
