//! Une ligne de la liste, et ce qu'on peut lui demander.

use mailapi::dto;

use super::dates::list_date;
use super::{
    COLUMN_GAP, DATE_COLUMN, MARK_GAP, ROW_ACTION, ROW_PAD, SELECTION_BAR, SENDER_MAX, SENDER_MIN,
    SENDER_SHARE, UNREAD_DOT, UNREAD_KEY,
};
use crate::theme::{self, ROW_HEIGHT};

/// Une ligne de liste. Rend vrai si elle vient d'être activée.
///
/// ## Des colonnes posées à la main, et le fond peint après
///
/// La version précédente était une rangée de widgets : la date en `selectable_label`, le reste en
/// étiquettes. Deux défauts en sortaient. **Seule la date se surlignait** quand la ligne était
/// choisie — un rectangle d'accent de quarante points au bout d'une ligne de huit cents. Et le
/// sujet, coupé à la largeur disponible, prenait toute la place : les marques de droite étaient
/// dessinées au-delà, par-dessus rien.
///
/// Les colonnes sont maintenant des rectangles calculés, de droite à gauche pour les marques et
/// de gauche à droite pour le reste, et le sujet prend **ce qui reste entre les deux**. Le fond
/// est réservé d'abord et peint ensuite (`Shape::Noop` puis `set`), parce qu'il dépend du survol,
/// qui ne se sait qu'une fois la ligne enregistrée — et qu'il doit être dessiné sous le texte.
///
/// ## La ligne entière est cliquable
///
/// Signalé le 2026-09-08 à la première utilisation réelle : seule la date recevait les clics.
/// `interact` sur le rectangle entier, **après** les cellules, le met au-dessus d'elles ; les
/// étiquettes ne sont pas sélectionnables et ne prennent pas le clic.
///
/// ## Un geste au survol, et un seul
///
/// Quand la ligne est survolée, un bouton apparaît à droite : marquer lu ou non lu, sans ouvrir.
/// Seulement des gestes qui ne touchent que le drapeau `\Seen` — rien d'autre ne s'écrit côté
/// serveur. Et seulement quand la liste est un dossier (`can_mark`) : un résultat de recherche
/// n'a pas de dossier, et deviner lequel serait choisir à la place de l'utilisateur, la règle
/// de `open_message`.
///
/// Le bouton est enregistré **après** la ligne, donc au-dessus d'elle pour les clics ; sa place
/// est réservée **avant** les cellules, pour que le sujet ne passe pas dessous. Le survol se lit
/// sur le rectangle et pas sur la réponse de la ligne : quand le pointeur est sur le bouton, la
/// ligne n'est plus « survolée » au sens d'egui, et le bouton disparaîtrait sous la souris.
pub(super) fn row_widget(
    ui: &mut egui::Ui,
    row: &dto::Row,
    selected: bool,
    can_mark: bool,
) -> Option<RowAction> {
    let (id, rect) = ui.allocate_space(egui::vec2(ui.available_width(), ROW_HEIGHT));
    if !ui.is_rect_visible(rect) {
        return None;
    }
    let background = ui.painter().add(egui::Shape::Noop);
    let hovered = ui.rect_contains_pointer(rect);
    let strong = row.unread;
    let styled = |text: String, weak: bool| {
        let text = egui::RichText::new(text);
        match (strong, weak) {
            (true, _) => text.strong(),
            (false, true) => text.weak(),
            (false, false) => text,
        }
    };

    // Les marques, de droite à gauche : elles décident de la place qui reste au sujet.
    let mut right = rect.right() - ROW_PAD;
    let action = (can_mark && hovered).then(|| {
        let action = egui::Rect::from_min_max(
            egui::pos2(right - ROW_ACTION, rect.top() + 3.0),
            egui::pos2(right, rect.bottom() - 3.0),
        );
        right = action.left() - MARK_GAP;
        action
    });
    // La date au bout, là où on la cherche. Le geste du survol prend sa place.
    if action.is_none() {
        let date = styled(list_date(row.date), !selected);
        right = cell_from_right(ui, rect, right, date, None).min(rect.right() - DATE_COLUMN);
    }
    if row.flagged {
        right = cell_from_right(ui, rect, right, egui::RichText::new("★"), None);
    }
    if row.has_attachments {
        right = cell_from_right(ui, rect, right, egui::RichText::new("📎"), None);
    }
    // Un résultat que les mots n'ont pas trouvé se signale : sans la marque, il ressemble à une
    // erreur du moteur — « pourquoi celui-là ? ».
    if row.found_by == Some(dto::FoundBy::Meaning) {
        right = cell_from_right(
            ui,
            rect,
            right,
            {
                let mark = egui::RichText::new("≈ sens").small();
                if selected { mark } else { mark.weak() }
            },
            Some("Trouvé par le sens, pas par les mots cherchés."),
        );
    }

    let mut left = rect.left() + ROW_PAD;
    // Le point du non-lu : le gras seul se lit mal sur une liste dense, et c'est ce que le thème
    // promettait à l'accent depuis la phase 1.
    if row.unread {
        let center = egui::pos2(left + UNREAD_DOT / 2.0, rect.center().y);
        ui.painter()
            .circle_filled(center, 3.0, theme::accent(ui.ctx()));
    }
    left += UNREAD_DOT + COLUMN_GAP;
    let who = row
        .from_name
        .as_deref()
        .filter(|it| !it.trim().is_empty())
        .unwrap_or(&row.from);
    let sender = sender_column(rect.width());
    left = cell(ui, rect, left, sender, styled(who.to_owned(), false));
    cell(
        ui,
        rect,
        left,
        (right - COLUMN_GAP - left).max(0.0),
        styled(row.subject.clone(), false),
    );

    let response = ui.interact(rect, id, egui::Sense::click());
    let fill = if selected {
        Some(ui.visuals().selection.bg_fill)
    } else if hovered {
        Some(ui.visuals().widgets.hovered.weak_bg_fill)
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter().set(
            background,
            egui::Shape::rect_filled(rect, egui::CornerRadius::ZERO, fill),
        );
    }
    // Le fond de sélection se distingue peu du panneau : la barre d'accent le dit.
    if selected {
        let bar = egui::Rect::from_min_size(rect.min, egui::vec2(SELECTION_BAR, rect.height()));
        ui.painter()
            .rect_filled(bar, egui::CornerRadius::ZERO, theme::accent(ui.ctx()));
    }
    if let Some(action) = action
        && read_toggle(ui, id.with("lu"), action, row.unread).clicked()
    {
        return Some(RowAction::ToggleRead);
    }
    response.clicked().then_some(RowAction::Open)
}

