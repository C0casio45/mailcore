//! La mise en page d'un mail HTML dans le lecteur.
//!
//! Le texte s'affiche tout de suite ; la mise en page le remplace quand elle arrive, et ne le
//! remplace pas si elle échoue. Rien ici n'attend : les pixels viennent de `crate::studio`.
//!
//! **Un seul message à la fois.** [`Page::reset`] lâche les tuiles, les textures et les images
//! embarquées du précédent, et change de billet : une réponse en retard n'a plus où aller.

use std::time::{Duration, Instant};

use mailview::{Failure, Link};

use crate::studio::{self, Embedded, Laid, PageJob};
use crate::theme;

/// Ce que dure un redimensionnement avant qu'on demande une nouvelle mise en page.
const SETTLE: Duration = Duration::from_millis(150);

/// Ce que la première mise en page attend les images embarquées, quand le message en a.
const PATIENCE: Duration = Duration::from_millis(400);

/// La largeur au-delà de laquelle un mail ne s'étale plus : ses lignes deviendraient illisibles.
const WIDEST: f32 = 860.0;

/// La marge autour de la partie visible où les textures sont gardées, en points.
const AHEAD: f32 = 600.0;

/// Ce que le lecteur montre d'un message HTML.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Mis en page, comme l'expéditeur l'a voulu.
    #[default]
    Layout,
    /// Le texte seul, sélectionnable.
    Text,
}

/// Une géométrie de rendu. L'échelle est en millièmes : deux `f32` ne se comparent pas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    width: u32,
    milli: u32,
}

impl Shape {
    /// La géométrie d'un volet de `available` points.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn of(available: f32, pixels_per_point: f32) -> Self {
        Self {
            width: available.clamp(1.0, WIDEST).floor() as u32,
            milli: (pixels_per_point * 1000.0).round().clamp(1.0, 100_000.0) as u32,
        }
    }
}

/// Ce qu'il faut faire d'une géométrie voulue.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Rien : c'est demandé, ou ça a échoué.
    Nothing,
    /// Regarder de nouveau dans ce délai.
    Wait(Duration),
    /// Demander.
    Ask,
}

/// Quand demander. La première demande part tout de suite ; les suivantes attendent que la taille
/// ne bouge plus — un bord de fenêtre tiré produit une largeur par image, et l'enfant n'en voit
/// qu'une.
#[derive(Debug, Default)]
struct Pace {
    asked: Option<Shape>,
    changing: Option<(Shape, Instant)>,
}

impl Pace {
    fn step(&mut self, wanted: Shape, now: Instant) -> Step {
        let Some(asked) = self.asked else {
            self.asked = Some(wanted);
            return Step::Ask;
        };
        if asked == wanted {
            self.changing = None;
            return Step::Nothing;
        }
        let since = match self.changing {
            Some((shape, since)) if shape == wanted => since,
            _ => {
                self.changing = Some((wanted, now));
                now
            }
        };
        let rest = SETTLE.saturating_sub(now.saturating_duration_since(since));
        if rest.is_zero() {
            self.asked = Some(wanted);
            self.changing = None;
            Step::Ask
        } else {
            Step::Wait(rest)
        }
    }
}

/// Une mise en page affichée : ses tuiles, et les textures de celles qu'on voit.
struct Sheet {
    laid: Laid,
    textures: Vec<Option<egui::TextureHandle>>,
    /// Le nom de chaque lien, trouvé au premier dessin.
    names: Option<Vec<String>>,
}

/// La mise en page du message ouvert, ou de la pièce en aperçu.
pub struct Page {
    /// Ce qu'on met en page. Ne change que les mots, et la place dans la file.
    of: studio::Sheet,
    pub mode: Mode,
    /// Avance à chaque message **et** à chaque demande : seule la dernière réponse compte.
    ticket: u64,
    pace: Pace,
    sheet: Option<Sheet>,
    failure: Option<Failure>,
    /// Les images embarquées, une fois lues.
    embedded: Vec<Embedded>,
    /// Jusqu'à quand la première demande les attend.
    hold: Option<Instant>,
    waiting: bool,
}

/// Ce que l'utilisateur a fait sur la feuille.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clicked {
    pub url: String,
}

impl Default for Page {
    fn default() -> Self {
        Self::of(studio::Sheet::Message)
    }
}

impl Page {
    pub fn of(of: studio::Sheet) -> Self {
        Self {
            of,
            mode: Mode::Layout,
            ticket: 0,
            pace: Pace::default(),
            sheet: None,
            failure: None,
            embedded: Vec::new(),
            hold: None,
            waiting: false,
        }
    }

