//! Tout ce qui se clique répond à la souris. Le contrôle, sans fenêtre.
//!
//! Il ne cherche pas les boutons dans le code : il demande à egui tout ce qui attend un clic sur
//! l'écran dessiné, amène la souris dessus, presse, et compare ce qui est peint à cet endroit. Un
//! élément ajouté demain y passe donc sans qu'on y pense. Trois réponses sont attendues : la main,
//! un changement au survol, un autre à l'appui.
//!
//! Un changement ne compte que s'il se **voit** ([`Picture::differs`]) : comparer les formes telles
//! quelles laissait passer un trait plus épais d'un demi-pixel. Et rien n'est sauté en silence :
//! chaque écran a son compte d'éléments dans [`SCREENS`], et ce qui n'a pas pu être joué a son nom
//! et sa raison dans [`EXCUSED`].

use std::collections::HashSet;

use crate::settle::tests::{click, place, texts_of};

/// Chaque écran contrôlé : son nom, combien d'éléments y sont joués au moins, et ce qui s'ouvre
/// par-dessus le reste, s'il y a lieu — ce qui est dessous est joué sur l'écran sans lui.
const SCREENS: &[(&str, usize, &str)] = &[
    ("liste", 17, ""),
    ("message", 28, ""),
    ("message long", 29, ""),
    ("message refusé", 22, ""),
    ("menu Plus", 31, "le menu"),
    ("choix du dossier", 31, "la liste des dossiers"),
    ("choisir", 21, ""),
    ("compte déplié", 25, ""),
    ("recherche", 18, ""),
    ("résultats", 12, ""),
    ("résultats par date", 12, ""),
    ("rien par date", 9, ""),
    ("étiquettes", 17, ""),
    ("étiquette, menu", 21, "le menu"),
    ("préciser", 21, "le menu"),
    ("préciser, Une personne", 18, "le menu"),
    ("préciser, Une période", 24, "le menu"),
    ("préciser, Une pièce jointe", 21, "le menu"),
    ("préciser, Un dossier", 25, "le menu"),
    ("suite refusée", 18, ""),
    ("recherches récentes", 18, ""),
    ("destinataires, traceurs", 30, ""),
    ("destinataires dépliés", 30, ""),
    ("petite, liste", 12, ""),
    ("petite, dossiers", 18, "la colonne"),
    ("petite, message", 12, ""),
    ("petite, réglages", 12, ""),
    ("écrire", 23, ""),
    ("écrire, menu Plus", 23, "le menu"),
    ("écrire, compte", 25, "la liste des comptes"),
    ("écrire, signature", 23, ""),
    ("écrire, signature, menu Plus", 24, "le menu"),
    ("écrire, pièce perdue", 21, ""),
    ("répondre", 31, ""),
    ("boîte d'envoi", 16, ""),
    ("brouillons", 11, ""),
    ("annuler un geste", 19, ""),
    ("voir l'entretien", 19, ""),
    ("reprendre", 19, ""),
    ("voir la boîte d'envoi", 19, ""),
    ("reprendre le jeté", 19, ""),
    ("annuler l'envoi, tâche en cours", 20, ""),
    ("hors ligne", 18, ""),
    ("General", 12, ""),
    ("Accounts", 8, ""),
    ("Filters", 6, ""),
    ("Keyboard", 6, ""),
    ("Upkeep", 9, ""),
    ("entretien chargé", 14, ""),
    ("source", 13, "la fenêtre de la source"),
    ("source arrivée", 13, "la fenêtre de la source"),
    ("fermer", 2, "la question"),
    ("abandonner ?", 2, ""),
    ("échec au démarrage", 2, ""),
    ("lien", 3, ""),
    ("pièces", 6, ""),
    ("pièce dangereuse", 7, ""),
    ("aperçu", 3, ""),
    ("aperçu d'une image", 5, ""),
    ("aperçu d'une page", 4, ""),
    ("signature", 4, ""),
    ("signature, mots choisis", 6, ""),
    ("signature, lien", 8, ""),
    ("filtres, Plus", 7, "le menu"),
    ("filtres, conditions", 13, ""),
    ("choisir un dossier", 4, "la liste"),
    ("Plus de réglages", 6, ""),
    ("Plus de réglages, Expéditeur", 7, "la liste"),
    ("filtres 2", 2, ""),
    ("filtres 3", 8, ""),
    ("filtres 4", 3, ""),
    ("filtres 6", 4, ""),
    ("filtres 7", 4, ""),
    ("filtres 8", 3, ""),
    ("comptes", 5, ""),
    ("comptes, menu", 7, "le menu"),
    ("compte en pause", 5, ""),
    ("compte à mot de passe", 5, ""),
    ("adresse connue", 2, ""),
    ("mot de passe", 4, ""),
    ("serveurs", 5, ""),
    ("réglages avancés", 9, ""),
    ("autorisation", 3, ""),
    ("autorisation prête", 4, ""),
    ("oublier", 7, ""),
    ("nouveau compte", 3, ""),
    ("serveur d'envoi", 4, ""),
];

