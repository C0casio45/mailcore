//! Un bouton qui n'agit qu'une fois **vu**.
//!
//! Le second clic d'un double-clic tombe où l'on veut : un message qui n'est qu'un grand lien
//! faisait valider sa confirmation avant qu'elle soit lue. Tout bouton qui accepte un risque
//! passe donc par ici, à la souris comme au clavier.

use std::fmt::Debug;
use std::hash::Hash;

/// Le temps laissé à la lecture, en secondes : le double de l'écart d'un double-clic.
pub const DELAY: f64 = 0.5;

/// Ce qu'on sait d'un bouton, d'une image à l'autre.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// La dernière image où il a été dessiné. Une seule sans lui, et tout recommence.
    last: u64,
    /// Depuis quand il est à l'écran. Compté depuis l'image **suivante** : la première n'est
    /// affichée qu'à sa fin, et elle peut avoir duré.
    since: Option<f64>,
}

/// Dessine le bouton, et rend vrai s'il a été choisi après [`DELAY`] à l'écran.
///
/// `key` distingue une question d'une autre : la même place peut en poser deux à la suite.
pub fn button(ui: &mut egui::Ui, key: impl Hash + Debug, label: &str) -> bool {
    press(ui, key, egui::Button::new(label))
}

/// [`button`], sous la forme qu'on veut.
pub fn press(ui: &mut egui::Ui, key: impl Hash + Debug, button: impl egui::Widget) -> bool {
    let id = egui::Id::new(("a-lire", key));
    let ctx = ui.ctx().clone();
    let (now, frame) = (ctx.input(|input| input.time), ctx.cumulative_frame_nr());
    let before = ctx
        .data(|data| data.get_temp::<Seen>(id))
        .filter(|it| it.last + 1 >= frame);
    let left = before
        .and_then(|it| it.since)
        .map_or(DELAY, |since| DELAY - (now - since));
    // egui juge un clic sur ce que montrait l'image **précédente** : celui qui attendait derrière une
    // image lente trouve encore le bouton inactif.
    let response = ui.add_enabled(left <= 0.0, button);

    // Hors de la partie visible, ou dans une passe de mesure, personne ne l'a vu.
    if ui.is_rect_visible(response.rect) {
        let seen = Seen {
            last: frame,
            since: before.and_then(|it| it.since.or((it.last < frame).then_some(now))),
        };
        ctx.data_mut(|data| data.insert_temp(id, seen));
        if left > 0.0 {
            // Rien d'autre ne redessinerait la fenêtre pour l'activer.
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(left.min(DELAY)));
        }
    }
    response.clicked() && (response.clicked_by(egui::PointerButton::Primary) || !held_down(&ctx))
}