/// Ce qu'une ligne de liste demande quand on clique dessus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowAction {
    /// La ligne : ouvrir le message.
    Open,
    /// Le bouton du survol : retourner le drapeau lu.
    ToggleRead,
}

/// Le bouton lu / non lu d'une ligne survolée.
///
/// **Dessiné, pas écrit.** Il montre ce que la ligne deviendra : le point plein du non-lu pour
/// une ligne lue, un cercle vide pour une ligne non lue. C'est le même point que la colonne de
/// gauche, donc on comprend le geste sans lire l'infobulle. Un glyphe de police aurait dépendu
/// de ce que la police embarquée contient.
pub(super) fn read_toggle(
    ui: &egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    unread: bool,
) -> egui::Response {
    let response = ui.interact(rect, id, egui::Sense::click());
    let visuals = ui.style().interact(&response);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let accent = theme::accent(ui.ctx());
    if unread {
        ui.painter().circle_stroke(
            rect.center(),
            3.0,
            egui::Stroke::new(1.0, visuals.fg_stroke.color),
        );
    } else {
        ui.painter().circle_filled(rect.center(), 3.0, accent);
    }
    response.on_hover_text(if unread {
        format!("Marquer lu — {}", UNREAD_KEY.symbol_or_name())
    } else {
        format!("Marquer non lu — {}", UNREAD_KEY.symbol_or_name())
    })
}

/// Une cellule de ligne, posée à `left` sur `width` points, texte coupé à sa largeur. Rend
/// l'abscisse de la cellule suivante.
pub(super) fn cell(
    ui: &mut egui::Ui,
    row: egui::Rect,
    left: f32,
    width: f32,
    text: egui::RichText,
) -> f32 {
    let rect = egui::Rect::from_min_size(
        egui::pos2(left, row.top()),
        egui::vec2(width.max(0.0), row.height()),
    );
    // Un enfant **qui n'avance pas le curseur** du parent : la ligne a déjà réservé sa place,
    // et `put` ou `scope_builder` la réserveraient une seconde fois.
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    child.add(egui::Label::new(text).truncate().selectable(false));
    left + width + COLUMN_GAP
}

/// Une marque posée contre `right`, à sa largeur naturelle. Rend le bord droit de la suivante.
pub(super) fn cell_from_right(
    ui: &mut egui::Ui,
    row: egui::Rect,
    right: f32,
    text: egui::RichText,
    hover: Option<&str>,
) -> f32 {
    let rect = egui::Rect::from_min_max(
        egui::pos2(row.left(), row.top()),
        egui::pos2(right, row.bottom()),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    let response = child.add(egui::Label::new(text).selectable(false));
    if let Some(hover) = hover {
        response.on_hover_text(hover);
    }
    child.min_rect().left() - MARK_GAP
}

/// La colonne de l'expéditeur suit la largeur de la liste : fixe, elle ne laissait presque rien
/// au sujet dans la fenêtre la plus étroite.
fn sender_column(width: f32) -> f32 {
    (width * SENDER_SHARE).clamp(SENDER_MIN, SENDER_MAX)
}
