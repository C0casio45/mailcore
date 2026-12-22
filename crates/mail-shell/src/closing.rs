//! Fermer pendant qu'une pièce s'enregistre : rien ne se perd sans un mot.
//!
//! La fenêtre reste ouverte, dit ce qui se finit, et se ferme seule quand tout est écrit. Elle ne
//! bloque rien : les écritures ont leur fil (`crate::fetching`), et ceci ne fait que compter.
//!
//! Appelé depuis `App::logic` **et** depuis la fin de `App::ui`. `logic` seul tourne quand la
//! fenêtre est réduite ; `ui` seul voit le clic « Enregistrer » de l'image où l'on ferme.

use std::time::Duration;

use super::{Bench, Shell};

/// Une fermeture demandée, qui attend.
#[derive(Default)]
pub(super) struct Closing {
    waiting: bool,
    /// Ce qui n'a pas pu être enregistré depuis la demande.
    lost: Vec<String>,
    /// Tout est fini, ou l'utilisateur a choisi de partir quand même.
    decided: bool,
}

/// Combien de noms se lisent dans la question ; les suivants se comptent.
const NAMES: usize = 6;

impl Shell {
    /// Retient la fermeture tant qu'un enregistrement n'est pas fini, et ferme ensuite.
    pub(super) fn guard_closing(&mut self, ctx: &egui::Context) {
        // Ni un banc ni une capture n'enregistrent, et personne n'y répondrait.
        if self.closing.decided || self.bench != Bench::None || self.capturing {
            return;
        }
        let requested = ctx.input(|input| input.viewport().close_requested());
        if !requested && !self.closing.waiting {
            return;
        }
        // Une réponse déjà arrivée compte : fenêtre réduite, `ui` ne la lirait jamais.
        self.absorb_reading(ctx);
        if !self.closing.waiting {
            if self.parts.saving() == 0 {
                return;
            }
            self.closing.waiting = true;
            // Ce qui a échoué avant s'est déjà dit.
            self.parts.take_lost();
            // On ferme aussi depuis la barre des tâches : la question doit se voir.
            if ctx.input(|input| input.viewport().minimized == Some(true)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            }
        }
        self.closing.lost.extend(self.parts.take_lost());
        if self.parts.saving() == 0 && self.closing.lost.is_empty() {
            self.leave(ctx);
            return;
        }
        if requested {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        // Le fil des pièces réveille déjà la fenêtre ; ceci couvre un réveil perdu.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn leave(&mut self, ctx: &egui::Context) {
        self.closing.decided = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Vrai si la question est à l'écran : le clavier est à elle.
    pub(super) fn is_closing(&self) -> bool {
        self.closing.waiting
    }

    /// La question, au-dessus de tout.
    pub(super) fn closing_window(&mut self, ctx: &egui::Context) {
        if !self.closing.waiting || self.closing.decided {
            return;
        }
        let pending = self.parts.saving_names();
        let frame = egui::Frame::popup(&ctx.global_style())
            .corner_radius(0)
            .inner_margin(16);
        let shown = egui::Modal::new(egui::Id::new("fermeture"))
            .backdrop_color(egui::Color32::from_black_alpha(60))
            .frame(frame)
            .show(ctx, |ui| closing_body(ui, &pending, &self.closing.lost));
        let (stay, leave) = shown.inner;
        if leave {
            self.leave(ctx);
        } else if stay || shown.should_close() {
            self.closing = Closing::default();
        }
    }
}

/// Rend « Annuler » et « Fermer ».
fn closing_body(ui: &mut egui::Ui, pending: &[String], lost: &[String]) -> (bool, bool) {
    ui.set_width((ui.ctx().content_rect().width() - 80.0).clamp(240.0, 440.0));
    if !pending.is_empty() {
        let title = egui::RichText::new(waiting_title(pending.len()));
        ui.label(title.strong().size(17.0));
        ui.add_space(4.0);
        ui.label("La fenêtre se fermera dès que ce sera fini.");
        ui.add_space(8.0);
        ui.weak("Fermer quand même abandonne :");
        names(ui, pending);
        ui.add_space(8.0);
    }
    if !lost.is_empty() {
        ui.colored_label(crate::theme::warn(ui.ctx()), lost_title(lost.len()));
        names(ui, lost);
        ui.add_space(8.0);
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let stay = ui.button("Annuler").clicked();
        // La question peut changer sous le pointeur : elle se relit.
        let label = if pending.is_empty() {
            "Fermer"
        } else {
            "Fermer quand même"
        };
        (stay, crate::settle::button(ui, ("fermer", label), label))
    })
    .inner
}

fn waiting_title(count: usize) -> String {
    match count {
        1 => "Enregistrement d'une pièce…".to_owned(),
        many => format!("Enregistrement de {many} pièces…"),
    }
}

fn lost_title(count: usize) -> String {
    match count {
        1 => "Une pièce n'a pas été enregistrée :".to_owned(),
        many => format!("{many} pièces n'ont pas été enregistrées :"),
    }
}

fn names(ui: &mut egui::Ui, names: &[String]) {
    for name in names.iter().take(NAMES) {
        ui.add(egui::Label::new(format!("• {name}")).wrap());
    }
    if let Some(more) = names.len().checked_sub(NAMES).filter(|it| *it > 0) {
        ui.label(format!("et {more} de plus"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fetching::{Outcome, Reason};
    use crate::parts::Ask;
    use crate::settle::tests::{click, place, texts_of};

    struct Window {
        shell: Shell,
        ctx: egui::Context,
        time: f64,
    }

    /// Ce qu'une image a produit.
    struct Drawn {
        cancelled: bool,
        closed: bool,
        texts: Vec<(String, egui::Pos2)>,
    }

    impl Drawn {
        fn says(&self, text: &str) -> bool {
            self.texts.iter().any(|it| it.0.contains(text))
        }
    }

    impl Window {
        fn new(shell: Shell) -> Self {
            Self {
                shell,
                ctx: egui::Context::default(),
                time: 10.0,
            }
        }

        /// Deux pièces en route ; leur message n'est plus à l'écran.
        fn saving() -> Self {
            let mut shell = super::super::tests::reading();
            shell.parts.pretend_saving(7, &["devis.pdf", "photo.jpg"]);
            Self::new(shell)
        }

        fn frame(&mut self, close: bool, events: Vec<egui::Event>) -> Drawn {
            self.time += 0.3;
            let mut input = egui::RawInput {
                time: Some(self.time),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            if close {
                let root = input.viewports.entry(egui::ViewportId::ROOT).or_default();
                root.events.push(egui::ViewportEvent::Close);
            }
            let shell = &mut self.shell;
            let output = self.ctx.run_ui(input, |ui| {
                shell.guard_closing(ui.ctx());
                shell.closing_window(ui.ctx());
                shell.guard_closing(ui.ctx());
            });
            let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
            let drawn = Drawn {
                cancelled: commands.contains(&egui::ViewportCommand::CancelClose),
                closed: commands.contains(&egui::ViewportCommand::Close),
                texts: texts_of(&output),
            };
            output.drop_without_applying_deltas();
            drawn
        }

        fn close(&mut self) -> Drawn {
            self.frame(true, Vec::new())
        }

        fn wait(&mut self) -> Drawn {
            self.frame(false, Vec::new())
        }

        /// Cherche le bouton à l'écran, comme l'utilisateur.
        fn press(&mut self, label: &str) -> Drawn {
            for _ in 0..3 {
                self.wait();
            }
            let at = place(&self.wait().texts, label);
            self.frame(false, click(at))
        }
    }

    fn failed() -> Outcome {
        Outcome::Failed {
            reason: Reason::Refused,
            saving: true,
            message: "disque plein".to_owned(),
        }
    }

    fn done() -> Outcome {
        Outcome::Saved(crate::pieces::Saved {
            path: "x".into(),
            marked: true,
        })
    }

    #[test]
    fn closing_waits_for_the_saves_and_then_happens_alone() {
        let mut window = Window::saving();
        assert!(window.close().cancelled, "fermée quand même");
        let drawn = window.wait();
        assert!(!drawn.closed);
        for text in ["Enregistrement de 2 pièces…", "devis.pdf", "photo.jpg"] {
            assert!(drawn.says(text), "{text} : {:?}", drawn.texts);
        }
        // Une seconde croix n'y change rien.
        assert!(window.close().cancelled);

        window.shell.parts.arrived(7, 0, done());
        assert!(!window.wait().closed);
        window.shell.parts.arrived(7, 1, done());
        assert!(window.wait().closed, "reste ouverte");
        // La fermeture qu'elle a demandée passe.
        assert!(!window.close().cancelled);
    }

    /// Réduite et fermée depuis la barre des tâches : eframe n'appelle alors que `logic`, sans rien
    /// dessiner.
    #[test]
    fn a_minimised_window_waits_too_and_comes_back_to_ask() {
        let mut window = Window::saving();
        window.wait();
        let close = |window: &mut Window| {
            let mut input = egui::RawInput::default();
            let root = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            root.events.push(egui::ViewportEvent::Close);
            root.minimized = Some(true);
            let shell = &mut window.shell;
            let output = window.ctx.run_logic(&input, |ctx| shell.guard_closing(ctx));
            output
                .viewport_commands
                .get(&egui::ViewportId::ROOT)
                .cloned()
                .unwrap_or_default()
        };
        let commands = close(&mut window);
        assert!(commands.contains(&egui::ViewportCommand::CancelClose));
        assert!(commands.contains(&egui::ViewportCommand::Minimized(false)));
        // La première image mesure la question, la suivante la montre.
        window.wait();
        assert!(window.wait().says("devis.pdf"));
        // Le contrôle : sans rien en route, elle se ferme.
        let mut idle = Window::new(super::super::tests::reading());
        idle.wait();
        assert!(close(&mut idle).is_empty());
    }

    #[test]
    fn closing_with_nothing_to_save_is_immediate() {
        let drawn = Window::new(super::super::tests::reading()).close();
        assert!(!drawn.cancelled && !drawn.says("Enregistrement"));
    }

    #[test]
    fn a_save_that_fails_while_closing_keeps_the_window() {
        let mut window = Window::saving();
        window.close();
        window.shell.parts.arrived(7, 0, failed());
        window.shell.parts.arrived(7, 1, done());
        window.wait();
        let drawn = window.wait();
        assert!(!drawn.closed, "l'échec se perd avec la fenêtre");
        assert!(drawn.says("devis.pdf — disque plein"), "{:?}", drawn.texts);
        assert!(!drawn.says("photo.jpg"));
        assert!(window.press("Fermer").closed);
    }

    #[test]
    fn the_two_answers_are_obeyed() {
        let mut window = Window::saving();
        window.close();
        assert!(!window.press("Annuler").closed);
        assert!(!window.shell.is_closing() && window.shell.parts.saving() == 2);
        // Restée ouverte, elle ne se ferme pas toute seule après coup.
        window.shell.parts.arrived(7, 0, done());
        window.shell.parts.arrived(7, 1, done());
        assert!(!window.wait().closed);

        let mut window = Window::saving();
        window.close();
        assert!(window.press("Fermer quand même").closed);
        assert!(!window.close().cancelled);
    }

    /// Une pièce qui se lit pour être enregistrée compte aussi, puis la question qu'elle pose.
    #[test]
    fn a_piece_still_being_read_or_asked_about_holds_the_window() {
        let mut window = Window::new(super::super::tests::reading());
        window.shell.parts.pretend_opened(1, "releve.pdf");
        window.shell.parts.save(0);
        assert!(matches!(
            window.shell.parts.take_asks().as_slice(),
            [Ask::Fetch(_)]
        ));
        assert!(window.close().cancelled);
        // Ses octets sont ceux d'un programme : elle ne s'écrit pas sans réponse.
        let program = crate::parts::tests::a_program("releve.pdf");
        window.shell.parts.arrived(1, 0, program);
        window.wait();
        let drawn = window.wait();
        assert!(
            !drawn.closed && drawn.says("releve.pdf"),
            "{:?}",
            drawn.texts
        );
    }
}
