//! Le thème et les polices. **Dense, sobre, sans effet** — `docs/PHASE-1.md`, « Thème ».
//!
//! Un outil de travail, pas une vitrine : ligne de liste à 22 points, une quarantaine de
//! messages visibles sans défiler, des niveaux de gris et un seul accent, la hiérarchie par la
//! graisse et l'espacement plutôt que par la couleur. Clair et sombre, en suivant le réglage du
//! système.
//!
//! ## Les polices, et pourquoi elles se chargent en deux temps
//!
//! egui embarque ses propres polices : du latin et des émoji monochromes. Deux manques pour un
//! client mail réel, et le corpus les chiffre (`cargo xtask corpus-scripts`) :
//!
//! - la police embarquée n'est pas celle du système, et le thème demande « Segoe UI sur
//!   Windows, pas de police web » ;
//! - **10,79 % des messages du corpus ont du CJK ou des émoji dans leur sujet.** Sans police de
//!   repli, un dixième de la liste s'affiche en rectangles.
//!
//! D'où deux temps, et c'est le critère 1 qui l'impose :
//!
//! 1. **avant la première image**, la police d'interface du système — quelques centaines de
//!    kilo-octets, quelques millisecondes ;
//! 2. **après**, sur un fil, la police de repli CJK. `msyh.ttc` de Windows fait plusieurs
//!    dizaines de mégaoctets : la charger sur le chemin de démarrage coûterait plus que le
//!    budget entier. L'interface s'ouvre donc en latin, et les idéogrammes apparaissent une
//!    fraction de seconde plus tard.
//!
//! Ce deuxième temps est un compromis assumé et visible. L'alternative — embarquer une police
//! CJK dans le binaire — ajouterait 15 Mo à l'exécutable pour un dixième des messages, et
//! contredirait « pas de police embarquée ».

use std::sync::Arc;

/// Hauteur d'une ligne de la file, des brouillons et de l'activité. La liste des messages a la
/// sienne : [`crate::spans::ROW`].
pub const ROW_HEIGHT: f32 = 22.0;

/// Le nom sous lequel la police d'interface est enregistrée.
const UI_FONT: &str = "systeme";

/// Le demi-gras : l'expéditeur d'un message non lu, un nom dans un en-tête. egui ne sait pas
/// graisser une police, il lui en faut une seconde ; sa couleur « forte » ne se voyait pas.
const STRONG_FONT: &str = "systeme-demi-gras";

/// La famille du demi-gras. Elle existe dès que [`install`] a tourné, même sans police pour elle.
const STRONG_FAMILY: &str = "demi-gras";

/// Le nom de la police de repli.
const FALLBACK_FONT: &str = "repli";

/// Les polices d'interface du système, par ordre de préférence.
/// Chacune avec sa graisse, qui peut manquer.
///
/// Des chemins et non une énumération par une bibliothèque : `font-kit` et ses semblables
/// interrogent le catalogue du système, ce qui coûte 50 à 150 ms sur un Windows chargé en
/// polices — un tiers du budget du critère 1 pour trouver un fichier dont on connaît le nom.
const UI_CANDIDATES: &[(&str, &str)] = &[
    // Windows.
    (
        "C:/Windows/Fonts/segoeui.ttf",
        "C:/Windows/Fonts/seguisb.ttf",
    ),
    // macOS. `.ttc` en premier n'aurait pas de sens : les collections ne se chargent pas
    // toutes, d'où le repli sur un `.ttf` simple juste après.
    (
        "/System/Library/Fonts/SFNS.ttf",
        "/Library/Fonts/Arial Bold.ttf",
    ),
    ("/Library/Fonts/Arial.ttf", "/Library/Fonts/Arial Bold.ttf"),
    // Linux, dans l'ordre de ce qu'on trouve le plus souvent installé.
    (
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ),
    (
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf",
    ),
    (
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Bold.ttf",
    ),
    (
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf",
    ),
    (
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Bold.ttf",
    ),
];

