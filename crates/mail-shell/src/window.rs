//! Les fenêtres secondaires : rédaction, signature, source, paramètres, filtres.
//!
//! ## Elles s'ouvrent cachées
//!
//! eframe crée une fenêtre secondaire **visible**, à une taille calculée avant de savoir sur quel
//! écran elle tombe, et la corrige ensuite. On voyait donc une fenêtre vide, à la mauvaise taille,
//! rétrécir d'un coup. La fenêtre principale n'a pas ce défaut : eframe la crée cachée. [`show`]
//! fait de même pour les autres, et ne montre une fenêtre qu'une fois **dessinée** à sa taille.
//!
//! ## Rien ne reste caché
//!
//! Une fenêtre que le système refuse à la taille demandée — un écran plus petit qu'elle — se montre
//! quand même au bout de [`HIDDEN_AT_MOST`] images, et chaque image cachée demande la suivante.

use egui::{Vec2, ViewportBuilder, ViewportCommand, ViewportId};

/// Combien d'images une fenêtre reste cachée, au plus.
const HIDDEN_AT_MOST: u8 = 4;

/// Combien d'images suivent aussitôt son apparition. Windows jette parfois ce qui a été dessiné dans
/// une fenêtre cachée, et montre du blanc jusqu'au dessin suivant : il ne doit pas attendre.
const REDRAWN: u8 = 3;

/// Où en est une fenêtre.
#[derive(Debug, Clone, Copy, Default)]
struct Opening {
    /// La dernière image de la fenêtre principale qui l'a montrée. Un trou, et eframe a détruit la
    /// fenêtre : la suivante est neuve, donc cachée elle aussi.
    frame: u64,
    drawn: u8,
    /// Dessinée à sa taille : à montrer.
    ready: bool,
    /// Combien d'images depuis qu'on la montre, compté jusqu'à [`REDRAWN`].
    redrawn: u8,
}

/// Montre une fenêtre du système, et rend ce que `draw` rend.
///
/// `name` la désigne : la même d'une image à l'autre. À appeler à **chaque** image tant qu'elle est
/// ouverte ; ne plus l'appeler la ferme.
pub fn show<T>(
    ctx: &egui::Context,
    name: &str,
    title: impl Into<String>,
    size: impl Into<Vec2>,
    least: impl Into<Vec2>,
    mut draw: impl FnMut(&mut egui::Ui) -> T,
) -> T {
    let (size, id) = (size.into(), ViewportId::from_hash_of(name));
    let key = egui::Id::new((name, "ouverture"));
    let now = ctx.cumulative_frame_nr();
    let mut opening = ctx
        .data(|data| data.get_temp::<Opening>(key))
        .filter(|it| now.saturating_sub(it.frame) <= 1)
        .unwrap_or_default();
    let shown = opening.ready;
    if shown && opening.redrawn == 0 {
        // Elle vient d'un clic : c'est elle qu'on veut. Le système ne donne la main qu'aux fenêtres
        // créées visibles.
        ctx.send_viewport_cmd_to(id, ViewportCommand::Focus);
    }
    let builder = ViewportBuilder::default()
        .with_title(title)
        .with_inner_size(size)
        .with_min_inner_size(least.into())
        .with_visible(shown);
    let mut fits = false;
    let out = ctx.show_viewport_immediate(id, builder, |ui, class| {
        let got = ui.ctx().content_rect().size();
        // Sans fenêtres du système, elle est dans la principale : rien à attendre.
        fits = class == egui::ViewportClass::EmbeddedWindow || (got - size).abs().max_elem() <= 1.0;
        draw(ui)
    });
    opening.frame = now;
    if !shown {
        opening.drawn += 1;
        opening.ready = fits || opening.drawn >= HIDDEN_AT_MOST;
        // Cachée, elle ne reçoit rien du système : c'est à nous de demander la suite.
        ctx.request_repaint();
    } else if opening.redrawn < REDRAWN {
        opening.redrawn += 1;
        ctx.request_repaint();
    }
    ctx.data_mut(|data| data.insert_temp(key, opening));
    out
}

