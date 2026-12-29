//! Une ligne de la liste, et ce qu'on peut lui demander.

use mailapi::dto;

use super::UNREAD_KEY;
use super::dates::{list_date, result_date};
use crate::theme;

/// Les colonnes, en points, de gauche à droite : la marque du non-lu, l'expéditeur, le sujet qui
/// prend le reste, le trombone, le compte, la date. **Fixes** : quand un message s'ouvre, seul le
/// bord droit de la liste recule, et l'œil retrouve chaque nom à sa place.
pub(super) const MARK: f32 = 28.0;
const SENDER: f32 = 164.0;
/// Le compte : « Association » y tient. Un nom plus long élargit la colonne, jusqu'à la borne.
const ACCOUNT: f32 = 78.0;
const ACCOUNT_MOST: f32 = 116.0;
/// Dans une recherche, le dossier suit : « Association, Indésirables ».
const PLACE_MOST: f32 = 172.0;
const DATE: f32 = 52.0;
/// « 30 sept. 2023 », dans une recherche.
const WHOLE_DATE: f32 = 90.0;
/// Le blanc entre deux colonnes, et au bout de la ligne.
const GAP: f32 = 12.0;
/// Au-delà, le sujet s'éloigne trop de sa date pour qu'on suive la ligne des yeux.
pub(super) const WIDEST: f32 = 900.0;

/// La ligne de base du texte, sous le milieu d'une ligne : la moitié d'une capitale, ce qui centre
/// à l'œil le texte de 12 comme celui de 14.
const BASELINE: f32 = 5.0;

/// La barre d'accent d'une ligne choisie : son fond se distingue peu du panneau.
pub(super) const SELECTION_BAR: f32 = 2.0;
/// Le bouton lu / non lu d'une ligne survolée.
const ACTION: f32 = 26.0;
const CLIP: f32 = 14.0;

/// La place du compte quand le plus long de leurs noms mesure tant.
pub(super) fn account_room(widest: f32) -> f32 {
    (widest.ceil() + GAP + 4.0).clamp(ACCOUNT, ACCOUNT_MOST)
}

/// La même, quand elle dit aussi le dossier.
pub(super) fn place_room(widest: f32) -> f32 {
    (widest.ceil() + GAP + 4.0).clamp(ACCOUNT, PLACE_MOST)
}

/// Ce que la liste sait d'une ligne, et que la ligne ne sait pas.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Around<'a> {
    pub selected: bool,
    /// Choisie avec d'autres : une coche, à la place du point.
    pub picked: bool,
    /// Le dossier est connu : le drapeau lu peut se retourner d'ici.
    pub can_mark: bool,
    /// La date dit son année entière : une recherche mêle les années.
    pub whole_date: bool,
    /// On ne sait pas si elle est lue : une recherche ne le dit pas, et rend tout « non lu ».
    pub read_unknown: bool,
    /// Le compte. `Some("")` garde la colonne quand il n'est pas connu ; `None` la retire.
    pub account: Option<&'a str>,
    /// La largeur de sa colonne : voir [`account_room`].
    pub account_room: f32,
    /// La ligne se prend avec Tab.
    pub reachable: bool,
    /// Les mots cherchés, en minuscules : ils se voient dans l'objet.
    pub words: &'a [String],
}

/// Ce qu'une ligne demande quand on clique dessus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowAction {
    /// La ligne : ouvrir le message.
    Open,
    /// Le bouton du survol : retourner le drapeau lu.
    ToggleRead,
}

/// La ligne telle qu'un lecteur d'écran la dit : ce qui la distingue d'abord.
fn spoken(row: &dto::Row, unread: bool, account: Option<&str>, date: &str) -> String {
    let mut out = String::new();
    if unread {
        out.push_str("Non lu, ");
    }
    out.push_str(row.sender());
    out.push_str(", ");
    out.push_str(if row.subject.trim().is_empty() {
        "sans objet"
    } else {
        &row.subject
    });
    out.push_str(", ");
    out.push_str(date);
    if row.has_attachments {
        out.push_str(", pièce jointe");
    }
    if row.flagged {
        out.push_str(", suivi");
    }
    if let Some(account) = account.filter(|it| !it.is_empty()) {
        out.push_str(", ");
        out.push_str(account);
    }
    out
}