/// Ce qui n'est pas joué, nommément : l'écran (`*` : tous), l'élément, ce qui l'a empêché, et la
/// raison de l'accepter.
#[rustfmt::skip]
const EXCUSED: &[(&str, &str, &str, &str)] = &[
    ("*", "Créer le filtre", OFF, "il manque un champ ; le même bouton est joué sur « filtres, conditions »"),
    ("*", "Joindre un fichier", OFF, "aucun sélecteur de fichiers hors de Windows ; un bouton ordinaire"),
    ("écrire, menu Plus", "Signature…", OFF, "pas encore lue ; jouée sur « écrire, signature, menu Plus »"),
    ("écrire, pièce perdue", "Envoyer", OFF, "il faut d'abord trancher ; joué sur « écrire »"),
    ("répondre", "Claire Fontaine", MUTE, "un champ d'adresses au repos : comme tout champ, il répond par le curseur du texte"),
    ("adresse connue", "Continuer", OFF, "rien n'est tapé ; un bouton ordinaire"),
    ("aperçu d'une image", "←", OFF, "la première pièce ; joué sur « aperçu »"),
    ("aperçu", "→", OFF, "la dernière pièce ; joué sur « aperçu d'une image »"),
    ("autorisation", "Ouvrir le navigateur", OFF, "aucun identifiant ; joué sur « autorisation prête »"),
    ("compte en pause", "Synchroniser", OFF, "en pause ; joué sur « comptes »"),
    ("nouveau compte", "Enregistrer", OFF, "champs vides ; le même bouton est joué sur « serveurs »"),
    ("serveur d'envoi", "Enregistrer", OFF, "champs vides ; un bouton plein comme les autres"),
    ("signature", "Gras", OFF, "aucun mot choisi ; joué sur « signature, mots choisis »"),
    ("signature", "Italique", OFF, "aucun mot choisi ; joué sur « signature, mots choisis »"),
    ("filtres, Plus", "Monter", OFF, "le premier filtre ne monte pas ; « Descendre » est joué"),
    // Dans l'application, cette fenêtre en est une vraie : sa barre est celle du système.
    ("source", TITLE, MUTE, "la barre de titre, qu'egui ne dessine que dans les essais"),
    ("source arrivée", TITLE, MUTE, "la barre de titre, qu'egui ne dessine que dans les essais"),
];

const OFF: &str = "éteint";
const MUTE: &str = "curseur, survol, appui";
const TITLE: &str = "Source — Le sujet";

const NOWHERE: egui::Pos2 = egui::pos2(-50.0, -50.0);

pub struct Probe<D> {
    ctx: egui::Context,
    size: egui::Vec2,
    time: f64,
    draw: D,
    /// Combien d'éléments ont été vus : un contrôle qui n'en voit aucun ne prouve rien.
    pub seen: usize,
    pub skipped: Vec<Fault>,
}

#[derive(Clone)]
struct Target {
    id: egui::Id,
    rect: egui::Rect,
    layer: egui::LayerId,
    enabled: bool,
    dragged: bool,
    /// Un bout au moins est dans la partie visible de l'écran.
    shown: bool,
}

/// Un élément qui n'a pas répondu ou n'a pas été joué, et pourquoi.
#[derive(Debug)]
pub struct Fault {
    pub name: String,
    pub why: String,
    rect: egui::Rect,
}