    /// Un autre message, ou plus aucun. `expects_images` : des images embarquées vont arriver.
    pub fn reset(&mut self, expects_images: bool) {
        *self = Self {
            ticket: self.ticket + 1,
            hold: expects_images.then(|| Instant::now() + PATIENCE),
            ..Self::of(self.of)
        };
    }

    /// Les images embarquées du message sont là, ou il n'y en aura pas.
    pub fn embed(&mut self, images: Vec<Embedded>) {
        self.hold = None;
        if !images.is_empty() {
            self.embedded = images;
            // Déjà demandée sans elles : à refaire.
            self.pace = Pace::default();
        }
    }

    /// Une réponse du fil de rendu. Celle d'une demande dépassée est jetée.
    pub fn arrived(&mut self, ticket: u64, laid: Result<Laid, Failure>) {
        if ticket != self.ticket {
            return;
        }
        self.waiting = false;
        match laid {
            Ok(laid) => {
                let textures = laid.tiles.iter().map(|_| None).collect();
                self.sheet = Some(Sheet {
                    laid,
                    textures,
                    names: None,
                });
                self.failure = None;
            }
            // Une feuille déjà affichée reste : elle est juste à une autre largeur.
            Err(_) if self.sheet.is_some() => {}
            Err(failure) => self.failure = Some(failure),
        }
    }

    /// Vrai si plus rien n'est attendu.
    pub fn settled(&self) -> bool {
        self.failure.is_some() || (self.sheet.is_some() && !self.waiting)
    }

    /// Vrai si la feuille se dessine à la place du texte.
    pub fn is_shown(&self) -> bool {
        self.mode == Mode::Layout && self.sheet.is_some()
    }

    /// La phrase à montrer quand la mise en page n'est pas venue, et sa raison.
    pub fn trouble(&self) -> Option<Failure> {
        self.failure.filter(|_| self.mode == Mode::Layout)
    }

    /// Vrai si la mise en page affichée a perdu le bas du message.
    pub fn is_truncated(&self) -> bool {
        self.is_shown() && self.sheet.as_ref().is_some_and(|it| it.laid.truncated)
    }

    /// Décide s'il faut une nouvelle mise en page pour ce volet, et la rend à demander.
    ///
    /// `available` se mesure **hors** de la zone qui défile : dedans, une barre qui apparaît
    /// changerait la largeur, donc la hauteur, donc la barre.
    pub fn request(&mut self, ctx: &egui::Context, html: &str, available: f32) -> Option<PageJob> {
        if self.mode == Mode::Text || self.failure.is_some() || html.trim().is_empty() {
            return None;
        }
        let now = Instant::now();
        if let Some(rest) = self
            .hold
            .map(|until| until.saturating_duration_since(now))
            .filter(|rest| !rest.is_zero())
        {
            ctx.request_repaint_after(rest);
            return None;
        }
        self.hold = None;
        let pixels_per_point = ctx.pixels_per_point();
        let shape = Shape::of(available, pixels_per_point);
        match self.pace.step(shape, now) {
            Step::Nothing => None,
            Step::Wait(rest) => {
                ctx.request_repaint_after(rest);
                None
            }
            Step::Ask => {
                self.ticket += 1;
                self.waiting = true;
                Some(PageJob {
                    sheet: self.of,
                    ticket: self.ticket,
                    html: html.to_owned(),
                    parts: self.embedded.clone(),
                    width: shape.width,
                    pixels_per_point,
                    side: ctx.input(|input| input.max_texture_side),
                })
            }
        }
    }

    /// Dessine la feuille. Rend le lien cliqué, ou choisi au clavier.
    ///
    /// `names` nomme ses liens ; appelé une fois par feuille.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        names: impl FnOnce(&[Link]) -> Vec<String>,
    ) -> Option<String> {
        let sheet = self.sheet.as_mut()?;
        if sheet.names.is_none() {
            sheet.names = Some(names(&sheet.laid.links));
        }
        let (label, wide) = match self.of {
            studio::Sheet::Message => (
                "Mise en page du message. M affiche le texte.",
                "Message plus large que le volet : Maj + molette pour le faire défiler.",
            ),
            studio::Sheet::Piece => (
                "Mise en page de la pièce jointe. M affiche la source.",
                "Page plus large que le volet : Maj + molette pour la faire défiler.",
            ),
        };
        let available = ui.available_width();
        let size = sheet.size();
        if size.x <= available + 1.0 {
            return sheet.draw(ui, label).map(|it| it.url);
        }
        // La fenêtre se rétrécit, et la nouvelle mise en page n'est pas arrivée ; ou le message ne
        // peut pas être réduit. Dans les deux cas la feuille défile, pas le lecteur.
        if !self.waiting && self.pace.changing.is_none() {
            ui.weak(wide);
            ui.add_space(4.0);
        }
        egui::ScrollArea::horizontal()
            .id_salt("feuille")
            .show(ui, |ui| sheet.draw(ui, label))
            .inner
            .map(|it| it.url)
    }
}