/// Une ligne de liste, dans la place que la liste lui donne.
///
/// ## Peinte, et pas composée
///
/// Une ligne n'est qu'un seul élément : cliquable partout, et annoncé d'un bloc par un lecteur
/// d'écran. Une étiquette par colonne en faisait cinq, dont aucun ne disait la phrase entière.
///
/// ## Un geste au survol, et un seul
///
/// Marquer lu ou non lu, sans ouvrir, à la place de la date. Seulement quand la liste est un
/// dossier (`can_mark`) : un résultat de recherche n'a pas de dossier, et deviner lequel serait
/// choisir à la place de l'utilisateur. Le bouton est enregistré **après** la ligne, donc
/// au-dessus d'elle pour les clics, et le survol se lit sur le rectangle : la ligne n'est plus
/// « survolée » au sens d'egui quand le pointeur est sur le bouton, qui disparaîtrait sous la
/// souris.
///
/// La place des gestes à venir — choisir, déplacer — est la même : à gauche dans la marque, à
/// droite au survol.
pub(super) fn row_widget(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    row: &dto::Row,
    around: Around<'_>,
) -> (egui::Response, Option<RowAction>) {
    let row = &*short(row);
    let id = ui.id().with(("ligne", row.id));
    let sense = if around.reachable {
        egui::Sense::click()
    } else {
        egui::Sense::CLICK
    };
    let response = ui.interact(rect, id, sense);
    let (date, date_room) = if around.whole_date {
        (result_date(row.date), WHOLE_DATE)
    } else {
        (list_date(row.date), DATE)
    };
    let unread = row.unread && !around.read_unknown;
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            true,
            around.selected || around.picked,
            spoken(row, unread, around.account, &date),
        )
    });

    let hovered = ui.rect_contains_pointer(rect);
    let visuals = ui.visuals();
    let (text, weak, strong) = (
        visuals.widgets.noninteractive.fg_stroke.color,
        visuals.weak_text_color(),
        visuals.strong_text_color(),
    );
    let accent = theme::accent(ui.ctx());
    let lit = around.selected || around.picked;
    let down = response.is_pointer_button_down_on();
    theme::paint_row(ui, rect, lit, hovered, down);
    if lit {
        let bar = egui::Rect::from_min_size(rect.min, egui::vec2(SELECTION_BAR, rect.height()));
        ui.painter()
            .rect_filled(bar, egui::CornerRadius::ZERO, accent);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            egui::Stroke::new(1.0, accent),
            egui::StrokeKind::Inside,
        );
    }

    // Le gris sur le fond de sélection se lit moins bien : les détails y passent en texte.
    let aside = if lit { text } else { weak };
    let main = if unread { strong } else { text };
    let small = egui::FontId::proportional(theme::SMALL_SIZE);
    let body = egui::FontId::proportional(theme::BODY_SIZE);

    // De droite à gauche : ces colonnes décident de la place qui reste au sujet.
    let mut right = rect.right() - GAP;
    let action = (around.can_mark && hovered).then(|| {
        egui::Rect::from_min_max(
            egui::pos2(right - ACTION, rect.top() + 4.0),
            egui::pos2(right, rect.bottom() - 4.0),
        )
    });
    if action.is_none() {
        let date = ui.painter().layout_no_wrap(date, small.clone(), aside);
        put(ui, rect, right - date.size().x, date, aside);
    }
    right -= date_room;
    if let Some(account) = around.account {
        let room = around.account_room.max(ACCOUNT);
        right -= room - GAP;
        let shown = cut(ui, account, small, aside, room - GAP - 4.0);
        put(ui, rect, right, shown, aside);
        right -= GAP;
    } else {
        right -= GAP;
    }
    if row.has_attachments {
        right -= CLIP;
        paper_clip(
            ui.painter(),
            egui::Rect::from_center_size(
                egui::pos2(right + CLIP / 2.0, rect.center().y),
                egui::Vec2::splat(CLIP),
            ),
            aside,
        );
        right -= 8.0;
    }
    if row.flagged {
        let star = ui
            .painter()
            .layout_no_wrap("★".to_owned(), body.clone(), main);
        right -= star.size().x;
        put(ui, rect, right, star, main);
        right -= 8.0;
    }

    // Le point du non-lu : le demi-gras seul se lit mal sur une liste dense.
    let center = egui::pos2(rect.left() + MARK / 2.0, rect.center().y);
    if around.picked {
        super::picking::tick(ui.painter(), center, accent);
    } else if unread {
        ui.painter().circle_filled(center, 3.5, accent);
    }
    let left = rect.left() + MARK;
    let who = if unread {
        theme::strong_font(ui.ctx(), theme::BODY_SIZE)
    } else {
        body.clone()
    };
    let who = cut(ui, row.sender(), who, main, SENDER - GAP);
    let subject_left = left + SENDER;
    let mut subject =
        egui::text::LayoutJob::simple_singleline(row.subject.clone(), body.clone(), main);
    let found = around
        .words
        .iter()
        .filter_map(|word| whereabouts(&row.subject, word))
        .min_by_key(|it| it.start);
    if let Some(found) = found {
        let bold = theme::strong_font(ui.ctx(), theme::BODY_SIZE);
        subject = marked(&row.subject, found, (body, main), (bold, accent));
    }
    subject.wrap = egui::text::TextWrapping::truncate_at_width((right - subject_left).max(0.0));
    let subject = ui.painter().layout_job(subject);
    let elided = who.elided || subject.elided;
    put(ui, rect, left, who, main);
    put(ui, rect, subject_left, subject, main);

    if let Some(action) = action
        && read_toggle(ui, id.with("lu"), action, row.unread).clicked()
    {
        return (response, Some(RowAction::ToggleRead));
    }
    let clicked = response.clicked().then_some(RowAction::Open);
    // Seulement quand il manque quelque chose à l'écran.
    let response = if elided {
        response.on_hover_text(format!("{}\n{}", row.sender(), row.subject))
    } else {
        response
    };
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    (response, clicked)
}