/// Les polices de repli couvrant le CJK, par ordre de préférence.
const FALLBACK_CANDIDATES: &[&str] = &[
    // Windows : Meiryo est un `.ttc` comme les autres, mais `msgothic`/`simsun` sont souvent
    // là aussi. On essaie plusieurs formes parce qu'une collection peut être refusée.
    "C:/Windows/Fonts/msyh.ttc",
    "C:/Windows/Fonts/simsun.ttc",
    "C:/Windows/Fonts/meiryo.ttc",
    "C:/Windows/Fonts/YuGothM.ttc",
    // macOS.
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    // Linux.
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
];

/// Les polices de repli pour le coréen : la police CJK de Windows et de macOS ne porte pas le
/// hangûl. Noto CJK le porte ; Nanum est là pour les Linux qui n'ont qu'elle.
const HANGUL_CANDIDATES: &[&str] = &[
    "C:/Windows/Fonts/malgun.ttf",
    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    "/usr/share/fonts/truetype/nanum/NanumGothic.ttf",
    "/usr/share/fonts/nanum/NanumGothic.ttf",
];

/// Le nom de la police de repli du coréen.
const HANGUL_FONT: &str = "hangul";

/// Lit le premier fichier lisible de la liste.
fn first_readable(candidates: &[&str]) -> Option<(String, Vec<u8>)> {
    candidates.iter().find_map(|path| {
        std::fs::read(path)
            .ok()
            .map(|bytes| ((*path).to_owned(), bytes))
    })
}

/// La police d'interface et son demi-gras, lus sur le disque.
type Pair = (Vec<u8>, Option<Vec<u8>>);

fn read_interface() -> Option<Pair> {
    let found = UI_CANDIDATES.iter().find_map(|(regular, strong)| {
        let bytes = std::fs::read(regular).ok()?;
        Some((*regular, bytes, std::fs::read(strong).ok()))
    });
    let Some((path, regular, strong)) = found else {
        // Aucune police du système trouvée : egui a les siennes, l'interface est lisible.
        // Ce n'est pas une panne, c'est un thème moins fidèle.
        tracing::debug!("aucune police système trouvée, polices d'egui conservées");
        return None;
    };
    tracing::debug!(police = %path, demi_gras = strong.is_some(), "police d'interface");
    Some((regular, strong))
}

/// Toutes les polices de la coquille. **Un seul endroit les assemble** : egui remplace le jeu
/// entier quand le repli arrive, et une famille oubliée là ferait paniquer le texte suivant.
fn definitions(interface: Option<Pair>, fallbacks: Vec<(&str, Vec<u8>)>) -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    let mut add = |name: &str, bytes: Vec<u8>| {
        let data = Arc::new(egui::FontData::from_owned(bytes));
        fonts.font_data.insert(name.to_owned(), data);
        name.to_owned()
    };
    let (regular, strong) = interface.map_or((None, None), |(regular, strong)| {
        (
            Some(add(UI_FONT, regular)),
            strong.map(|it| add(STRONG_FONT, it)),
        )
    });
    let fallbacks: Vec<String> = fallbacks
        .into_iter()
        .map(|(name, bytes)| add(name, bytes))
        .collect();
    let family = fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default();
    // En tête : la police du système décide, les polices embarquées d'egui restent derrière et
    // servent de repli pour ce qu'elle ne couvre pas — les émoji, notamment. Le CJK en
    // **dernier** : c'est un repli, il ne doit pas décider du dessin du latin.
    family.splice(0..0, regular);
    family.extend(fallbacks);
    let strong: Vec<String> = strong.into_iter().chain(family.iter().cloned()).collect();
    fonts
        .families
        .insert(egui::FontFamily::Name(STRONG_FAMILY.into()), strong);
    fonts
}

/// Installe le thème et la police d'interface. À appeler avant la première image.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions(read_interface(), Vec::new()));
    ctx.data_mut(|data| data.insert_temp(egui::Id::new(STRONG_FAMILY), true));
    dense(ctx);
}

/// Le demi-gras. Une famille inconnue fait paniquer egui : un contexte que [`install`] n'a pas
/// préparé — celui d'un test — garde la police ordinaire.
pub fn strong_font(ctx: &egui::Context, size: f32) -> egui::FontId {
    let known = ctx.data(|data| data.get_temp::<bool>(egui::Id::new(STRONG_FAMILY)));
    let family = if known == Some(true) {
        egui::FontFamily::Name(STRONG_FAMILY.into())
    } else {
        egui::FontFamily::Proportional
    };
    egui::FontId::new(size, family)
}

