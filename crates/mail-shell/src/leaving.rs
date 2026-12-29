//! Fermer une fenêtre où quelque chose est tapé : la question, avant de le perdre.
//!
//! La rédaction n'en a pas besoin, elle range un brouillon. Un filtre, une signature ou un compte
//! à moitié saisis, eux, disparaissaient au clic sur la croix.

/// La question d'une fenêtre, posée ou non.
#[derive(Debug, Default)]
pub struct Leaving {
    asked: bool,
}

impl Leaving {
    /// Rend vrai si la fenêtre doit se fermer.
    ///
    /// `closing` : la croix vient d'être cliquée. `unsaved` : la saisie diffère de ce qui est rangé.
    pub fn settle(&mut self, ui: &mut egui::Ui, closing: bool, unsaved: bool) -> bool {
        if !unsaved {
            self.asked = false;
            return closing;
        }
        self.asked |= closing;
        if !self.asked {
            return false;
        }
        let mut leave = false;
        ui.colored_label(
            crate::theme::warn(ui.ctx()),
            "Ce que vous avez saisi n'est pas enregistré. L'abandonner ?",
        );
        ui.horizontal(|ui| {
            leave = crate::settle::button(ui, "abandonner", "Abandonner");
            if ui.button("Continuer la saisie").clicked() {
                self.asked = false;
            }
        });
        ui.separator();
        leave
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settle::tests::{Screen, click_through, settled};

    /// Clique la croix, puis ces boutons. Rend : fermée, et la question est-elle à l'écran.
    fn after(unsaved: bool, path: &[&str]) -> (bool, bool) {
        let mut leaving = Leaving::default();
        let mut screen = Screen::new();
        let mut closed = false;
        screen.frame(0.1, Vec::new(), |ui| {
            closed = leaving.settle(ui, true, unsaved);
        });
        let mut draw = |ui: &mut egui::Ui| closed |= leaving.settle(ui, false, unsaved);
        click_through(&mut screen, path, &mut draw);
        let texts = settled(&mut screen, &mut draw);
        (closed, texts.iter().any(|it| it.0 == "Abandonner"))
    }

    #[test]
    fn the_cross_asks_only_when_something_would_be_lost() {
        assert_eq!(after(false, &[]), (true, false));
        assert_eq!(after(true, &[]), (false, true));
        assert!(after(true, &["Abandonner"]).0);
        assert_eq!(after(true, &["Continuer la saisie"]), (false, false));
    }

    #[test]
    fn nobody_is_asked_without_the_cross_nor_after_a_save() {
        let mut leaving = Leaving::default();
        let mut screen = Screen::new();
        let mut frame = |closing, unsaved| {
            let mut closed = false;
            let texts = screen.frame(0.1, Vec::new(), |ui| {
                closed = leaving.settle(ui, closing, unsaved);
            });
            (closed, !texts.is_empty())
        };
        assert_eq!(frame(false, true), (false, false));
        assert_eq!(frame(true, true), (false, true));
        // Enregistré pendant la question : elle s'en va, et la fenêtre reste.
        assert_eq!(frame(false, false), (false, false));
        assert_eq!(frame(false, true), (false, false));
    }

    #[test]
    fn the_question_answers_the_mouse() {
        crate::feedback::check("abandonner ?", &[], || {
            let mut leaving = Leaving { asked: true };
            move |ui: &mut egui::Ui| {
                leaving.settle(ui, false, true);
            }
        });
    }
}