/// Ce qu'on met en page d'un texte écrit par l'expéditeur, au plus. Une ligne d'écran en montre deux
/// cents ; un sujet d'un mégaoctet coûtait un quart de seconde à la première image.
pub(super) const LONGEST: usize = 2_000;

/// Le début d'un texte, et « … » s'il en manque.
pub(super) fn start(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    match text.char_indices().nth(max) {
        None => text.into(),
        Some((at, _)) => format!("{}…", &text[..at]).into(),
    }
}

/// Le début d'un texte qui peut porter des fins de ligne, comme le lieu d'un rendez-vous, sur `lines`
/// lignes au plus : deux mille lignes d'un signe tiennent dans [`LONGEST`], et repousseraient le corps du
/// message hors de l'écran. « … » dit la coupe.
pub(super) fn brief(text: &str, lines: usize) -> std::borrow::Cow<'_, str> {
    let kept = start(text.trim(), LONGEST);
    let cut = kept.match_indices('\n').nth(lines.saturating_sub(1));
    match cut.map(|it| it.0) {
        None => kept,
        Some(at) => format!("{}…", kept[..at].trim_end()).into(),
    }
}

/// La même ligne, ses textes ramenés à ce qui peut se voir. Le sujet entier se lit dans la source du
/// message.
pub(super) fn short(row: &dto::Row) -> std::borrow::Cow<'_, dto::Row> {
    use std::borrow::Cow;
    let name = row.from_name.as_deref().unwrap_or_default();
    // En octets : jamais moins que de caractères.
    if row.subject.len().max(row.from.len()).max(name.len()) <= LONGEST {
        return Cow::Borrowed(row);
    }
    Cow::Owned(dto::Row {
        subject: start(&row.subject, LONGEST).into_owned(),
        from: start(&row.from, LONGEST).into_owned(),
        from_name: row
            .from_name
            .as_deref()
            .map(|it| start(it, LONGEST).into_owned()),
        folder: row.folder,
        found_by: row.found_by,
        ..*row
    })
}