/// Charge la police de repli sur un fil, puis réveille l'interface.
///
/// À appeler **après** la première image : voir l'en-tête du module.
pub fn spawn_fallback(ctx: &egui::Context) -> Option<std::thread::JoinHandle<()>> {
    let ctx = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("mailcore-shell-polices".to_owned())
        .spawn(move || {
            let fallbacks: Vec<_> = [
                (FALLBACK_FONT, FALLBACK_CANDIDATES),
                (HANGUL_FONT, HANGUL_CANDIDATES),
            ]
            .into_iter()
            .filter_map(|(name, candidates)| Some((name, first_readable(candidates)?)))
            .collect();
            if fallbacks.is_empty() {
                tracing::debug!("aucune police CJK trouvée : les idéogrammes seront absents");
                return;
            }

            let fallbacks = fallbacks
                .into_iter()
                .map(|(name, (path, bytes))| {
                    tracing::debug!(police = %path, "police de repli chargée");
                    (name, bytes)
                })
                .collect();
            // Tout le jeu, et pas les seuls ajouts : egui ne sait pas fusionner.
            ctx.set_fonts(definitions(read_interface(), fallbacks));
            ctx.request_repaint();
        });
    spawned
        .inspect_err(|source| tracing::debug!(%source, "fil de chargement des polices non démarré"))
        .ok()
}

/// L'accent, en clair puis en sombre. Un seul, pour la sélection, le non-lu, le focus et le
/// bouton de l'action principale d'un écran et les liens — et **rien d'autre**.
///
/// ## Quatre couleurs, un sens chacune
///
/// L'inventaire du 2026-10-09, avant la refonte, a trouvé l'accent employé pour cinq choses —
/// sélection, non-lu, traceurs neutralisés, refus des paramètres, compte en pause — et la
/// bannière d'état peinte en rouge d'erreur même pour « Signature enregistrée. ». Une couleur
/// qui veut tout dire ne dit plus rien, et un succès en rouge apprend à ne plus lire le rouge
/// le jour où il compte. D'où une couleur par sens : l'accent pour ce qu'on regarde, le rouge
/// pour ce qui a échoué ([`error`]), l'ambre pour ce qui demande un geste ([`warn`]), le vert
/// pour ce qui est fait ([`ok`]). Le reste est en gris.
const ACCENT_LIGHT: egui::Color32 = egui::Color32::from_rgb(0x1B, 0x5E, 0xB8);
const ACCENT_DARK: egui::Color32 = egui::Color32::from_rgb(0x69, 0xA8, 0xFF);

/// Ce qui a échoué.
const ERROR_LIGHT: egui::Color32 = egui::Color32::from_rgb(0xB3, 0x26, 0x1E);
const ERROR_DARK: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x8A, 0x80);

/// Ce qui demande un geste : un doute à trancher, un modèle à installer, un service injoignable.
const WARN_LIGHT: egui::Color32 = egui::Color32::from_rgb(0x8A, 0x5A, 0x00);
const WARN_DARK: egui::Color32 = egui::Color32::from_rgb(0xE0, 0xB0, 0x4C);

/// Ce qui est fait.
const OK_LIGHT: egui::Color32 = egui::Color32::from_rgb(0x2E, 0x6B, 0x3A);
const OK_DARK: egui::Color32 = egui::Color32::from_rgb(0x81, 0xC9, 0x95);

/// Les gris d'un thème. Fixés ici plutôt que laissés à egui, dont le texte faible tombait à
/// 2,89:1 en clair et 2,70:1 en sombre.
struct Greys {
    panel: egui::Color32,
    field: egui::Color32,
    button: egui::Color32,
    /// Un bouton survolé. Une ligne survolée a le sien, plus discret : [`row_hover`].
    hover: egui::Color32,
    /// Les traits entre les zones.
    rule: egui::Color32,
    /// Le bord d'un champ : il doit se voir, contrairement à un trait.
    border: egui::Color32,
    text: egui::Color32,
    weak: egui::Color32,
    /// Opaque : un fond translucide rendait le contraste dépendant de ce qu'il couvre.
    selection: egui::Color32,
}