impl Sheet {
    #[allow(clippy::cast_precision_loss)]
    fn size(&self) -> egui::Vec2 {
        egui::vec2(self.laid.width as f32, self.laid.height as f32) / self.laid.density
    }

    #[allow(clippy::cast_precision_loss)]
    fn draw(&mut self, ui: &mut egui::Ui, label: &str) -> Option<Clicked> {
        use egui::emath::GuiRounding as _;

        let (rect, response) = ui.allocate_exact_size(self.size(), egui::Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Image, true, label));
        // Sur un pixel de l'écran : un demi-pixel de décalage rend tout le texte flou.
        let origin = rect.min.round_to_pixels(ui.pixels_per_point());
        let place = |x: u32, y: u32, size: egui::Vec2| {
            egui::Rect::from_min_size(
                origin + egui::vec2(x as f32, y as f32) / self.laid.density,
                size / self.laid.density,
            )
        };
        let clip = ui.clip_rect();
        for (tile, texture) in self.laid.tiles.iter().zip(&mut self.textures) {
            let at = place(tile.x, tile.y, tile.image.source_size);
            // Loin de l'écran, la texture est rendue : un message de cent écrans n'en occupe pas
            // cent dans la carte graphique.
            if !at.intersects(clip.expand(AHEAD)) {
                *texture = None;
                continue;
            }
            if at.intersects(clip) {
                let texture = texture.get_or_insert_with(|| {
                    ui.ctx().load_texture(
                        "feuille",
                        std::sync::Arc::clone(&tile.image),
                        egui::TextureOptions::LINEAR,
                    )
                });
                ui.painter().image(
                    texture.id(),
                    at,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        }
        ui.painter().rect_stroke(
            rect,
            0,
            ui.visuals().widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Outside,
        );

        if let Some(url) = self.keyboard_links(ui, response.id, origin) {
            return Some(Clicked { url });
        }
        let pointer = response.hover_pos()?;
        let at = (pointer - origin) * self.laid.density;
        let link = link_at(&self.laid.links, at.x, at.y)?;
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        if response.is_pointer_button_down_on() {
            let veil = theme::accent(ui.ctx()).gamma_multiply(0.2);
            for it in &link.rects {
                let line = place(it.x, it.y, egui::vec2(it.width as f32, it.height as f32));
                ui.painter().rect_filled(line, 0, veil);
            }
        }
        let clicked = response.clicked();
        crate::links::hover(response, &link.url);
        clicked.then(|| Clicked {
            url: link.url.clone(),
        })
    }
}

impl Sheet {
    /// Les liens, pour Tab et pour un lecteur d'écran. Rend celui qu'on a choisi.
    ///
    /// Ils ne prennent **que le focus**, jamais la souris : le rectangle qui entoure un lien de deux
    /// lignes couvre aussi ses voisins, et c'est [`link_at`] qui sait lequel est sous le pointeur.
    #[allow(clippy::cast_precision_loss)]
    fn keyboard_links(&self, ui: &egui::Ui, sheet: egui::Id, origin: egui::Pos2) -> Option<String> {
        let mut chosen = None;
        let names = self.names.as_deref().unwrap_or_default();
        for (rank, link) in self.laid.links.iter().enumerate() {
            let lines = link.rects.iter().map(|it| {
                egui::Rect::from_min_size(
                    origin + egui::vec2(it.x as f32, it.y as f32) / self.laid.density,
                    egui::vec2(it.width as f32, it.height as f32) / self.laid.density,
                )
            });
            let Some(around) = lines.clone().reduce(egui::Rect::union) else {
                continue;
            };
            let response = ui.interact(
                around,
                sheet.with(("lien", rank)),
                egui::Sense::focusable_noninteractive(),
            );
            response.widget_info(|| {
                let name = names.get(rank).map_or("Lien", String::as_str);
                egui::WidgetInfo::labeled(egui::WidgetType::Link, ui.is_enabled(), name)
            });
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.add_action(egui::accesskit::Action::Click);
            });
            if !ui.is_enabled() {
                continue;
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
                        egui::Stroke::new(2.0, theme::accent(ui.ctx())),
                        egui::StrokeKind::Outside,
                    );
                }
            }
            let asked = ui.input(|input| {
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
                    || input
                        .has_accesskit_action_request(response.id, egui::accesskit::Action::Click)
            });
            if asked {
                chosen = Some(link.url.clone());
            }
        }
        chosen
    }
}

