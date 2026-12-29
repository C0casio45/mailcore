//! Tout ce qui se clique répond à la souris. Le contrôle, sans fenêtre.
//!
//! Il ne cherche pas les boutons dans le code : il demande à egui tout ce qui attend un clic sur
//! l'écran dessiné, amène la souris dessus, presse, et compare ce qui est peint à cet endroit. Un
//! élément ajouté demain y passe donc sans qu'on y pense. Trois réponses sont attendues : la main,
//! un changement au survol, un autre à l'appui.
//!
//! Il ne dit pas si le changement se **voit** : c'est l'affaire du test des couleurs, dans `theme`.

use std::collections::HashSet;

use crate::settle::tests::{click, place, texts_of};

/// Un élément muet, et ce qui lui manque.
pub type Silent = String;

const NOWHERE: egui::Pos2 = egui::pos2(-50.0, -50.0);

pub struct Probe<D> {
    ctx: egui::Context,
    size: egui::Vec2,
    time: f64,
    draw: D,
    /// Combien d'éléments ont été vus : un contrôle qui n'en voit aucun ne prouve rien.
    pub seen: usize,
}

struct Target {
    id: egui::Id,
    rect: egui::Rect,
}

impl<D: FnMut(&mut egui::Ui)> Probe<D> {
    pub fn new(theme: egui::Theme, size: egui::Vec2, draw: D) -> Self {
        let ctx = egui::Context::default();
        crate::theme::install(&ctx);
        ctx.set_theme(theme);
        // Une infobulle n'est pas une réponse, et elle couvrirait ses voisins.
        ctx.all_styles_mut(|it| it.interaction.tooltip_delay = f32::INFINITY);
        Self {
            ctx,
            size,
            time: 10.0,
            draw,
            seen: 0,
        }
    }

    fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        self.time += 0.3;
        let input = egui::RawInput {
            time: Some(self.time),
            events,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            ..egui::RawInput::default()
        };
        self.ctx.run_ui(input, |ui| (self.draw)(ui))
    }

    /// Une image avec ces évènements, puis ce qu'il faut pour que tout se pose.
    fn settle(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        self.frame(events).drop_without_applying_deltas();
        self.frame(Vec::new()).drop_without_applying_deltas();
        self.frame(Vec::new())
    }

    pub fn click(&mut self, label: &str) {
        self.settle(Vec::new()).drop_without_applying_deltas();
        let output = self.settle(Vec::new());
        let at = place(&texts_of(&output), label);
        output.drop_without_applying_deltas();
        self.settle(click(at)).drop_without_applying_deltas();
    }

    fn targets(&self) -> Vec<Target> {
        self.ctx.viewport(|it| {
            let widgets = &it.prev_pass.widgets;
            widgets
                .layers()
                .flat_map(|(_, all)| all)
                .filter(|it| it.enabled && it.sense.senses_click())
                .filter(|it| it.interact_rect.width() > 2.0 && it.interact_rect.height() > 2.0)
                // Le fond d'un menu retient les clics, il n'en attend pas.
                .filter(|it| it.id != it.layer_id.id.with("move"))
                // Une barre qu'on tire et une fenêtre qu'on déplace ont leur propre curseur, et le
                // fond d'une question prend tout l'écran pour bloquer ce qu'il couvre.
                .filter(|it| !it.sense.senses_drag() && it.interact_rect.size() != self.size)
                .map(|it| Target {
                    id: it.id,
                    rect: it.interact_rect,
                })
                .collect()
        })
    }

    /// Ce qui est peint sur cet élément, et le curseur.
    fn look(&mut self, rect: egui::Rect, events: Vec<egui::Event>) -> (String, egui::CursorIcon) {
        let output = self.settle(events);
        let inside = rect.shrink(1.0);
        let painted: Vec<String> = output
            .shapes
            .iter()
            .filter(|it| it.clip_rect.intersects(inside))
            .filter(|it| it.shape.visual_bounding_rect().intersects(inside))
            .map(|it| format!("{:?}", seen(it.shape.clone())))
            .collect();
        let cursor = output.platform_output.cursor_icon;
        output.drop_without_applying_deltas();
        (painted.join("\n"), cursor)
    }

    /// Presse ici, puis relâche ailleurs : rien n'est cliqué, l'écran reste le même.
    fn press(&mut self, rect: egui::Rect, spot: egui::Pos2) -> String {
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let (down, _) = self.look(rect, vec![button(spot, true)]);
        self.settle(vec![
            egui::Event::PointerMoved(NOWHERE),
            button(NOWHERE, false),
            egui::Event::PointerGone,
        ])
        .drop_without_applying_deltas();
        down
    }

    /// Un lien au milieu d'un texte ou d'une image : la main, et un changement à l'appui. Au survol,
    /// c'est la main et l'adresse qui répondent.
    pub fn link_answers(&mut self, spot: egui::Pos2) -> (bool, bool) {
        self.settle(Vec::new()).drop_without_applying_deltas();
        let around = egui::Rect::from_center_size(spot, egui::vec2(8.0, 8.0));
        let (over, cursor) = self.look(around, vec![egui::Event::PointerMoved(spot)]);
        let down = self.press(around, spot);
        (cursor == egui::CursorIcon::PointingHand, over != down)
    }

    /// Survole et presse tout ce qui se clique, sans jamais cliquer.
    pub fn silent(&mut self) -> Vec<Silent> {
        self.settle(vec![egui::Event::PointerGone])
            .drop_without_applying_deltas();
        let output = self.settle(Vec::new());
        let texts = texts_of(&output);
        output.drop_without_applying_deltas();
        let mut silent = Vec::new();
        // Au repos d'abord, et ce qui n'apparaît qu'une fois la souris sur un autre ensuite.
        let mut left: Vec<(Target, Option<egui::Pos2>)> =
            self.targets().into_iter().map(|it| (it, None)).collect();
        let mut known: HashSet<egui::Id> = left.iter().map(|it| it.0.id).collect();
        while let Some((it, via)) = left.pop() {
            let away = via.map_or(egui::Event::PointerGone, egui::Event::PointerMoved);
            let (rest, _) = self.look(it.rect, vec![away]);
            // Un élément peut en porter un autre en son milieu : on cherche où il est nu.
            let spots = [0.5, 0.1, 0.9, 0.3, 0.7]
                .map(|x| egui::pos2(egui::lerp(it.rect.x_range(), x), it.rect.center().y));
            let mut found = None;
            for spot in spots {
                let (over, cursor) = self.look(it.rect, vec![egui::Event::PointerMoved(spot)]);
                let mine = self
                    .ctx
                    .viewport(|state| state.interact_widgets.hovered.contains(&it.id));
                for new in self.targets() {
                    if known.insert(new.id) {
                        left.push((new, Some(spot)));
                    }
                }
                if mine {
                    found = Some((spot, over, cursor));
                    break;
                }
            }
            // Couvert par une fenêtre ou un menu : on le verra sur l'écran sans elle.
            let Some((spot, over, cursor)) = found else {
                continue;
            };
            // Du texte à sélectionner ou à taper : son curseur dit ce qu'on peut y faire.
            if cursor == egui::CursorIcon::Text {
                continue;
            }
            self.seen += 1;
            let down = self.press(it.rect, spot);
            let name: Vec<String> = texts
                .iter()
                .filter(|(_, at)| it.rect.contains(*at))
                .map(|(text, _)| text.clone())
                .collect();
            let name = name.join(" ");
            let mut missing = Vec::new();
            if cursor == egui::CursorIcon::Default {
                missing.push("curseur");
            }
            if over == rest {
                missing.push("survol");
            }
            if down == over {
                missing.push("appui");
            }
            if !missing.is_empty() {
                silent.push(format!("« {name} » {:?} : {}", it.rect, missing.join(", ")));
            }
        }
        silent
    }
}