const GREYS_LIGHT: Greys = Greys {
    panel: egui::Color32::from_rgb(0xF8, 0xF8, 0xF8),
    field: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
    button: egui::Color32::from_rgb(0xE4, 0xE4, 0xE4),
    hover: egui::Color32::from_rgb(0xD4, 0xD4, 0xD4),
    rule: egui::Color32::from_rgb(0xCF, 0xCF, 0xCF),
    border: egui::Color32::from_rgb(0x8A, 0x8A, 0x8A),
    text: egui::Color32::from_rgb(0x28, 0x28, 0x28),
    weak: egui::Color32::from_rgb(0x5A, 0x5A, 0x5A),
    selection: egui::Color32::from_rgb(0xD9, 0xE2, 0xEF),
};
const GREYS_DARK: Greys = Greys {
    panel: egui::Color32::from_rgb(0x1B, 0x1B, 0x1B),
    field: egui::Color32::from_rgb(0x0A, 0x0A, 0x0A),
    button: egui::Color32::from_rgb(0x33, 0x33, 0x33),
    // Et non #44, où le texte faible tombait à 4,1.
    hover: egui::Color32::from_rgb(0x3C, 0x3C, 0x3C),
    rule: egui::Color32::from_rgb(0x3A, 0x3A, 0x3A),
    border: egui::Color32::from_rgb(0x75, 0x75, 0x75),
    text: egui::Color32::from_rgb(0xC8, 0xC8, 0xC8),
    // Et non #A0 : la touche d'un bouton est en faible sur #3C, où #A0 donnait 4,22.
    weak: egui::Color32::from_rgb(0xA8, 0xA8, 0xA8),
    selection: egui::Color32::from_rgb(0x27, 0x32, 0x3F),
};

/// La ligne de liste ou de colonne sous la souris.
const ROW_HOVER_LIGHT: egui::Color32 = egui::Color32::from_rgb(0xEC, 0xEC, 0xEC);
const ROW_HOVER_DARK: egui::Color32 = egui::Color32::from_rgb(0x26, 0x26, 0x26);

/// Le texte de l'interface, en points.
pub const BODY_SIZE: f32 = 14.0;

/// Le plus petit : une date, un compte, une adresse.
pub const SMALL_SIZE: f32 = 12.0;

/// L'opacité de la touche écrite sur le bouton principal. À 0,7 elle restait sous AA.
pub const KEY_OPACITY: f32 = 0.85;

/// La couleur du texte posé sur l'accent : blanc sur le bleu du thème clair, sombre sur le bleu
/// clair du thème sombre.
pub fn on_accent(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgb(0x10, 0x15, 0x1C)
    } else {
        egui::Color32::WHITE
    }
}

