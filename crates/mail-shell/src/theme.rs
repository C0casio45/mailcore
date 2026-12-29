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
    /// Un bouton survolé. Une ligne survolée a le sien, plus discret : [`row_ground`].
    hover: egui::Color32,
    /// Un bouton pressé : plus sombre que survolé dans les deux thèmes, il s'enfonce.
    press: egui::Color32,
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
    press: egui::Color32::from_rgb(0xBC, 0xBC, 0xBC),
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
    press: egui::Color32::from_rgb(0x24, 0x24, 0x24),
    rule: egui::Color32::from_rgb(0x3A, 0x3A, 0x3A),
    border: egui::Color32::from_rgb(0x75, 0x75, 0x75),
    text: egui::Color32::from_rgb(0xC8, 0xC8, 0xC8),
    // Et non #A0 : la touche d'un bouton est en faible sur #3C, où #A0 donnait 4,22.
    weak: egui::Color32::from_rgb(0xA8, 0xA8, 0xA8),
    selection: egui::Color32::from_rgb(0x27, 0x32, 0x3F),
};

/// La ligne de liste ou de colonne sous la souris, puis pressée ; et une entrée de menu choisie, qui
/// ne porte que son libellé. Une ligne choisie porte aussi l'accent et l'ambre, trop près du seuil
/// de lecture pour foncer davantage : voir [`paint_row`].
const ROW_LIGHT: [egui::Color32; 4] = [
    egui::Color32::from_rgb(0xEC, 0xEC, 0xEC),
    egui::Color32::from_rgb(0xDA, 0xDA, 0xDA),
    egui::Color32::from_rgb(0xCA, 0xD7, 0xE9),
    egui::Color32::from_rgb(0xB9, 0xCA, 0xE2),
];
const ROW_DARK: [egui::Color32; 4] = [
    egui::Color32::from_rgb(0x26, 0x26, 0x26),
    egui::Color32::from_rgb(0x33, 0x33, 0x33),
    egui::Color32::from_rgb(0x30, 0x3E, 0x4F),
    egui::Color32::from_rgb(0x3A, 0x4B, 0x60),
];

/// Le texte de l'interface, en points.
pub const BODY_SIZE: f32 = 14.0;

/// Le plus petit : une date, un compte, une adresse.
pub const SMALL_SIZE: f32 = 12.0;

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
            style.visuals.widgets.active.weak_bg_fill = greys.press;
            // La main dit « ça se clique » avant tout le reste.
            style.visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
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

/// Où en est la souris sur l'élément qui va se dessiner, d'après l'image d'avant. egui y mêle le
/// clavier : pour lui, un bouton qui a le focus est pressé.
pub fn pointer_state(ui: &egui::Ui) -> egui::widget_style::WidgetState {
    use egui::widget_style::WidgetState;
    match ui.ctx().read_response(ui.next_auto_id()) {
        Some(it) if it.is_pointer_button_down_on() => WidgetState::Active,
        Some(it) if it.hovered() => WidgetState::Hovered,
        _ => WidgetState::Inactive,
    }
}

/// [`pointer_state`], où le focus du clavier se montre comme un survol.
fn next_state(ui: &egui::Ui) -> egui::widget_style::WidgetState {
    let state = pointer_state(ui);
    let focused = ui.memory(|it| it.has_focus(ui.next_auto_id()));
    if focused && state == egui::widget_style::WidgetState::Inactive {
        egui::widget_style::WidgetState::Hovered
    } else {
        state
    }
}

/// Un bouton qui a le focus dès que sa question s'ouvre : bordé de l'accent, il répond encore à la
/// souris. Laissé à egui, il aurait l'air pressé tout du long.
pub fn by_default(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.scope(|ui| {
        let edge = egui::Stroke::new(1.0, accent(ui.ctx()));
        let state = pointer_state(ui);
        let widgets = &mut ui.visuals_mut().widgets;
        widgets.active.weak_bg_fill = widgets.state(state).weak_bg_fill;
        widgets.active.bg_stroke = edge;
        ui.button(text)
    })
    .inner
}