/// Le lien sous un point de l'image. Le **dernier** gagne : il est peint par-dessus.
#[allow(clippy::cast_precision_loss)]
fn link_at(links: &[Link], x: f32, y: f32) -> Option<&Link> {
    links.iter().rev().find(|link| {
        link.rects.iter().any(|it| {
            x >= it.x as f32
                && x < (it.x + it.width) as f32
                && y >= it.y as f32
                && y < (it.y + it.height) as f32
        })
    })
}

/// Les deux choix de la bascule d'une pièce jointe : son texte est sa source.
pub const PIECE_CHOICES: [(Mode, &str); 2] =
    [(Mode::Layout, "Mise en page"), (Mode::Text, "Source")];

impl Mode {
    pub const fn other(self) -> Self {
        match self {
            Self::Layout => Self::Text,
            Self::Text => Self::Layout,
        }
    }
}

/// La bascule entre deux choix, avec sa touche.
pub fn switch(ui: &mut egui::Ui, mode: &mut Mode, choices: [(Mode, &str); 2], key: &str) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let mut choices = choices;
        // Posée par la droite, la première dessinée est la dernière lue.
        if ui.layout().prefer_right_to_left() {
            choices.reverse();
        }
        for (value, label) in choices {
            let button = theme::marked(ui, egui::Button::new(label), *mode == value);
            if ui
                .add(button)
                .on_hover_text(format!("Changer : {key}"))
                .clicked()
            {
                *mode = value;
            }
        }
    });
}