/// Couvert par une fenêtre ou un menu : on le verra sur l'écran sans elle.
const COVERED: &str = "couvert";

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
            skipped: Vec::new(),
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
                .filter(|it| it.sense.senses_click())
                // Le fond d'un menu retient les clics, il n'en attend pas ; celui d'une question
                // prend tout l'écran pour bloquer ce qu'il couvre.
                .filter(|it| it.id != it.layer_id.id.with("move"))
                .filter(|it| it.interact_rect.size() != self.size)
                .map(|it| {
                    let seen = it.interact_rect;
                    let shown = seen.width() > 2.0 && seen.height() > 2.0;
                    Target {
                        id: it.id,
                        rect: if shown { seen } else { it.rect },
                        layer: it.layer_id,
                        enabled: it.enabled,
                        dragged: it.sense.senses_drag(),
                        shown,
                    }
                })
                .collect()
        })
    }

    /// Ce qui est peint sur cet élément, et le curseur.
    pub fn look(
        &mut self,
        rect: egui::Rect,
        events: Vec<egui::Event>,
    ) -> (Picture, egui::CursorIcon) {
        let output = self.settle(events);
        let picture = Picture::of(&output, rect, self.ctx.global_style().visuals.panel_fill);
        let cursor = output.platform_output.cursor_icon;
        output.drop_without_applying_deltas();
        (picture, cursor)
    }

    /// Où ces mots sont écrits, sur l'écran tel qu'il est.
    pub fn texts(&mut self) -> Vec<(String, egui::Pos2)> {
        let output = self.settle(Vec::new());
        let texts = texts_of(&output);
        output.drop_without_applying_deltas();
        texts
    }

    /// Le bouton qui porte ce libellé.
    pub fn button(&mut self, label: &str) -> egui::Rect {
        let at = place(&self.texts(), label);
        let all = self.targets();
        let top = self.ctx.layer_id_at(at);
        let on = |it: &&Target| it.rect.contains(at) && Some(it.layer) == top;
        let mut on = all.iter().filter(on);
        on.next_back().unwrap().rect
    }

    /// Va jusqu'à ce bouton avec Tab, comme au clavier.
    pub fn focus(&mut self, label: &str) {
        let rect = self.button(label);
        for _ in 0..10 {
            let on = self.ctx.memory(|it| it.focused());
            if self
                .targets()
                .iter()
                .any(|it| Some(it.id) == on && it.rect == rect)
            {
                return;
            }
            let tab = |pressed| crate::settle::tests::key(egui::Key::Tab, pressed);
            self.settle(vec![tab(true), tab(false)])
                .drop_without_applying_deltas();
        }
        panic!("« {label} » n'a jamais le focus");
    }

    /// L'élément sous la souris est-il celui-ci ?
    fn over(&self, id: egui::Id) -> bool {
        self.ctx
            .viewport(|it| it.interact_widgets.hovered.contains(&id))
    }

    /// Un point de l'élément qui porte celui-ci, à côté de lui : le survol de la ligne n'est pas une
    /// réponse du bouton qui est dessus.
    fn beside(&mut self, target: &Target, all: &[Target]) -> Option<egui::Pos2> {
        let around = |it: &&Target| {
            it.id != target.id
                && it.layer == target.layer
                && it.enabled
                && it.shown
                && it.rect.contains_rect(target.rect)
                && it.rect.area() > target.rect.area() + 1.0
        };
        let under = all.iter().filter(around).min_by(|a, b| {
            let (a, b) = (a.rect.area(), b.rect.area());
            a.total_cmp(&b)
        })?;
        let spots = spots(under.rect);
        spots.into_iter().find(|spot| {
            !target.rect.contains(*spot) && {
                self.settle(vec![egui::Event::PointerMoved(*spot)])
                    .drop_without_applying_deltas();
                self.over(under.id)
            }
        })
    }

    /// Presse ici, puis relâche ailleurs : rien n'est cliqué, l'écran reste le même.
    fn press(&mut self, rect: egui::Rect, spot: egui::Pos2) -> Picture {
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
        (
            cursor == egui::CursorIcon::PointingHand,
            down.differs(&over),
        )
    }

    /// Survole et presse tout ce qui se clique, sans jamais cliquer.
    pub fn silent(&mut self) -> Vec<Fault> {
        self.settle(vec![egui::Event::PointerGone])
            .drop_without_applying_deltas();
        let output = self.settle(Vec::new());
        let texts = seen_texts(&output);
        output.drop_without_applying_deltas();
        let named = |rect: egui::Rect| {
            let inside = texts.iter().filter(|(_, at)| rect.contains(*at));
            let words: Vec<&str> = inside.map(|(text, _)| text.as_str()).collect();
            if words.is_empty() {
                // Rien n'y est écrit, ou ce n'est pas peint : sa taille le désigne.
                return format!("sans nom, {:.0} × {:.0}", rect.width(), rect.height());
            }
            words.join(" ")
        };
        let mut silent = Vec::new();
        // Au repos d'abord, et ce qui n'apparaît qu'une fois la souris sur un autre ensuite.
        let mut all = self.targets();
        let mut left: Vec<(Target, Option<egui::Pos2>)> =
            all.iter().map(|it| (it.clone(), None)).collect();
        let mut known: HashSet<egui::Id> = left.iter().map(|it| it.0.id).collect();
        while let Some((it, via)) = left.pop() {
            let fault = |why: &str| Fault {
                name: named(it.rect),
                why: why.to_owned(),
                rect: it.rect,
            };
            if !it.shown {
                self.skipped.push(fault("hors de la vue"));
                continue;
            }
            // Un élément peut en porter un autre en son milieu : on cherche où il est nu.
            let spots = spots(it.rect);
            let on_top = |spot: &egui::Pos2| self.ctx.layer_id_at(*spot) == Some(it.layer);
            // Un bout qui dépasse ne suffit pas à juger ce qui s'y peint.
            if spots.iter().filter(|it| on_top(it)).count() * 2 < spots.len() {
                self.skipped.push(fault(COVERED));
                continue;
            }
            if !it.enabled {
                self.skipped.push(fault(OFF));
                continue;
            }
            // Le corps d'une question retient les clics pour ce qu'elle couvre : il porte tous ses
            // boutons, et n'attend rien.
            let asking = self.ctx.memory(|it| it.top_modal_layer()) == Some(it.layer);
            let mut others = all.iter().filter(|other| other.layer == it.layer);
            if asking && it.dragged && others.all(|other| it.rect.contains_rect(other.rect)) {
                continue;
            }
            let via = via.or_else(|| self.beside(&it, &all));
            let away = via.map_or(egui::Event::PointerGone, egui::Event::PointerMoved);
            let (rest, _) = self.look(it.rect, vec![away]);
            let mut found = None;
            for spot in spots {
                let (over, cursor) = self.look(it.rect, vec![egui::Event::PointerMoved(spot)]);
                let mine = self.over(it.id);
                for new in self.targets() {
                    if known.insert(new.id) {
                        all.push(new.clone());
                        left.push((new, Some(spot)));
                    }
                }
                if mine {
                    found = Some((spot, over, cursor));
                    break;
                }
            }
            let Some((spot, over, cursor)) = found else {
                self.skipped.push(fault("jamais atteint"));
                continue;
            };
            // Du texte à sélectionner ou à taper, un bord qu'on tire : le curseur dit ce qu'on peut
            // y faire, et c'est la réponse.
            if it.dragged && by_hand(cursor) {
                continue;
            }
            // Une barre de défilement se tire ; egui n'en laisse pas choisir le curseur.
            let bar = self.ctx.global_style().spacing.scroll.bar_width;
            if it.dragged && it.rect.width().min(it.rect.height()) <= bar {
                continue;
            }
            self.seen += 1;
            let down = self.press(it.rect, spot);
            let mut missing = Vec::new();
            // La loupe dit le geste d'une image mieux que la main.
            use egui::CursorIcon as Icon;
            if !matches!(cursor, Icon::PointingHand | Icon::ZoomIn | Icon::ZoomOut) {
                missing.push("curseur");
            }
            if !over.differs(&rest) {
                missing.push("survol");
            }
            if !down.differs(&over) {
                missing.push("appui");
            }
            if !missing.is_empty() {
                silent.push(fault(&missing.join(", ")));
            }
        }
        silent
    }
}