/// Où ce mot commence et finit dans un texte, sans égard à la casse. En octets du texte
/// d'origine : une minuscule n'a pas toujours la longueur de sa majuscule.
fn whereabouts(text: &str, word: &str) -> Option<std::ops::Range<usize>> {
    if word.is_empty() {
        return None;
    }
    text.char_indices().find_map(|(start, _)| {
        let mut left = word;
        for (at, char) in text[start..].char_indices() {
            for lower in char.to_lowercase() {
                left = left.strip_prefix(lower)?;
            }
            if left.is_empty() {
                return Some(start..start + at + char.len_utf8());
            }
        }
        None
    })
}

type Look = (egui::FontId, egui::Color32);

fn marked(
    text: &str,
    found: std::ops::Range<usize>,
    plain: Look,
    strong: Look,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let format = |(font, color): &Look| egui::TextFormat::simple(font.clone(), *color);
    job.append(&text[..found.start], 0.0, format(&plain));
    job.append(&text[found.clone()], 0.0, format(&strong));
    job.append(&text[found.end..], 0.0, format(&plain));
    job.break_on_newline = false;
    job
}

/// Un texte sur une ligne, coupé à `width`.
pub(super) fn cut(
    ui: &egui::Ui,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    ui.painter().layout_job(job)
}

/// Pose un texte à `left`, au milieu de la hauteur de la ligne.
pub(super) fn put(
    ui: &egui::Ui,
    row: egui::Rect,
    left: f32,
    text: std::sync::Arc<egui::Galley>,
    color: egui::Color32,
) {
    // **Une seule ligne de base**, quelle que soit la taille : centrés chacun pour soi, le sujet
    // et la date ne se posaient pas à la même hauteur.
    let base = text
        .rows
        .first()
        .and_then(|it| Some(it.pos.y + it.glyphs.first()?.pos.y));
    let top = base.map_or(row.center().y - text.size().y / 2.0, |base| {
        row.center().y + BASELINE - base
    });
    ui.painter().galley(egui::pos2(left, top), text, color);
}

/// Le trombone, tracé : un signe de police le montrait en couleur ici et en carré là.
fn paper_clip(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    // Sur une grille de 15 : trois boucles d'un demi-tour chacune, reliées par des droites.
    let mut points = vec![egui::pos2(12.5, 7.0)];
    for (x, y, radius, from) in [
        (5.35, 9.85, 3.04, 45.0_f32),
        (10.25, 3.65, 2.05, 225.0),
        (5.55, 9.75, 1.06, 45.0),
    ] {
        points.extend((0_u8..=8).map(|step| {
            let angle = (from + 22.5 * f32::from(step)).to_radians();
            egui::pos2(x + radius * angle.cos(), y + radius * angle.sin())
        }));
    }
    points.push(egui::pos2(9.5, 4.4));
    let scale = rect.width() / 15.0;
    let points = points
        .into_iter()
        .map(|it| rect.min + it.to_vec2() * scale)
        .collect();
    painter.line(points, egui::Stroke::new(1.2, color));
}