/// La densité et les couleurs, pour les deux thèmes.
fn dense(ctx: &egui::Context) {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            // Densité avant respiration : l'espacement vertical entre lignes est nul, la
            // hauteur vient de la ligne elle-même.
            style.spacing.item_spacing = egui::vec2(8.0, 0.0);
            style.spacing.button_padding = egui::vec2(6.0, 2.0);
            style.spacing.menu_margin = egui::Margin::same(4);
            style.spacing.scroll.bar_width = 10.0;
            style.spacing.interact_size.y = ROW_HEIGHT;

            let dark = theme == egui::Theme::Dark;
            let accent = if dark { ACCENT_DARK } else { ACCENT_LIGHT };
            let greys = if dark { GREYS_DARK } else { GREYS_LIGHT };
            style.visuals.panel_fill = greys.panel;
            style.visuals.window_fill = greys.panel;
            style.visuals.extreme_bg_color = greys.field;
            style.visuals.widgets.inactive.weak_bg_fill = greys.button;
            style.visuals.widgets.hovered.weak_bg_fill = greys.hover;
            style.visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, greys.rule);
            style.visuals.widgets.noninteractive.fg_stroke.color = greys.text;
            style.visuals.weak_text_color = Some(greys.weak);
            style.visuals.selection.bg_fill = greys.selection;
            for (style_of, size) in [
                (egui::TextStyle::Small, SMALL_SIZE),
                (egui::TextStyle::Body, BODY_SIZE),
                (egui::TextStyle::Button, BODY_SIZE),
            ] {
                style
                    .text_styles
                    .insert(style_of, egui::FontId::proportional(size));
            }
            style.visuals.selection.stroke = egui::Stroke::new(1.0, accent);
            style.visuals.hyperlink_color = accent;
            // Les couleurs d'egui pour l'erreur et l'avertissement sont **les nôtres** : une
            // partie du code les lit par `visuals()`, et deux rouges voisins à l'écran — celui
            // d'egui, celui du thème — seraient lus comme deux sens différents.
            style.visuals.error_fg_color = if dark { ERROR_DARK } else { ERROR_LIGHT };
            style.visuals.warn_fg_color = if dark { WARN_DARK } else { WARN_LIGHT };

            // Pas de coin arrondi décoratif, pas d'ombre portée : bordures 1 px entre
            // panneaux, et rien d'autre. **Les coins n'avaient jamais été mis à zéro** — seules
            // les ombres l'étaient —, donc chaque bouton et chaque fenêtre gardait l'arrondi
            // d'egui, contre ce que l'en-tête de ce module affirmait depuis la phase 1.
            style.visuals.window_shadow = egui::epaint::Shadow::NONE;
            style.visuals.popup_shadow = egui::epaint::Shadow::NONE;
            style.visuals.window_corner_radius = egui::CornerRadius::ZERO;
            style.visuals.menu_corner_radius = egui::CornerRadius::ZERO;
            for widget in [
                &mut style.visuals.widgets.noninteractive,
                &mut style.visuals.widgets.inactive,
                &mut style.visuals.widgets.hovered,
                &mut style.visuals.widgets.active,
                &mut style.visuals.widgets.open,
            ] {
                widget.corner_radius = egui::CornerRadius::ZERO;
            }
        });
    }
}

/// Une couleur du thème courant, choisie entre sa variante claire et sa variante sombre.
fn pick(ctx: &egui::Context, light: egui::Color32, dark: egui::Color32) -> egui::Color32 {
    if ctx.theme() == egui::Theme::Dark {
        dark
    } else {
        light
    }
}

/// La couleur d'accent du thème courant : sélection, non-lu, focus, action principale.
pub fn accent(ctx: &egui::Context) -> egui::Color32 {
    pick(ctx, ACCENT_LIGHT, ACCENT_DARK)
}

/// Un geste sans fond : il se lit comme un lien.
pub fn link(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    let accent = accent(ui.ctx());
    egui::Button::new(egui::RichText::new(text.to_owned()).color(accent)).frame(false)
}

/// Un champ de saisie : bordé, sinon blanc sur presque blanc il ne se voit pas.
pub fn field(ui: &mut egui::Ui, edit: egui::TextEdit<'_>) -> egui::Response {
    let field = ui.add(edit.margin(egui::Margin::symmetric(11, 6)));
    // Le champ qu'on tape a déjà le bord de l'accent, posé par egui.
    if !field.has_focus() {
        let stroke = egui::Stroke::new(1.0, border(ui.ctx()));
        let inside = egui::StrokeKind::Inside;
        ui.painter()
            .rect_stroke(field.rect, egui::CornerRadius::ZERO, stroke, inside);
    }
    field
}

/// Les cases qui suivent dans ce `Ui` se voient : le fond d'un champ, et son bord.
pub fn boxed(ui: &mut egui::Ui) {
    let stroke = egui::Stroke::new(1.0, border(ui.ctx()));
    let visuals = ui.visuals_mut();
    let fill = visuals.extreme_bg_color;
    for it in [&mut visuals.widgets.inactive, &mut visuals.widgets.hovered] {
        it.bg_fill = fill;
        it.bg_stroke = stroke;
    }
}

/// Une case à cocher.
pub fn check(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
    ui.scope(|ui| {
        boxed(ui);
        ui.checkbox(on, label)
    })
    .inner
}