/// Les textes qu'on voit, et où : sans ceux qu'un menu ou une fenêtre recouvre. Lesquels sont dessous
/// dépend de la largeur des mots, donc de la police.
fn seen_texts(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
    fn gather(shape: &egui::Shape, clip: egui::Rect, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(it) => {
                out.push((it.galley.text().to_owned(), it.pos + it.galley.size() / 2.0));
            }
            egui::Shape::Vec(all) => all.iter().for_each(|it| gather(it, clip, out)),
            egui::Shape::Rect(it) if it.fill.is_opaque() => {
                let over = it.rect.intersect(clip);
                out.retain(|(_, at)| !over.contains(*at));
            }
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for it in &output.shapes {
        gather(&it.shape, it.clip_rect, &mut texts);
    }
    texts
}

/// Où essayer un élément : le milieu d'abord, puis autour.
fn spots(rect: egui::Rect) -> Vec<egui::Pos2> {
    let across = [0.5, 0.1, 0.9, 0.3, 0.7, 0.02, 0.98];
    let at = |x, y| egui::pos2(egui::lerp(rect.x_range(), x), egui::lerp(rect.y_range(), y));
    let lines = [0.5, 0.2, 0.8].into_iter();
    lines.flat_map(|y| across.map(|x| at(x, y))).collect()
}

fn by_hand(cursor: egui::CursorIcon) -> bool {
    use egui::CursorIcon as Icon;
    matches!(
        cursor,
        Icon::Text
            | Icon::Move
            | Icon::ResizeHorizontal
            | Icon::ResizeVertical
            | Icon::ResizeNwSe
            | Icon::ResizeNeSw
            | Icon::ResizeEast
            | Icon::ResizeWest
            | Icon::ResizeNorth
            | Icon::ResizeSouth
            | Icon::ResizeColumn
            | Icon::ResizeRow
    )
}

/// Un fond qui change de moins ne se voit pas : trois points de clarté (L* de la CIE).
const GROUND: f64 = 3.0;
/// Un trait est fin : il lui faut plus.
const EDGE: f64 = 10.0;
/// Des lettres encore plus : un gris très sombre qui passe au noir ne se remarque pas.
const INK: f64 = 20.0;

type Colour = [f64; 3];

/// Une couleur, éventuellement translucide (prémultipliée), posée sur une autre. egui mélange en
/// espace gamma : sur les octets sRVB directement.
fn over(top: egui::Color32, under: Colour) -> Colour {
    let rest = 1.0 - f64::from(top.a()) / 255.0;
    let mut own = [top.r(), top.g(), top.b()].map(f64::from);
    for (it, under) in own.iter_mut().zip(under) {
        *it += under * rest;
    }
    own
}

fn luminance(colour: Colour) -> f64 {
    let [r, g, b] = colour.map(|it| {
        let s = it / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// Le rapport de contraste WCAG entre deux couleurs peintes.
pub fn contrast(one: Colour, other: Colour) -> f64 {
    let (a, b) = (luminance(one), luminance(other));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn lightness(colour: Colour) -> f64 {
    let y = luminance(colour);
    if y > 0.008_856 {
        116.0 * y.cbrt() - 16.0
    } else {
        903.3 * y
    }
}

/// De combien la clarté de ces deux couleurs diffère.
pub fn gap(one: Colour, other: Colour) -> f64 {
    (lightness(one) - lightness(other)).abs()
}

/// Un mot, un bord ou un trait, tel qu'il est peint.
#[derive(Debug, Clone)]
pub struct Mark {
    /// Ce qui le désigne d'une image à l'autre : sa nature, et où il est.
    pub what: String,
    pub colour: Colour,
    /// Ce qu'il y a dessous.
    pub on: Colour,
    pub width: f32,
    /// De combien sa clarté doit bouger pour que ça se voie.
    least: f64,
    at: egui::Pos2,
}

/// Ce qui est peint sur un élément : le fond en plusieurs points, et ce qui est dessus. Tout est lu
/// dans les formes dessinées, jamais dans le thème.
#[derive(Debug, Clone)]
pub struct Picture {
    pub grounds: Vec<(egui::Pos2, Colour)>,
    pub marks: Vec<Mark>,
}

impl Picture {
    /// `panel` : ce que la fenêtre peint avant tout le reste.
    pub fn of(output: &egui::FullOutput, rect: egui::Rect, panel: egui::Color32) -> Self {
        let inside = rect.shrink(1.5);
        let grid = [0.0, 0.17, 0.33, 0.5, 0.67, 0.83, 1.0];
        let point = |x, y| {
            egui::pos2(
                egui::lerp(inside.x_range(), x),
                egui::lerp(inside.y_range(), y),
            )
        };
        let points = [0.0, 0.5, 1.0].map(|y| grid.map(|x| point(x, y)));
        let mut picture = Self {
            grounds: points
                .concat()
                .into_iter()
                .map(|it| (it, over(panel, [0.0; 3])))
                .collect(),
            marks: Vec::new(),
        };
        for it in &output.shapes {
            if it.clip_rect.intersects(rect) {
                picture.add(&it.shape, it.clip_rect, rect);
            }
        }
        picture
    }

    fn ground(&self, at: egui::Pos2) -> Colour {
        let near = |a: &&(egui::Pos2, Colour), b: &&(egui::Pos2, Colour)| {
            a.0.distance(at).total_cmp(&b.0.distance(at))
        };
        self.grounds.iter().min_by(near).unwrap().1
    }

    fn fill(&mut self, colour: egui::Color32, within: impl Fn(egui::Pos2) -> bool) {
        for (at, under) in &mut self.grounds {
            if within(*at) {
                *under = over(colour, *under);
            }
        }
        for it in self.marks.iter_mut().filter(|it| within(it.at)) {
            it.colour = over(colour, it.colour);
            it.on = over(colour, it.on);
        }
    }

    fn mark(&mut self, kind: &str, ink: egui::Color32, width: f32, least: f64, bounds: egui::Rect) {
        if ink.a() == 0 || width <= 0.0 {
            return;
        }
        let at = bounds.center();
        let on = self.ground(at);
        self.marks.push(Mark {
            what: format!("{kind} {:.0} {:.0}", bounds.min.x, bounds.center().y),
            colour: over(ink, on),
            on,
            width,
            least,
            at,
        });
    }

    fn add(&mut self, shape: &egui::Shape, clip: egui::Rect, rect: egui::Rect) {
        let bounds = shape.visual_bounding_rect();
        if !bounds.intersect(clip).intersects(rect) {
            return;
        }
        match shape {
            egui::Shape::Vec(all) => all.iter().for_each(|it| self.add(it, clip, rect)),
            egui::Shape::Rect(it) => {
                if it.brush.is_some() {
                    self.mark("image", it.fill, 1.0, GROUND, it.rect);
                } else {
                    // Le carré d'une case, la barre d'une ligne : trop petit pour compter parmi les
                    // points du fond, et on le voit.
                    let part = !it.rect.expand(2.0).contains_rect(rect);
                    let mut small = Vec::new();
                    if part {
                        let before = self.marks.len();
                        self.mark("aplat", it.fill, 1.0, EDGE, it.rect);
                        small = self.marks.split_off(before);
                    }
                    self.fill(it.fill, |at| it.rect.contains(at) && clip.contains(at));
                    self.marks.extend(small);
                }
                // Un cadre autour de l'élément n'est pas sur lui.
                if !it.rect.shrink(it.stroke.width + 1.0).contains_rect(rect) {
                    self.mark("bord", it.stroke.color, it.stroke.width, EDGE, it.rect);
                }
            }
            egui::Shape::Text(it) => self.write(it, clip.intersect(rect.expand(1.0))),
            egui::Shape::LineSegment { stroke, .. } => {
                self.mark("trait", stroke.color, stroke.width, EDGE, bounds);
            }
            egui::Shape::Path(it) => {
                self.mark("aplat", it.fill, 1.0, EDGE, bounds);
                if let egui::epaint::ColorMode::Solid(ink) = it.stroke.color {
                    self.mark("tracé", ink, it.stroke.width, EDGE, bounds);
                }
            }
            egui::Shape::Circle(it) => {
                self.mark("rond", it.fill, 1.0, EDGE, bounds);
                self.mark("cercle", it.stroke.color, it.stroke.width, EDGE, bounds);
            }
            egui::Shape::Mesh(it) => {
                if let Some(first) = it.vertices.first() {
                    let kind = format!("image {:?}", it.texture_id);
                    self.mark(&kind, first.color, 1.0, GROUND, bounds);
                }
            }
            _ => {}
        }
    }

    fn write(&mut self, text: &egui::epaint::TextShape, seen: egui::Rect) {
        let sections = &text.galley.job.sections;
        let mut byte = 0;
        for row in &text.galley.rows {
            let line = row.rect().translate(text.pos.to_vec2());
            // egui garde pour lui le style de chaque lettre : on le retrouve par son rang.
            let styled: Vec<(usize, &egui::epaint::text::Glyph)> = row
                .row
                .glyphs
                .iter()
                .map(|it| {
                    let at = egui::text::ByteIndex(byte);
                    let own = sections.iter().position(|it| it.byte_range.contains(&at));
                    byte += it.chr.len_utf8();
                    (own.unwrap_or(sections.len() - 1), it)
                })
                .collect();
            byte += usize::from(row.ends_with_newline);
            for run in styled.chunk_by(|a, b| a.0 == b.0) {
                let (section, first) = run[0];
                let last = run[run.len() - 1].1;
                let left = line.min.x + first.pos.x;
                let right = line.min.x + last.pos.x + last.advance_width;
                let bounds = egui::Rect::from_x_y_ranges(left..=right, line.y_range());
                let words: String = run.iter().map(|it| it.1.chr).collect();
                if words.trim().is_empty() || !seen.intersects(bounds.shrink(1.0)) {
                    continue;
                }
                let format = &sections[section].format;
                let own = |ink: egui::Color32| {
                    let ink = if ink == egui::Color32::PLACEHOLDER {
                        text.fallback_color
                    } else {
                        ink
                    };
                    ink.gamma_multiply(text.opacity_factor)
                };
                let ink = text.override_text_color.unwrap_or(format.color);
                self.mark(&format!("mots {words}"), own(ink), 1.0, INK, bounds);
                for under in [format.underline, text.underline] {
                    self.mark("souligné", own(under.color), under.width, INK, bounds);
                }
            }
        }
    }

    /// L'image a-t-elle changé assez pour qu'on le voie ?
    pub fn differs(&self, before: &Self) -> bool {
        let pairs = self.grounds.iter().zip(&before.grounds);
        let moved = pairs.filter(|(a, b)| gap(a.1, b.1) >= GROUND).count();
        if moved * 4 >= self.grounds.len() {
            return true;
        }
        let same = |a: &Mark, b: &Mark| {
            a.what == b.what && gap(a.colour, b.colour) < a.least && (a.width - b.width).abs() < 1.0
        };
        // Ce qui n'est que d'un côté compte s'il se détache de son fond.
        let alone = |it: &Mark, others: &[Mark]| {
            !others.iter().any(|other| same(it, other))
                && (others.iter().any(|other| other.what == it.what)
                    || gap(it.colour, it.on) >= it.least)
        };
        self.marks.iter().any(|it| alone(it, &before.marks))
            || before.marks.iter().any(|it| alone(it, &self.marks))
    }

    /// Le contraste de ces mots sur leur fond.
    pub fn reads(&self, words: &str) -> f64 {
        let what = format!("mots {words} ");
        let it = self.marks.iter().find(|it| it.what.starts_with(&what));
        let it = it.unwrap_or_else(|| panic!("« {words} » n'est pas peint : {:?}", self.marks));
        contrast(it.colour, it.on)
    }

    /// Ce qui distingue le mieux ce fond ou son bord de cette couleur.
    pub fn stands_out(&self, around: Colour) -> f64 {
        let edges = self.marks.iter().filter(|it| it.what.starts_with("bord"));
        let edges = edges.map(|it| contrast(it.colour, around));
        let middle = self.ground(self.grounds[self.grounds.len() / 2].0);
        edges.fold(contrast(middle, around), f64::max)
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
    let known = SCREENS.iter().find(|it| it.0 == name);
    let (least, above) = known.map_or((usize::MAX, ""), |it| (it.1, it.2));
    let mut found = Vec::new();
    let mut used = HashSet::new();
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let mut probe = Probe::new(theme, size, screen());
        for label in path {
            probe.click(label);
        }
        let mut faults = probe.silent();
        println!("VUS {name} {theme:?} : {}", probe.seen);
        faults.append(&mut probe.skipped);
        let mut wrong = Vec::new();
        if probe.seen < least {
            wrong.push(format!("{} éléments vus, {least} attendus", probe.seen));
        }
        for it in &faults {
            if it.why == COVERED && !above.is_empty() {
                continue;
            }
            let excuse = |of: &(&str, &str, &str, &str)| {
                (of.0 == name || of.0 == "*") && of.1 == it.name && of.2 == it.why
            };
            match EXCUSED.iter().position(excuse) {
                Some(rank) => {
                    used.insert(rank);
                }
                None => wrong.push(format!("« {} » {:?} : {}", it.name, it.rect, it.why)),
            }
        }
        let wrong = wrong.into_iter();
        found.extend(wrong.map(|it| format!("  {name} {theme:?} : {it}")));
    }
    // Une exception qui ne sert plus cacherait la prochaine.
    for (rank, it) in EXCUSED.iter().enumerate() {
        if it.0 == name && !used.contains(&rank) {
            found.push(format!("  {name} : exception inutile, « {} »", it.1));
        }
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
        assert_eq!((probe.seen, probe.skipped.len()), (1, 0));
        found
    };
    assert_eq!(silent(true)[0].why, MUTE);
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

/// Le contrôle du contrôle : ce qui bouge sans se voir ne compte pas, et rien n'est sauté sans le
/// dire.
#[test]
fn the_probe_refuses_what_cannot_be_seen_and_names_what_it_skips() {
    let size = egui::vec2(300.0, 200.0);
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        // Le lien d'egui : pressé, son trait n'épaissit que d'un demi-pixel.
        let mut probe = Probe::new(theme, size, |ui: &mut egui::Ui| {
            let _ = ui.link("un lien");
        });
        let found = probe.silent();
        assert!(found.len() == 1 && found[0].why == "appui", "{found:?}");
        // Un fond qui change d'un point de clarté.
        let mut probe = Probe::new(theme, size, |ui: &mut egui::Ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(100.0, 30.0), egui::Sense::click());
            let shade = 128
                + 2 * u8::from(response.hovered())
                + 60 * u8::from(response.is_pointer_button_down_on());
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_gray(shade));
            let _ = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        });
        let found = probe.silent();
        assert!(found.len() == 1 && found[0].why == "survol", "{found:?}");
        // Un bouton éteint, et un autre sorti de la vue.
        let mut probe = Probe::new(theme, size, |ui: &mut egui::Ui| {
            ui.add_enabled(false, egui::Button::new("éteint"));
            egui::ScrollArea::vertical()
                .max_height(50.0)
                .show(ui, |ui| {
                    ui.add_space(400.0);
                    let _ = ui.button("loin");
                });
        });
        assert!(probe.silent().is_empty());
        let mut why: Vec<&str> = probe.skipped.iter().map(|it| it.why.as_str()).collect();
        why.sort_unstable();
        assert_eq!(why, ["hors de la vue", "éteint"]);
        // Ce qui est sur une ligne ne profite pas de la réponse de la ligne.
        let mut probe = Probe::new(theme, size, |ui: &mut egui::Ui| {
            let (rect, row) = ui.allocate_exact_size(egui::vec2(200.0, 30.0), egui::Sense::click());
            let fill = if ui.rect_contains_pointer(rect) {
                60
            } else {
                200
            };
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_gray(fill));
            let end = egui::Rect::from_min_max(rect.right_top() - egui::vec2(40.0, 0.0), rect.max);
            let end = ui.interact(end, row.id.with("bout"), egui::Sense::click());
            let _ = end.on_hover_cursor(egui::CursorIcon::PointingHand);
        });
        let found = probe.silent();
        assert!(
            found.iter().any(|it| it.why == "survol, appui"),
            "{found:?}"
        );
    }
}