/// Le bouton lu / non lu d'une ligne survolée.
///
/// **Dessiné, pas écrit.** Il montre ce que la ligne deviendra : le point plein du non-lu pour
/// une ligne lue, un cercle vide pour une ligne non lue. C'est le même point que la colonne de
/// gauche, donc on comprend le geste sans lire l'infobulle.
pub(super) fn read_toggle(
    ui: &egui::Ui,
    id: egui::Id,
    rect: egui::Rect,
    unread: bool,
) -> egui::Response {
    let response = ui.interact(rect, id, egui::Sense::click());
    let what = if unread {
        "Marquer lu"
    } else {
        "Marquer non lu"
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, what));
    let fill = ui.style().interact(&response).weak_bg_fill;
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::ZERO, fill);
    if unread {
        let stroke = egui::Stroke::new(1.0, ui.visuals().strong_text_color());
        ui.painter().circle_stroke(rect.center(), 3.5, stroke);
    } else {
        ui.painter()
            .circle_filled(rect.center(), 3.5, theme::accent(ui.ctx()));
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(super::with_key(what, UNREAD_KEY))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    /// Le sujet de 14 et la date de 12 se posent sur la même ligne.
    #[test]
    fn every_size_shares_one_baseline() {
        let ctx = egui::Context::default();
        let mut bases = Vec::new();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let row = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 28.0));
            for size in [12.0, 14.0] {
                let font = egui::FontId::proportional(size);
                let text = super::cut(ui, "Ligne", font, egui::Color32::BLACK, 200.0);
                super::put(ui, row, 0.0, text, egui::Color32::BLACK);
            }
        });
        for it in &output.shapes {
            if let egui::Shape::Text(text) = &it.shape {
                let line = &text.galley.rows[0];
                bases.push(text.pos.y + line.pos.y + line.glyphs[0].pos.y);
            }
        }
        output.drop_without_applying_deltas();
        assert_eq!(bases.len(), 2);
        assert!((bases[0] - bases[1]).abs() < 0.01, "{bases:?}");
    }

    use super::*;
    use crate::settle::tests::{Screen, place};

    fn row() -> dto::Row {
        dto::Row {
            id: 1,
            date: 0,
            from: "claire@exemple.fr".to_owned(),
            from_name: Some("Claire Fontaine".to_owned()),
            subject: "Devis pour les étagères".to_owned(),
            unread: true,
            flagged: false,
            folder: None,
            score: None,
            found_by: None,
            has_attachments: true,
        }
    }

    fn drawn(width: f32, row: &dto::Row, around: Around<'_>) -> Vec<(String, egui::Pos2)> {
        Screen::new().frame(0.0, Vec::new(), |ui| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 28.0));
            let (_, action) = row_widget(ui, rect, row, around);
            assert_eq!(action, None, "personne n'a cliqué");
        })
    }

    #[test]
    fn a_row_is_said_in_one_sentence() {
        let mut it = row();
        assert_eq!(
            spoken(&it, true, Some("Atelier"), "09:42"),
            "Non lu, Claire Fontaine, Devis pour les étagères, 09:42, pièce jointe, Atelier"
        );
        it.has_attachments = false;
        it.from_name = Some("  ".to_owned());
        it.subject = " ".to_owned();
        assert_eq!(
            spoken(&it, false, Some(""), "hier"),
            "claire@exemple.fr, sans objet, hier"
        );
    }

    #[test]
    fn a_found_word_is_shown_whatever_its_case_and_its_letters() {
        for (text, word, found) in [
            ("Votre FACTURE", "facture", Some("FACTURE")),
            ("L'Été à Évian", "évian", Some("Évian")),
            ("Istanbul İzmir", "zmir", Some("zmir")),
            ("fact facture", "facture", Some("facture")),
            ("rien", "facture", None),
            ("", "a", None),
            ("a", "", None),
        ] {
            assert_eq!(whereabouts(text, word).map(|it| &text[it]), found, "{text}");
        }
        let job = marked(
            "Votre facture",
            6..13,
            (egui::FontId::default(), egui::Color32::BLACK),
            (egui::FontId::default(), egui::Color32::RED),
        );
        assert_eq!(job.text, "Votre facture");
        // Un mot qui n'est pas dans l'objet n'en change rien.
        let words = ["devis".to_owned(), "absent".to_owned()];
        let around = Around {
            words: &words,
            ..Around::default()
        };
        assert!(
            drawn(900.0, &row(), around)
                .iter()
                .any(|it| it.0 == row().subject)
        );
    }

    /// Ouvrir un message rétrécit la liste : les colonnes de gauche ne bougent pas.
    #[test]
    fn the_columns_keep_their_place_when_the_list_shrinks() {
        let around = Around {
            account: Some("Atelier"),
            ..Around::default()
        };
        let mut it = row();
        // Assez court pour ne pas être coupé : le milieu d'un texte coupé bouge, pas son début.
        it.subject = "Devis".to_owned();
        let (wide, narrow) = (drawn(900.0, &it, around), drawn(524.0, &it, around));
        for label in ["Claire Fontaine", "Devis"] {
            assert_eq!(place(&wide, label), place(&narrow, label), "{label}");
        }
        for label in ["Atelier", "—"] {
            let moved = place(&wide, label).x - place(&narrow, label).x;
            assert!((moved - 376.0).abs() < 1.0, "{label} : {moved}");
        }
        // Un seul compte : son nom n'est pas écrit.
        let alone = drawn(900.0, &it, Around::default());
        assert!(!alone.iter().any(|it| it.0 == "Atelier"));
    }

    /// Un sujet n'a pas de borne à l'arrivée : seule sa part visible se met en page.
    #[test]
    fn an_endless_subject_is_laid_out_only_where_it_shows() {
        let laid = |row: &dto::Row, words: &[&str]| -> usize {
            let around = Around {
                words: &words.iter().map(|it| (*it).to_owned()).collect::<Vec<_>>(),
                ..Around::default()
            };
            let texts = drawn(900.0, row, around);
            texts.iter().map(|it| it.0.chars().count()).sum()
        };
        let mut it = row();
        assert!(laid(&it, &[]) < 100);
        it.subject = "é".repeat(500_000);
        it.from_name = Some("n".repeat(500_000));
        it.from = "a".repeat(500_000);
        for words in [&[][..], &["é"]] {
            let count = laid(&it, words);
            assert!((LONGEST..3 * LONGEST).contains(&count), "{count}");
        }
        assert!(matches!(short(&row()), std::borrow::Cow::Borrowed(_)));
        assert_eq!(start("été", 2), "ét…");
        assert_eq!(start("été", 3), "été");
    }

    /// La plus longue des dates tient dans sa colonne, sans toucher le compte.
    #[test]
    fn a_whole_date_fits_its_column() {
        let mut widest = 0.0_f32;
        let ctx = egui::Context::default();
        crate::theme::install(&ctx);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = egui::FontId::proportional(theme::SMALL_SIZE);
            for month in 0..12 {
                // Le 28 de chaque mois de 2000.
                let date = result_date(946_728_000 + (27 + month * 30) * 86_400);
                assert!(date.ends_with(" 2000"), "{date}");
                let shown = ui
                    .painter()
                    .layout_no_wrap(date, font.clone(), egui::Color32::RED);
                widest = widest.max(shown.size().x);
            }
        });
        output.drop_without_applying_deltas();
        assert!(widest > DATE && widest + 4.0 < WHOLE_DATE, "{widest}");
    }

    #[test]
    fn a_text_on_many_lines_is_cut_and_says_so() {
        assert_eq!(brief("Salle 1\n2e étage", 2), "Salle 1\n2e étage");
        assert_eq!(
            brief("Salle 1\n2e étage\nà gauche", 2),
            "Salle 1\n2e étage…"
        );
        assert_eq!(brief("titre\nsuite", 1), "titre…");
        // Du blanc à la fin n'est pas du texte perdu.
        assert_eq!(brief("Salle 1\n\n\n\n", 2), "Salle 1");
        let endless = brief(&"é".repeat(1_000_000), 2).into_owned();
        assert_eq!(endless.chars().count(), LONGEST + 1);
        assert_eq!(brief(&"a\n".repeat(1_000_000), 8).lines().count(), 8);
    }

    #[test]
    fn a_long_subject_never_reaches_the_next_column() {
        let mut it = row();
        it.subject = "Un sujet qui n'en finit pas ".repeat(20);
        it.from_name = Some("Une expéditrice au nom interminable ".repeat(4));
        let output = drawn(524.0, &it, Around::default());
        // Coupés : le texte dessiné garde tout, mais sa boîte tient dans sa colonne. Le centre
        // du sujet est donc à gauche de la date.
        let subject = output
            .iter()
            .find(|it| it.0.starts_with("Un sujet"))
            .unwrap();
        let sender = output
            .iter()
            .find(|it| it.0.starts_with("Une exp"))
            .unwrap();
        assert!(sender.1.x < MARK + SENDER / 2.0 + 1.0);
        let end = 524.0 - GAP - DATE - GAP;
        assert!(subject.1.x <= (MARK + SENDER + end) / 2.0 + 1.0);
    }
}