/// La ligne sous la souris.
pub fn row_hover(ctx: &egui::Context) -> egui::Color32 {
    pick(ctx, ROW_HOVER_LIGHT, ROW_HOVER_DARK)
}

/// Le bord d'un champ de saisie.
pub fn border(ctx: &egui::Context) -> egui::Color32 {
    pick(ctx, GREYS_LIGHT.border, GREYS_DARK.border)
}

/// Ce qui a échoué.
pub fn error(ctx: &egui::Context) -> egui::Color32 {
    pick(ctx, ERROR_LIGHT, ERROR_DARK)
}

/// Ce qui demande un geste.
pub fn warn(ctx: &egui::Context) -> egui::Color32 {
    pick(ctx, WARN_LIGHT, WARN_DARK)
}

/// Ce qui est fait.
pub fn ok(ctx: &egui::Context) -> egui::Color32 {
    pick(ctx, OK_LIGHT, OK_DARK)
}

/// Ce qu'une ligne d'état veut dire, et donc sa couleur.
///
/// Un `enum` plutôt qu'une couleur passée par l'appelant : la question à se poser en écrivant
/// une phrase est « qu'est-ce que c'est ? », pas « de quelle couleur ? ». Celle qui posait la
/// seconde a peint un succès en rouge pendant un mois.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// C'est fait.
    Done,
    /// Ça a échoué.
    Failed,
    /// Ça demande un geste.
    Attention,
    /// Pour information : ni réussite ni échec.
    Info,
}