/// Un bouton qui peut être celui qu'on a choisi. Choisi, egui lui donne un fond fixe : il répond
/// ici comme une ligne choisie.
pub fn marked(ui: &mut egui::Ui, button: egui::Button<'_>, chosen: bool) -> egui::Response {
    use egui::widget_style::WidgetState::{Active, Hovered};
    let button = button.selected(chosen);
    let state = pointer_state(ui);
    if !chosen || !matches!(state, Active | Hovered) {
        return ui.add(button);
    }
    let rows = if ui.visuals().dark_mode {
        ROW_DARK
    } else {
        ROW_LIGHT
    };
    let fill = rows[if state == Active { 3 } else { 2 }];
    // egui écrit le libellé dans l'accent, qui ne se lit plus assez sur ces fonds.
    let ink = ui.visuals().strong_text_color();
    let accent = std::mem::replace(&mut ui.visuals_mut().selection.stroke.color, ink);
    let response = ui.add(button.fill(fill));
    ui.visuals_mut().selection.stroke.color = accent;
    response
}

/// Le menu qu'ouvre ce bouton. egui y retire tout bord : l'entrée qui a le focus du clavier ne
/// se voyait plus.
pub fn menu(button: &egui::Response) -> egui::Popup<'_> {
    egui::Popup::menu(button).style(|style: &mut egui::Style| {
        egui::containers::menu::menu_style(style);
        let accent = style.visuals.hyperlink_color;
        style.visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, accent);
    })
}

/// Une entrée d'une liste, choisie ou non.
pub fn entry<'a>(
    ui: &mut egui::Ui,
    chosen: bool,
    label: impl egui::IntoAtoms<'a>,
) -> egui::Response {
    marked(ui, egui::Button::selectable(chosen, label), chosen)
}

/// [`entry`], pour cette valeur : la choisir l'écrit.
pub fn entry_for<'a, T: PartialEq>(
    ui: &mut egui::Ui,
    current: &mut T,
    value: T,
    label: impl egui::IntoAtoms<'a>,
) {
    if entry(ui, *current == value, label).clicked() {
        *current = value;
    }
}

/// Une liste déroulante, et la main dessus.
pub fn drop_list(
    ui: &mut egui::Ui,
    list: egui::ComboBox,
    body: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let shown = list.show_ui(ui, body);
    // Ouverte, elle a un fond fixe chez egui, et un clic la referme encore.
    if shown.inner.is_some() {
        let button = &shown.response;
        if button.is_pointer_button_down_on() {
            veil(ui, button.rect, 0.14);
        } else if button.hovered() {
            veil(ui, button.rect, 0.07);
        }
    }
    shown
        .response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Un voile sur ce qui est déjà peint, là où egui ne laisse pas choisir le fond.
fn veil(ui: &egui::Ui, rect: egui::Rect, strength: f32) {
    let ink = ui.visuals().strong_text_color().gamma_multiply(strength);
    ui.painter().rect_filled(rect, 0, ink);
}

/// Un titre qui se déplie. La main dessus, et un voile quand on le presse.
pub fn fold(ui: &mut egui::Ui, header: egui::CollapsingHeader, body: impl FnOnce(&mut egui::Ui)) {
    let title = header.show(ui, body).header_response;
    if title.is_pointer_button_down_on() {
        veil(ui, title.rect, 0.14);
    }
    let _ = title.on_hover_cursor(egui::CursorIcon::PointingHand);
}

/// Un geste sans fond : il se souligne sous la souris, et fonce quand on le presse. Sans fond à
/// changer, un bouton d'egui de couleur fixe ne répondait rien.
#[must_use]
pub struct Bare {
    text: egui::RichText,
    ink: egui::Color32,
}

impl egui::Widget for Bare {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        use egui::widget_style::WidgetState::{Active, Hovered};
        let state = next_state(ui);
        let ink = if state == Active {
            ui.visuals().strong_text_color()
        } else {
            self.ink
        };
        let mut text = self.text.color(ink);
        if matches!(state, Active | Hovered) {
            text = text.underline();
        }
        let response = ui.add(egui::Button::new(text).frame(false));
        // Foncer un texte déjà sombre ne se voit pas.
        if state == Active {
            veil(ui, response.rect, 0.14);
        }
        response
    }
}

/// Un geste sans fond : il se lit comme un lien.
pub fn link(ui: &egui::Ui, text: &str) -> Bare {
    let ink = accent(ui.ctx());
    Bare {
        text: egui::RichText::new(text.to_owned()),
        ink,
    }
}