/// Ramène devant une fenêtre déjà ouverte.
pub fn raise(ctx: &egui::Context, name: &str) {
    ctx.send_viewport_cmd_to(ViewportId::from_hash_of(name), ViewportCommand::Focus);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    /// Un système de fenêtres qui retient ce qu'on lui demande.
    struct Desk {
        ctx: egui::Context,
        /// La taille que la fenêtre obtient.
        given: Rc<Cell<Vec2>>,
        /// À chaque image : visible, et si on a demandé la main.
        seen: Rc<RefCell<Vec<(bool, bool)>>>,
        /// Fermée par sa croix à la prochaine image.
        closing: Rc<Cell<bool>>,
    }

    const SIZE: Vec2 = Vec2::new(720.0, 620.0);

    impl Desk {
        fn new() -> Self {
            let ctx = egui::Context::default();
            ctx.set_embed_viewports(false);
            let given = Rc::new(Cell::new(SIZE));
            let seen = Rc::new(RefCell::new(Vec::new()));
            let closing = Rc::new(Cell::new(false));
            let (size, record, close) = (given.clone(), seen.clone(), closing.clone());
            egui::Context::set_immediate_viewport_renderer(move |ctx, mut asked| {
                let mut info = egui::ViewportInfo::default();
                if close.take() {
                    info.events.push(egui::ViewportEvent::Close);
                }
                let input = egui::RawInput {
                    viewport_id: asked.ids.this,
                    viewports: [(asked.ids.this, info)].into_iter().collect(),
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size.get())),
                    ..egui::RawInput::default()
                };
                let output = ctx.run_ui(input, |ui| (asked.viewport_ui_cb)(ui));
                let visible = asked.builder.visible.unwrap_or(true);
                record.borrow_mut().push((visible, false));
                output.drop_without_applying_deltas();
            });
            Self {
                ctx,
                given,
                seen,
                closing,
            }
        }

        /// Une image de la fenêtre principale. Rend si une autre est demandée aussitôt, et si la
        /// fenêtre a vu sa croix cliquée.
        fn frame(&self, open: bool) -> (bool, bool) {
            let mut closed = false;
            let output = self.ctx.run_ui(egui::RawInput::default(), |ui| {
                if open {
                    closed |= show(ui.ctx(), "essai", "Essai", SIZE, [100.0, 100.0], |ui| {
                        ui.input(|it| it.viewport().close_requested())
                    });
                }
            });
            // egui rend les commandes de toutes les fenêtres avec l'image de la principale.
            let asked = output
                .viewport_output
                .get(&ViewportId::from_hash_of("essai"));
            if asked.is_some_and(|it| it.commands.contains(&ViewportCommand::Focus))
                && let Some(last) = self.seen.borrow_mut().last_mut()
            {
                last.1 = true;
            }
            let delay = output.viewport_output[&ViewportId::ROOT].repaint_delay;
            output.drop_without_applying_deltas();
            (delay.is_zero(), closed)
        }

        fn take(&self) -> Vec<(bool, bool)> {
            self.seen.take()
        }
    }

    #[test]
    fn a_window_is_drawn_before_it_is_shown_and_takes_the_focus_once() {
        let desk = Desk::new();
        assert!(desk.frame(true).0, "cachée, et personne ne la montrera");
        for _ in 0..REDRAWN {
            assert!(desk.frame(true).0, "montrée, et pas redessinée aussitôt");
        }
        // Puis plus rien : une fenêtre ouverte ne fait pas tourner l'application. egui garde une
        // image d'avance après chaque demande.
        desk.frame(true);
        assert!(!desk.frame(true).0, "l'application tourne en boucle");
        let seen = desk.take();
        assert_eq!(seen[..2], [(false, false), (true, true)]);
        assert!(seen[2..].iter().all(|it| *it == (true, false)));
    }

    #[test]
    fn a_window_waits_for_its_size_but_not_for_ever() {
        let desk = Desk::new();
        // Deux images trop grande, puis à sa taille.
        desk.given.set(SIZE * 1.5);
        desk.frame(true);
        desk.frame(true);
        desk.given.set(SIZE);
        desk.frame(true);
        desk.frame(true);
        let visible = |seen: Vec<(bool, bool)>| seen.iter().map(|it| it.0).collect::<Vec<_>>();
        assert_eq!(visible(desk.take()), [false, false, false, true]);

        // Un écran trop petit : elle n'aura jamais sa taille, et se montre quand même.
        let desk = Desk::new();
        desk.given.set(SIZE * 0.5);
        for _ in 0..HIDDEN_AT_MOST {
            assert!(desk.frame(true).0, "l'attente s'est arrêtée");
        }
        desk.frame(true);
        let seen = visible(desk.take());
        assert_eq!(
            seen.iter().filter(|it| !**it).count(),
            usize::from(HIDDEN_AT_MOST)
        );
        assert_eq!(seen.last(), Some(&true));
    }

    #[test]
    fn a_window_opened_again_hides_again_and_one_closed_while_hidden_leaves_nothing() {
        let desk = Desk::new();
        desk.frame(true);
        desk.frame(true);
        desk.frame(false);
        desk.frame(true);
        desk.frame(true);
        let once = [(false, false), (true, true)];
        assert_eq!(desk.take(), [once, once].concat());
        // Fermée avant d'avoir été montrée, puis rouverte.
        desk.frame(false);
        desk.closing.set(true);
        assert!(desk.frame(true).1, "la croix est perdue");
        desk.frame(false);
        desk.frame(true);
        desk.frame(true);
        assert_eq!(desk.take(), [&[(false, false)][..], &once].concat());
    }

    /// Redimensionnée par l'utilisateur, elle n'est plus à la taille demandée : elle reste là.
    #[test]
    fn a_shown_window_never_hides_again() {
        let desk = Desk::new();
        desk.frame(true);
        desk.given.set(SIZE * 2.0);
        for _ in 0..10 {
            desk.frame(true);
        }
        assert!(desk.take()[1..].iter().all(|it| it.0));
    }
}