/// La phrase d'une mise en page qui n'est pas venue.
pub fn trouble(ui: &mut egui::Ui, failure: Failure) {
    ui.colored_label(
        theme::warn(ui.ctx()),
        "Mise en page impossible pour ce message. Texte affiché.",
    )
    .on_hover_text(failure.to_string());
    ui.add_space(4.0);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::studio::Tile;

    fn a_page(height: u32) -> Laid {
        Laid {
            width: 100,
            height,
            density: 1.0,
            tiles: (0..height.div_ceil(100))
                .map(|rank| Tile {
                    x: 0,
                    y: rank * 100,
                    image: std::sync::Arc::new(egui::ColorImage::filled(
                        [100, 100],
                        egui::Color32::WHITE,
                    )),
                })
                .collect(),
            links: Vec::new(),
            truncated: false,
        }
    }

    /// Une feuille à deux liens, dont un sur deux lignes.
    fn a_page_with_links() -> Page {
        let line = |x, y| mailview::Rect {
            x,
            y,
            width: 30,
            height: 10,
        };
        let mut laid = a_page(100);
        laid.links = vec![
            Link {
                url: "https://a.example/".to_owned(),
                rects: vec![line(10, 10), line(10, 30)],
            },
            Link {
                url: "https://b.example/".to_owned(),
                rects: vec![line(60, 10)],
            },
        ];
        let mut page = Page::default();
        page.arrived(page.ticket, Ok(laid));
        page
    }

    /// Un lien d'une page mise en forme : la main, et un voile quand on le presse.
    #[test]
    fn a_link_of_the_page_answers_the_mouse() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let mut page = a_page_with_links();
            let draw = move |ui: &mut egui::Ui| {
                page.show(ui, |links| links.iter().map(|it| it.url.clone()).collect());
            };
            let mut probe = crate::feedback::Probe::new(theme, egui::vec2(300.0, 300.0), draw);
            assert_eq!(probe.link_answers(egui::pos2(20.0, 15.0)), (true, true));
            assert_eq!(probe.link_answers(egui::pos2(20.0, 80.0)), (false, false));
        }
    }

    #[test]
    fn a_link_is_reached_and_chosen_without_the_mouse() {
        use crate::settle::tests::{Screen, key};
        let mut page = a_page_with_links();
        let screen = Screen::new();
        screen.ctx.enable_accesskit();
        let mut step = |events| {
            let mut followed = None;
            let mut rings = 0;
            let input = egui::RawInput {
                events,
                ..egui::RawInput::default()
            };
            let output = screen.ctx.run_ui(input, |ui| {
                followed = page.show(ui, |links| {
                    links.iter().map(|it| format!("vers {}", it.url)).collect()
                });
            });
            let accent = theme::accent(&screen.ctx);
            for shape in &output.shapes {
                if let egui::Shape::Rect(it) = &shape.shape
                    && it.stroke.color == accent
                {
                    rings += 1;
                }
            }
            let nodes: Vec<(egui::accesskit::NodeId, String)> = output
                .platform_output
                .accesskit_update
                .iter()
                .flat_map(|it| &it.nodes)
                .filter(|it| it.1.role() == egui::accesskit::Role::Link)
                .filter_map(|it| Some((it.0, it.1.label()?.to_owned())))
                .collect();
            output.drop_without_applying_deltas();
            (followed, rings, nodes)
        };
        let tab = || vec![key(egui::Key::Tab, true), key(egui::Key::Tab, false)];
        let enter = |down| vec![key(egui::Key::Enter, down)];

        let (_, rings, nodes) = step(Vec::new());
        assert_eq!(rings, 0);
        let names: Vec<&str> = nodes.iter().map(|it| it.1.as_str()).collect();
        assert_eq!(
            names,
            ["vers https://a.example/", "vers https://b.example/"]
        );
        // Sans focus, Entrée n'ouvre rien.
        assert_eq!(step(enter(true)).0, None);
        step(enter(false));

        // La feuille prend le focus d'abord : elle est cliquable.
        let mut found = Vec::new();
        for _ in 0..4 {
            step(tab());
            let rings = step(Vec::new()).1;
            let url = step(enter(true)).0;
            // Tenue, la touche répète ; elle ne redemande pas.
            assert_eq!(step(enter(true)).0, None);
            step(enter(false));
            found.extend(url.map(|it| (it, rings)));
        }
        // L'anneau suit chaque ligne du lien.
        assert_eq!(
            found[..2],
            [
                ("https://a.example/".to_owned(), 2),
                ("https://b.example/".to_owned(), 1)
            ]
        );

        // Et un lecteur d'écran choisit par le nœud.
        let request = egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Click,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: nodes[1].0,
            data: None,
        };
        let followed = step(vec![egui::Event::AccessKitActionRequest(request)]).0;
        assert_eq!(followed.as_deref(), Some("https://b.example/"));
    }

    #[test]
    fn a_window_being_resized_asks_for_one_page() {
        let mut pace = Pace::default();
        let start = Instant::now();
        assert_eq!(pace.step(Shape::of(500.0, 1.0), start), Step::Ask);
        let mut asked = 0;
        for frame in 1..=60_u16 {
            let now = start + Duration::from_millis(16) * u32::from(frame);
            if pace.step(Shape::of(500.0 + f32::from(frame), 1.0), now) == Step::Ask {
                asked += 1;
            }
        }
        assert_eq!(asked, 0, "l'enfant est inondé");
        // La souris s'arrête : une demande, puis plus rien.
        let still = start + Duration::from_millis(16 * 60);
        let last = Shape::of(560.0, 1.0);
        assert!(matches!(pace.step(last, still), Step::Wait(_)));
        assert_eq!(pace.step(last, still + SETTLE), Step::Ask);
        assert_eq!(pace.step(last, still + SETTLE * 2), Step::Nothing);
    }

    #[test]
    fn coming_back_to_the_same_size_asks_for_nothing() {
        let mut pace = Pace::default();
        let start = Instant::now();
        let first = Shape::of(500.0, 1.0);
        assert_eq!(pace.step(first, start), Step::Ask);
        assert!(matches!(
            pace.step(Shape::of(400.0, 1.0), start),
            Step::Wait(_)
        ));
        assert_eq!(pace.step(first, start + SETTLE * 3), Step::Nothing);
        // L'aller-retour a remis le délai à zéro.
        assert!(matches!(
            pace.step(Shape::of(400.0, 1.0), start + SETTLE * 4),
            Step::Wait(_)
        ));
        // L'échelle compte autant que la largeur : la fenêtre a changé d'écran.
        assert_ne!(first, Shape::of(500.0, 1.5));
        assert_eq!(Shape::of(1400.0, 1.0), Shape::of(900.0, 1.0));
    }

    #[test]
    fn an_answer_for_the_previous_message_is_dropped() {
        egui::__run_test_ui(|ui| {
            let mut page = Page::default();
            page.reset(false);
            let first = page.request(ui.ctx(), "<p>un</p>", 400.0).unwrap();
            page.reset(false);
            page.arrived(first.ticket, Ok(a_page(100)));
            assert!(!page.is_shown(), "la page d'un autre message s'affiche");
            page.arrived(first.ticket, Err(Failure::Timeout));
            assert!(page.trouble().is_none(), "l'échec d'un autre message");
            let second = page.request(ui.ctx(), "<p>deux</p>", 400.0).unwrap();
            page.arrived(second.ticket, Ok(a_page(100)));
            assert!(page.is_shown() && page.settled());
            page.reset(false);
            assert!(!page.is_shown() && page.sheet.is_none());
        });
    }

    #[test]
    fn a_failure_keeps_the_text_and_is_not_retried() {
        egui::__run_test_ui(|ui| {
            let mut page = Page::default();
            page.reset(false);
            let job = page.request(ui.ctx(), "<p>un</p>", 400.0).unwrap();
            page.arrived(job.ticket, Err(Failure::Died));
            assert!(!page.is_shown());
            assert_eq!(page.trouble(), Some(Failure::Died));
            page.pace = Pace::default();
            assert!(page.request(ui.ctx(), "<p>un</p>", 300.0).is_none());
            trouble(ui, Failure::Died);
            // En mode texte, il n'y a rien à regretter.
            page.mode = Mode::Text;
            assert!(page.trouble().is_none());
        });
    }

    #[test]
    fn a_message_without_html_is_never_laid_out() {
        egui::__run_test_ui(|ui| {
            let mut page = Page::default();
            page.reset(false);
            assert!(page.request(ui.ctx(), " \n", 400.0).is_none());
            assert!(page.request(ui.ctx(), "<p>x</p>", 400.0).is_some());
        });
    }

    #[test]
    fn embedded_images_are_waited_for_then_ask_again() {
        egui::__run_test_ui(|ui| {
            let mut page = Page::default();
            page.reset(true);
            assert!(page.request(ui.ctx(), "<p>x</p>", 400.0).is_none());
            page.embed(vec![Embedded {
                cid: "a".to_owned(),
                bytes: crate::fetching::PartBytes(std::sync::Arc::new(vec![1])),
            }]);
            assert_eq!(
                page.request(ui.ctx(), "<p>x</p>", 400.0)
                    .unwrap()
                    .parts
                    .len(),
                1
            );
            // Le message suivant n'en garde rien.
            page.reset(false);
            assert!(
                page.request(ui.ctx(), "<p>y</p>", 400.0)
                    .unwrap()
                    .parts
                    .is_empty()
            );
        });
    }

    #[test]
    fn only_what_is_near_the_screen_holds_a_texture() {
        egui::__run_test_ui(|ui| {
            let mut page = Page::default();
            page.arrived(0, Ok(a_page(100_000)));
            assert_eq!(page.show(ui, |_| Vec::new()), None);
            let held = page
                .sheet
                .as_ref()
                .unwrap()
                .textures
                .iter()
                .flatten()
                .count();
            assert!(held > 0, "rien n'est dessiné");
            assert!(held < 200, "{held} textures pour un écran");
        });
    }

    #[test]
    fn a_link_is_found_where_it_is_and_nowhere_else() {
        let link = |url: &str, x: u32| Link {
            url: url.to_owned(),
            rects: vec![mailview::Rect {
                x,
                y: 10,
                width: 50,
                height: 20,
            }],
        };
        let links = [
            link("https://a.example/", 0),
            link("https://b.example/", 40),
        ];
        let hit = |x, y| link_at(&links, x, y).map(|it| it.url.as_str());
        assert_eq!(hit(5.0, 15.0), Some("https://a.example/"));
        assert_eq!(hit(45.0, 15.0), Some("https://b.example/"));
        assert_eq!(hit(5.0, 9.0), None);
        assert_eq!(hit(90.0, 15.0), None);
        assert_eq!(hit(-1.0, 15.0), None);
    }

    #[test]
    fn the_switch_moves_only_when_clicked() {
        egui::__run_test_ui(|ui| {
            for start in [Mode::Layout, Mode::Text] {
                let mut mode = start;
                switch(ui, &mut mode, PIECE_CHOICES, "M");
                assert_eq!(mode, start);
            }
        });
    }
}