/// Un geste sans fond et discret, dans la couleur du texte.
pub fn quiet(ui: &egui::Ui, text: impl Into<egui::RichText>, weak: bool) -> Bare {
    let ink = if weak {
        ui.visuals().weak_text_color()
    } else {
        ui.visuals().text_color()
    };
    Bare {
        text: text.into(),
        ink,
    }
}

/// Le bouton du geste principal d'un écran : plein, dans l'accent. Un seul par écran, sinon il ne
/// désigne plus rien.
#[must_use]
pub struct Primary {
    text: String,
    full: bool,
}

impl Primary {
    /// Plein seulement si `full` : sinon un bouton comme les autres.
    pub fn only_if(self, full: bool) -> Self {
        Self { full, ..self }
    }
}

impl egui::Widget for Primary {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        if !self.full {
            return ui.button(self.text);
        }
        let ink = on_accent(ui.visuals().dark_mode);
        let fill = primary_fill(ui.ctx(), next_state(ui));
        ui.add(egui::Button::new(egui::RichText::new(self.text).color(ink)).fill(fill))
    }
}

/// Voir [`Primary`].
pub fn primary(text: &str) -> Primary {
    Primary {
        text: text.to_owned(),
        full: true,
    }
}

/// L'accent, décalé sous la souris puis pressé.
fn primary_fill(ctx: &egui::Context, state: egui::widget_style::WidgetState) -> egui::Color32 {
    let rgb = egui::Color32::from_rgb;
    match state {
        egui::widget_style::WidgetState::Active => {
            pick(ctx, rgb(0x0F, 0x3A, 0x75), rgb(0x4A, 0x88, 0xE0))
        }
        egui::widget_style::WidgetState::Hovered => {
            pick(ctx, rgb(0x16, 0x4C, 0x96), rgb(0x8F, 0xBF, 0xFF))
        }
        _ => accent(ctx),
    }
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

/// Les cases qui suivent dans ce `Ui` se voient : le fond d'un champ, et son bord, qui passe à
/// l'accent sous la souris.
pub fn boxed(ui: &mut egui::Ui) {
    let (rest, over) = (border(ui.ctx()), accent(ui.ctx()));
    let visuals = ui.visuals_mut();
    let (fill, press) = (
        visuals.extreme_bg_color,
        visuals.widgets.active.weak_bg_fill,
    );
    let widgets = &mut visuals.widgets;
    for (it, fill, edge) in [
        (&mut widgets.inactive, fill, rest),
        (&mut widgets.hovered, fill, over),
        (&mut widgets.active, press, over),
    ] {
        it.bg_fill = fill;
        it.bg_stroke = egui::Stroke::new(1.0, edge);
    }
}

/// Une case à cocher.
pub fn check(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
    ui.scope(|ui| {
        boxed(ui);
        ui.checkbox(on, label)
    })
    .inner
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Le fond d'une ligne de liste ou de colonne : choisie, sous la souris, pressée. Une ligne
/// choisie répond aussi : elle se clique encore.
pub fn row_ground(
    ctx: &egui::Context,
    chosen: bool,
    hovered: bool,
    pressed: bool,
) -> Option<egui::Color32> {
    let rows = if ctx.theme() == egui::Theme::Dark {
        ROW_DARK
    } else {
        ROW_LIGHT
    };
    match (chosen, pressed, hovered) {
        (true, true, _) => Some(rows[2]),
        (true, ..) => Some(ctx.global_style().visuals.selection.bg_fill),
        (false, true, _) => Some(rows[1]),
        (false, false, true) => Some(rows[0]),
        (false, false, false) => None,
    }
}

/// Le fond d'une ligne, et le bord qui dit la souris sur celle qu'on a déjà choisie.
pub fn paint_row(ui: &egui::Ui, rect: egui::Rect, chosen: bool, hovered: bool, pressed: bool) {
    if let Some(ground) = row_ground(ui.ctx(), chosen, hovered, pressed) {
        ui.painter().rect_filled(rect, 0, ground);
    }
    if chosen && hovered {
        let edge = egui::Stroke::new(1.0, border(ui.ctx()));
        ui.painter()
            .rect_stroke(rect, 0, edge, egui::StrokeKind::Inside);
    }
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
#[allow(clippy::unwrap_used)]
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
                ("survol", row_ground(&ctx, false, true, false).unwrap()),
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
            // Pressé, le temps d'un clic : lisible, sans aller jusqu'à AA pour les couleurs.
            let rows = if theme == egui::Theme::Dark {
                ROW_DARK
            } else {
                ROW_LIGHT
            };
            let button = visuals.widgets.active.weak_bg_fill;
            for (ground_name, ground, texts) in [
                ("ligne pressée", rows[1], &texts[..]),
                ("ligne choisie pressée", rows[2], &texts[..]),
                ("bouton pressé", button, &texts[..3]),
            ] {
                for (text_name, text) in texts {
                    let found = ratio(*text, ground);
                    assert!(
                        found >= 3.5,
                        "{theme:?} : {text_name} sur {ground_name} = {found:.2}"
                    );
                }
            }
            // Une entrée choisie ne porte que son libellé et une adresse en faible.
            for (_, text) in &texts[..3] {
                let found = ratio(*text, rows[2]);
                assert!(found >= 4.5, "{theme:?} : entrée survolée = {found:.2}");
            }
            // Le bouton principal, dans ses trois états.
            for state in [
                egui::widget_style::WidgetState::Inactive,
                egui::widget_style::WidgetState::Hovered,
                egui::widget_style::WidgetState::Active,
            ] {
                let label = on_accent(theme == egui::Theme::Dark);
                let found = ratio(label, primary_fill(&ctx, state));
                assert!(found >= 4.5, "{theme:?} : principal {state:?} = {found:.2}");
            }
            let down = visuals.widgets.active.weak_bg_fill;
            let found = ratio(visuals.widgets.active.fg_stroke.color, down);
            assert!(found >= 4.5, "{theme:?} : bouton pressé = {found:.2}");
            // Un bouton survolé ne porte que son libellé et sa touche.
            for text in [
                visuals.widgets.hovered.fg_stroke.color,
                visuals.weak_text_color(),
                visuals.strong_text_color(),
            ] {
                let found = ratio(text, visuals.widgets.hovered.weak_bg_fill);
                assert!(found >= 4.5, "{theme:?} : bouton survolé = {found:.2}");
            }
            assert!(style.text_styles[&egui::TextStyle::Small].size >= 12.0);
        }
    }

    /// Un changement qu'on ne voit pas ne répond pas. La clarté perçue (L* de la CIE) doit bouger
    /// d'au moins trois points d'un état à l'autre ; un œil en distingue un ou deux côte à côte.
    #[test]
    fn every_answer_to_the_mouse_can_be_seen() {
        let light = |it: egui::Color32| {
            let y = luminance(over(it, egui::Color32::BLACK));
            if y > 0.008_856 {
                116.0 * y.cbrt() - 16.0
            } else {
                903.3 * y
            }
        };
        let ctx = egui::Context::default();
        dense(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            let visuals = ctx.style_of(theme).visuals.clone();
            let widgets = &visuals.widgets;
            let row = |chosen, over, down| {
                row_ground(&ctx, chosen, over, down).unwrap_or(visuals.panel_fill)
            };
            let entries = if theme == egui::Theme::Dark {
                ROW_DARK
            } else {
                ROW_LIGHT
            };
            // La ligne choisie répond par un bord au survol, et par son fond à l'appui.
            let gap = (light(row(true, true, false)) - light(row(true, true, true))).abs();
            assert!(
                gap >= 3.0,
                "{theme:?} : appui d'une ligne choisie = {gap:.1}"
            );
            let main = |state| primary_fill(&ctx, state);
            for (name, [rest, over, down]) in [
                (
                    "bouton",
                    [&widgets.inactive, &widgets.hovered, &widgets.active]
                        .map(|it| it.weak_bg_fill),
                ),
                (
                    "principal",
                    [
                        main(egui::widget_style::WidgetState::Inactive),
                        main(egui::widget_style::WidgetState::Hovered),
                        main(egui::widget_style::WidgetState::Active),
                    ],
                ),
                (
                    "ligne",
                    [
                        row(false, false, false),
                        row(false, true, false),
                        row(false, true, true),
                    ],
                ),
                (
                    "entrée choisie",
                    [visuals.selection.bg_fill, entries[2], entries[3]],
                ),
            ] {
                for (what, one, other) in [("survol", rest, over), ("appui", over, down)] {
                    let gap = (light(one) - light(other)).abs();
                    assert!(gap >= 3.0, "{theme:?} : {what} d'un {name} = {gap:.1}");
                }
            }
        }
    }

    /// Un écran d'essai dans un thème, et la souris posée où on veut.
    fn painted(
        theme: egui::Theme,
        draw: impl FnMut(&mut egui::Ui),
    ) -> crate::feedback::Probe<impl FnMut(&mut egui::Ui)> {
        crate::feedback::Probe::new(theme, egui::vec2(400.0, 300.0), draw)
    }

    /// L'entrée choisie d'une liste se lit sous la souris et pressée, telle qu'elle est peinte.
    #[test]
    fn a_chosen_entry_reads_in_every_state() {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let measured = |ours: bool| {
                let mut probe = painted(theme, move |ui: &mut egui::Ui| {
                    if ours {
                        entry(ui, true, "choisie");
                    } else {
                        // Avant : le même fond, et le libellé laissé dans l'accent.
                        let rows = [ROW_LIGHT, ROW_DARK][usize::from(ui.visuals().dark_mode)];
                        let button = egui::Button::selectable(true, "choisie");
                        ui.add(match pointer_state(ui) {
                            egui::widget_style::WidgetState::Hovered => button.fill(rows[2]),
                            egui::widget_style::WidgetState::Active => button.fill(rows[3]),
                            _ => button,
                        });
                    }
                });
                let rect = probe.button("choisie");
                let spot = rect.center();
                let press = crate::settle::tests::mouse(spot, true);
                [
                    vec![egui::Event::PointerGone],
                    vec![egui::Event::PointerMoved(spot)],
                    press,
                ]
                .map(|events| probe.look(rect, events).0.reads("choisie"))
            };
            let found = measured(true);
            assert!(found.iter().all(|it| *it >= 4.5), "{theme:?} : {found:.2?}");
            // Le contrôle : la même mesure refuse ce qu'on avait.
            let found = measured(false);
            assert!(found[1] < 4.5 && found[2] < 4.5, "{theme:?} : {found:.2?}");
        }
    }

    /// Dans un menu et dans une liste, l'entrée qui a le focus du clavier se voit : trois pour un
    /// contre le fond du menu, ce que WCAG demande à ce qui n'est pas du texte.
    #[test]
    fn the_keyboard_is_seen_in_a_menu() {
        #[derive(Clone, Copy, PartialEq)]
        enum Kind {
            Ours,
            Egui,
            List,
        }
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let measured = |kind: Kind| {
                let mut probe = painted(theme, move |ui: &mut egui::Ui| {
                    let body = |ui: &mut egui::Ui| {
                        let _ = ui.button("Premier");
                        let _ = ui.button("Second");
                    };
                    let list = egui::ComboBox::from_id_salt("liste").selected_text("Plus");
                    if kind == Kind::List {
                        drop_list(ui, list, body);
                        return;
                    }
                    let more = ui.button("Plus");
                    if kind == Kind::Ours {
                        menu(&more).show(body);
                    } else {
                        egui::Popup::menu(&more).show(body);
                    }
                });
                probe.click("Plus");
                let (first, second) = (probe.button("Premier"), probe.button("Second"));
                probe.focus("Second");
                let around = probe.look(first, Vec::new()).0.grounds[0].1;
                let shown = probe.look(second, Vec::new()).0;
                (shown.stands_out(around), shown.reads("Second"))
            };
            for kind in [Kind::Ours, Kind::List] {
                let (seen, read) = measured(kind);
                assert!(
                    seen >= 3.0 && read >= 4.5,
                    "{theme:?} : {seen:.2}, {read:.2}"
                );
            }
            // Le contrôle : le menu d'egui, qu'on avait.
            let (seen, _) = measured(Kind::Egui);
            assert!(seen < 3.0, "{theme:?} : {seen:.2}");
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
        // Le contrôle négatif : le texte faible d'egui, qu'on avait avant.
        for (visuals, expected) in [
            (egui::Visuals::light(), 2.89),
            (egui::Visuals::dark(), 2.70),
        ] {
            let found = ratio(visuals.weak_text_color(), visuals.panel_fill);
            assert!((found - expected).abs() < 0.15, "{found:.2} ≠ {expected}");
        }
    }
}