/// Ce qu'on voit d'une forme : la couleur de repli d'un texte n'en est pas, s'il a la sienne.
fn seen(shape: egui::Shape) -> egui::Shape {
    match shape {
        egui::Shape::Text(mut text) => {
            let own =
                |it: &egui::text::LayoutSection| it.format.color != egui::Color32::PLACEHOLDER;
            if text.galley.job.sections.iter().all(own) {
                text.fallback_color = egui::Color32::TRANSPARENT;
            }
            egui::Shape::Text(text)
        }
        egui::Shape::Vec(all) => egui::Shape::Vec(all.into_iter().map(seen).collect()),
        other => other,
    }
}

/// Contrôle un écran dans les deux thèmes. `path` : ce qu'on clique pour y arriver.
pub fn check<D: FnMut(&mut egui::Ui)>(name: &str, path: &[&str], screen: impl FnMut() -> D) {
    check_in(egui::vec2(1_280.0, 1_000.0), name, path, screen);
}

/// [`check`], dans une fenêtre de cette taille.
pub fn check_in<D: FnMut(&mut egui::Ui)>(
    size: egui::Vec2,
    name: &str,
    path: &[&str],
    mut screen: impl FnMut() -> D,
) {
    let mut found = Vec::new();
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let mut probe = Probe::new(theme, size, screen());
        for label in path {
            probe.click(label);
        }
        let silent = probe.silent();
        assert!(
            probe.seen > 0,
            "{name} : rien à cliquer, le contrôle ne voit rien"
        );
        println!(
            "MUET {name} {theme:?} : {} vus, {} muets",
            probe.seen,
            silent.len()
        );
        found.extend(
            silent
                .into_iter()
                .map(|it| format!("  {name} {theme:?} : {it}")),
        );
    }
    for it in &found {
        println!("{it}");
    }
    assert!(found.is_empty(), "\n{}", found.join("\n"));
}

/// Le contrôle voit ce qui est muet : sans ça, un vert ne prouverait rien.
#[test]
fn the_probe_sees_what_is_silent() {
    let silent = |mute: bool| {
        let draw = move |ui: &mut egui::Ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(100.0, 30.0), egui::Sense::click());
            if !mute {
                let fill = ui.style().interact(&response).weak_bg_fill;
                ui.painter().rect_filled(rect, 0.0, fill);
                let _ = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            }
        };
        let mut probe = Probe::new(egui::Theme::Light, egui::vec2(300.0, 200.0), draw);
        let found = probe.silent();
        assert_eq!(probe.seen, 1);
        found
    };
    assert!(silent(true)[0].ends_with("curseur, survol, appui"));
    assert!(silent(false).is_empty());
}

/// Ce qui n'apparaît que sous la souris est vu aussi : le point lu ou non lu d'une ligne.
#[test]
fn the_probe_sees_what_only_the_mouse_reveals() {
    let draw = |ui: &mut egui::Ui| {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(200.0, 30.0), egui::Sense::click());
        if ui.rect_contains_pointer(rect) {
            let end = egui::Rect::from_min_max(rect.center_top(), rect.max);
            let _ = ui.interact(end, response.id.with("caché"), egui::Sense::click());
        }
    };
    let mut probe = Probe::new(egui::Theme::Light, egui::vec2(300.0, 200.0), draw);
    let silent = probe.silent();
    assert_eq!((probe.seen, silent.len()), (2, 2), "{silent:?}");
}