impl Tone {
    /// La couleur de ce sens, dans le thème courant.
    pub fn color(self, ctx: &egui::Context) -> egui::Color32 {
        match self {
            Self::Done => ok(ctx),
            Self::Failed => error(ctx),
            Self::Attention => warn(ctx),
            Self::Info => ctx.global_style().visuals.weak_text_color(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Un champ et une case se dessinent bordés, dans les deux thèmes.
    #[test]
    fn a_field_and_a_box_can_be_seen() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let ctx = egui::Context::default();
            dense(&ctx);
            ctx.set_theme(theme);
            let drawn = |mine: bool| {
                let (mut text, mut on) = (String::new(), false);
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let edit = egui::TextEdit::singleline(&mut text);
                    if mine {
                        field(ui, edit);
                        check(ui, &mut on, "case");
                    } else {
                        ui.add(edit);
                        ui.checkbox(&mut on, "case");
                    }
                });
                output.textures_delta.clear();
                let bordered = |it: &&egui::epaint::ClippedShape| match &it.shape {
                    egui::Shape::Rect(it) => it.stroke.color == border(&ctx),
                    _ => false,
                };
                output.shapes.iter().filter(bordered).count()
            };
            assert_eq!((drawn(true), drawn(false)), (2, 0), "{theme:?}");
        }
    }

    /// Une couleur, éventuellement translucide (prémultipliée), posée sur un fond opaque. egui
    /// mélange en espace gamma : sur les octets sRVB directement.
    fn over(top: egui::Color32, under: egui::Color32) -> [f64; 3] {
        let rest = 1.0 - f64::from(top.a()) / 255.0;
        [
            f64::from(top.r()) + f64::from(under.r()) * rest,
            f64::from(top.g()) + f64::from(under.g()) * rest,
            f64::from(top.b()) + f64::from(under.b()) * rest,
        ]
    }

    fn luminance(colour: [f64; 3]) -> f64 {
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

    /// Le rapport de contraste WCAG d'un texte sur un fond opaque.
    fn ratio(text: egui::Color32, ground: egui::Color32) -> f64 {
        let a = luminance(over(text, ground));
        let b = luminance(over(ground, egui::Color32::BLACK));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_text_colour_reaches_aa_on_every_ground() {
        let ctx = egui::Context::default();
        dense(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            let style = ctx.style_of(theme);
            let visuals = &style.visuals;
            let grounds = [
                ("bouton", visuals.widgets.inactive.weak_bg_fill),
                ("panneau", visuals.panel_fill),
                ("fenêtre", visuals.window_fill),
                ("champ", visuals.extreme_bg_color),
                ("survol", row_hover(&ctx)),
                ("sélection", visuals.selection.bg_fill),
            ];
            let texts = [
                ("texte", visuals.widgets.noninteractive.fg_stroke.color),
                ("faible", visuals.weak_text_color()),
                ("fort", visuals.strong_text_color()),
                ("liens", visuals.hyperlink_color),
                ("accent", accent(&ctx)),
                ("erreur", error(&ctx)),
                ("ambre", warn(&ctx)),
                ("vert", ok(&ctx)),
            ];
            for (ground_name, ground) in grounds {
                assert_eq!(ground.a(), 255, "{ground_name} doit être opaque");
                for (text_name, text) in texts {
                    let found = ratio(text, ground);
                    assert!(
                        found >= 4.5,
                        "{theme:?} : {text_name} sur {ground_name} = {found:.2}"
                    );
                }
            }
            // Un bouton survolé ne porte que son libellé et sa touche.
            for text in [
                visuals.widgets.hovered.fg_stroke.color,
                visuals.weak_text_color(),
                visuals.strong_text_color(),
            ] {
                let found = ratio(text, visuals.widgets.hovered.weak_bg_fill);
                assert!(found >= 4.5, "{theme:?} : bouton survolé = {found:.2}");
            }
            // Le bouton principal : son libellé, et la touche adoucie.
            let label = on_accent(theme == egui::Theme::Dark);
            for text in [label, label.gamma_multiply(KEY_OPACITY)] {
                let found = ratio(text, accent(&ctx));
                assert!(found >= 4.5, "{theme:?} : bouton principal = {found:.2}");
            }
            assert!(style.text_styles[&egui::TextStyle::Small].size >= 12.0);
        }
    }

    /// La famille du demi-gras survit à l'arrivée des polices de repli, et existe sans police :
    /// une famille inconnue fait paniquer egui au texte suivant.
    #[test]
    fn the_strong_family_is_always_there() {
        let strong = egui::FontFamily::Name(STRONG_FAMILY.into());
        let regular = || (vec![1], Some(vec![2]));
        for (interface, first) in [
            (Some(regular()), Some(STRONG_FONT)),
            (Some((vec![1], None)), Some(UI_FONT)),
            (None, None),
        ] {
            for fallbacks in [Vec::new(), vec![(FALLBACK_FONT, vec![3])]] {
                let more = fallbacks.len();
                let fonts = definitions(interface.clone(), fallbacks);
                let family = &fonts.families[&strong];
                assert!(!family.is_empty());
                if let Some(first) = first {
                    assert_eq!(family[0], first);
                }
                let last = family.last().map(String::as_str);
                assert_eq!(last == Some(FALLBACK_FONT), more == 1);
                assert!(family.iter().all(|it| fonts.font_data.contains_key(it)));
            }
        }
        // Installé, le demi-gras est une autre police ; sans installation, rien ne panique.
        let bare = egui::Context::default();
        assert_eq!(
            strong_font(&bare, 14.0).family,
            egui::FontFamily::Proportional
        );
        install(&bare);
        assert_eq!(strong_font(&bare, 14.0).family, strong);
        let input = egui::RawInput::default;
        for _ in 0..2 {
            bare.run_ui(input(), |ui| {
                let font = strong_font(ui.ctx(), 14.0);
                ui.label(egui::RichText::new("Claire").font(font));
            })
            .drop_without_applying_deltas();
        }
    }

    #[test]
    fn the_former_colours_fail_the_same_measure() {
        // Le contrôle négatif : le texte faible d'egui, qu'on avait avant, et la touche à 0,7.
        for (visuals, expected) in [
            (egui::Visuals::light(), 2.89),
            (egui::Visuals::dark(), 2.70),
        ] {
            let found = ratio(visuals.weak_text_color(), visuals.panel_fill);
            assert!((found - expected).abs() < 0.15, "{found:.2} ≠ {expected}");
        }
        for (dark, accent) in [(false, ACCENT_LIGHT), (true, ACCENT_DARK)] {
            assert!(ratio(on_accent(dark).gamma_multiply(0.7), accent) < 4.5);
        }
    }
}