/// Vrai si la touche qui valide est tenue depuis plus tôt : elle répète, elle ne répond pas.
fn held_down(ctx: &egui::Context) -> bool {
    ctx.input(|input| {
        input.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Enter | egui::Key::Space,
                    pressed: true,
                    repeat: true,
                    ..
                }
            )
        })
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub mod tests {
    use super::*;

    /// Un écran qu'on dessine à l'heure qu'on veut.
    pub struct Screen {
        pub ctx: egui::Context,
        pub time: f64,
    }

    impl Screen {
        pub fn new() -> Self {
            Self {
                ctx: egui::Context::default(),
                time: 10.0,
            }
        }

        /// Une image, `after` secondes après la précédente. Rend les textes dessinés, et où.
        pub fn frame(
            &mut self,
            after: f64,
            events: Vec<egui::Event>,
            mut draw: impl FnMut(&mut egui::Ui),
        ) -> Vec<(String, egui::Pos2)> {
            self.time += after;
            let input = egui::RawInput {
                time: Some(self.time),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            let output = self.ctx.run_ui(input, |ui| draw(ui));
            let texts = texts_of(&output);
            output.drop_without_applying_deltas();
            texts
        }
    }

    /// Laisse l'écran se poser — un menu s'ouvre sur deux images, une section se déplie en un
    /// dixième de seconde —, puis rend ce qu'il montre. Deux éléments au même identifiant se
    /// voleraient leurs clics : egui l'écrit à l'écran, et c'est un échec.
    pub fn settled(
        screen: &mut Screen,
        mut draw: impl FnMut(&mut egui::Ui),
    ) -> Vec<(String, egui::Pos2)> {
        let mut texts = Vec::new();
        for _ in 0..4 {
            texts = screen.frame(0.3, Vec::new(), &mut draw);
        }
        let clash = texts.iter().find(|it| it.0.contains(" use of "));
        assert!(clash.is_none(), "identifiant en double : {clash:?}");
        texts
    }

    /// Clique, un par un, sur ces libellés tels que l'écran les montre.
    pub fn click_through(screen: &mut Screen, path: &[&str], mut draw: impl FnMut(&mut egui::Ui)) {
        for label in path {
            let at = place(&settled(screen, &mut draw), label);
            screen.frame(0.016, click(at), &mut draw);
        }
    }

    /// Les textes d'une image, et où.
    pub fn texts_of(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        let mut texts = Vec::new();
        for shape in &output.shapes {
            gather(&shape.shape, &mut texts);
        }
        texts
    }

    fn gather(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(it) => {
                out.push((it.galley.text().to_owned(), it.pos + it.galley.size() / 2.0))
            }
            egui::Shape::Vec(all) => all.iter().for_each(|it| gather(it, out)),
            _ => {}
        }
    }

    pub fn place(texts: &[(String, egui::Pos2)], label: &str) -> egui::Pos2 {
        texts
            .iter()
            .find(|it| it.0 == label)
            .unwrap_or_else(|| panic!("« {label} » n'est pas à l'écran"))
            .1
    }

    pub fn mouse(pos: egui::Pos2, pressed: bool) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    pub fn click(pos: egui::Pos2) -> Vec<egui::Event> {
        [mouse(pos, true), mouse(pos, false)].concat()
    }

    pub fn key(key: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Une image du bouton seul : a-t-il répondu, et où est-il.
    fn alone(screen: &mut Screen, after: f64, events: Vec<egui::Event>) -> (bool, egui::Pos2) {
        let mut answered = false;
        let texts = screen.frame(after, events, |ui| answered |= button(ui, 1, "Ouvrir"));
        (answered, place(&texts, "Ouvrir"))
    }

    #[test]
    fn the_second_click_of_a_double_click_is_not_an_answer() {
        let mut screen = Screen::new();
        let at = alone(&mut screen, 0.0, Vec::new()).1;
        alone(&mut screen, 0.016, Vec::new());
        for _ in 0..9 {
            assert!(!alone(&mut screen, 0.048, click(at)).0);
        }
        // Le contrôle : vu assez longtemps, le même clic répond.
        alone(&mut screen, 0.2, Vec::new());
        alone(&mut screen, 0.016, Vec::new());
        assert!(alone(&mut screen, 0.016, click(at)).0);
    }

    /// La fenêtre se fige juste après la question : les clics attendus ne l'ont pas vue active.
    #[test]
    fn a_click_queued_behind_a_slow_frame_is_not_an_answer() {
        let mut screen = Screen::new();
        let at = alone(&mut screen, 0.0, Vec::new()).1;
        // La première image a duré : le délai ne court que depuis son affichage.
        assert!(!alone(&mut screen, 3.0, click(at)).0);
        assert!(!alone(&mut screen, 0.1, click(at)).0);
        // La troisième aussi.
        assert!(!alone(&mut screen, 3.0, click(at)).0);
        assert!(alone(&mut screen, 0.016, click(at)).0);
    }

    /// Un appui commencé trop tôt ne répond pas en se relâchant plus tard.
    #[test]
    fn a_press_from_before_does_not_answer_by_its_release() {
        let mut screen = Screen::new();
        let at = alone(&mut screen, 0.0, Vec::new()).1;
        alone(&mut screen, 0.016, mouse(at, true));
        alone(&mut screen, 0.6, Vec::new());
        alone(&mut screen, 0.016, Vec::new());
        assert!(!alone(&mut screen, 0.016, mouse(at, false)).0);
    }

    #[test]
    fn a_held_key_does_not_answer_and_a_new_press_does() {
        let mut screen = Screen::new();
        let enter = |pressed| vec![key(egui::Key::Enter, pressed)];
        alone(&mut screen, 0.0, enter(true));
        alone(&mut screen, 0.6, enter(true));
        alone(&mut screen, 0.6, vec![key(egui::Key::Tab, true)]);
        alone(&mut screen, 0.016, Vec::new());
        // egui marque lui-même la répétition d'une touche qu'on n'a pas relâchée.
        assert!(!alone(&mut screen, 0.016, enter(true)).0);
        alone(&mut screen, 0.016, enter(false));
        assert!(alone(&mut screen, 0.016, enter(true)).0);
    }

    #[test]
    fn a_question_asked_again_or_out_of_sight_starts_over() {
        let mut screen = Screen::new();
        let at = alone(&mut screen, 0.0, Vec::new()).1;
        for _ in 0..3 {
            alone(&mut screen, 0.6, Vec::new());
        }
        // Une image sans la question.
        screen.frame(0.016, Vec::new(), |_| {});
        assert!(!alone(&mut screen, 0.016, click(at)).0);
        assert!(!alone(&mut screen, 0.016, click(at)).0);

        // Dessinée, mais sous la partie visible.
        let mut screen = Screen::new();
        for _ in 0..3 {
            screen.frame(0.6, Vec::new(), |ui| {
                ui.set_clip_rect(egui::Rect::NOTHING);
                button(ui, 1, "Ouvrir");
            });
        }
        for _ in 0..3 {
            assert!(!alone(&mut screen, 0.016, click(at)).0);
        }
    }
}
