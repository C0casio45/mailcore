//! Les longueurs qui arrêteraient la mise en page.
//!
//! Une marge infinie fait paniquer `parley`, donc un inconnu pouvait rendre son message invisible.
//! Lire les nombres du style ne suffirait pas : `calc()` multiplie, et des `em` emboîtés aussi. Les
//! valeurs jugées sont donc celles que le moteur a **calculées**, avant qu'il ne les pose.
//!
//! Une longueur démesurée n'est pas ramenée au plafond : elle est oubliée. Une marge de vingt mille
//! pixels cacherait le texte aussi bien qu'une marge infinie.

use blitz_dom::{BaseDocument, CopyStyleGetters as _, NodeId};
use style::properties::ComputedValues;
use style::values::computed::{Length, LengthPercentage};
use style::values::generics::box_::GenericBaselineShift;
use style::values::generics::font::GenericLineHeight;
use style::values::generics::length::{GenericMargin, GenericMaxSize, GenericSize};

use crate::Failure;
use crate::engine::elements;

/// La plus grande longueur gardée, en pixels CSS. Les courriers écrivent `-9999px` pour sortir un
/// texte de la page.
pub(crate) const LIMIT: f32 = 20_000.0;
/// La plus grande taille de police.
const FONT_LIMIT: f32 = 1_000.0;
/// Ce qu'une marge en pourcentage ajoute au plus, en largeurs du parent.
const SHARE_LIMIT: f32 = 10.0;

fn is_sound(pixels: f32) -> bool {
    pixels.abs() <= LIMIT
}

/// Ce que vaut une longueur : sa part fixe, et ce qu'elle prend au parent.
fn parts(value: &LengthPercentage) -> (f32, f32) {
    let at = |basis: f32| value.resolve(Length::new(basis)).px();
    let fixed = at(0.0);
    (fixed, (at(1_000.0) - fixed) / 1_000.0)
}

fn is_moderate(value: &LengthPercentage) -> bool {
    let (fixed, share) = parts(value);
    is_sound(fixed) && share.abs() <= SHARE_LIMIT
}

/// Vrai si, emboîtée, elle multiplie : `200%` de `200%` de `200%`…
fn grows(value: &LengthPercentage) -> bool {
    // L'arrondi d'un `100%` n'en fait pas une croissance.
    !(f32::MIN..=1.001).contains(&parts(value).1)
}

/// Ce qu'il faut réécrire : l'élément, la propriété, la valeur.
type Changes = Vec<(NodeId, &'static str, String)>;

/// Réécrit les longueurs démesurées, jusqu'à ce qu'il n'en reste pas. À appeler juste avant la mise
/// en page, une fois tous les styles posés.
///
/// # Errors
///
/// Un message dont les longueurs restent démesurées n'est pas dessiné.
pub(crate) fn settle(doc: &mut BaseDocument) -> Result<(), Failure> {
    // Deux suffisent : une police ramenée ramène ses `em`. La marge est pour ce qu'on n'a pas vu.
    for _ in 0..4 {
        doc.resolve_stylist(0.0);
        let mut changes = Changes::new();
        for id in elements(doc, |_| true) {
            if let Some(styles) = doc.get_node(id).and_then(|it| it.primary_styles()) {
                judge(id, &styles, &mut changes);
            }
        }
        if changes.is_empty() {
            return Ok(());
        }
        let mut mutator = doc.mutate();
        for (id, name, value) in changes {
            // Une déclaration `!important` ne se remplace pas : elle se retire d'abord.
            mutator.remove_style_property(id, name);
            mutator.set_style_property(id, name, &value);
        }
    }
    Err(Failure::TooComplex)
}

fn judge(id: NodeId, styles: &ComputedValues, changes: &mut Changes) {
    let mut change = |name, value: &str| changes.push((id, name, value.to_owned()));

    let font_size = styles.slow_clone_font_size().used_size().px();
    if !(0.0..=FONT_LIMIT).contains(&font_size) {
        change("font-size", "medium");
    }
    let line = match styles.clone_line_height() {
        GenericLineHeight::Normal => 0.0,
        GenericLineHeight::Number(it) => it.0 * font_size,
        GenericLineHeight::Length(it) => it.0.px(),
    };
    if !is_sound(line) {
        change("line-height", "normal");
    }
    if !is_moderate(&styles.slow_clone_letter_spacing().0) {
        change("letter-spacing", "normal");
    }
    if !is_moderate(&styles.slow_clone_word_spacing()) {
        change("word-spacing", "normal");
    }
    if !is_moderate(&styles.slow_clone_text_indent().length) {
        change("text-indent", "0");
    }
    if matches!(styles.slow_clone_baseline_shift(), GenericBaselineShift::Length(it) if !is_moderate(&it))
    {
        change("vertical-align", "baseline");
    }
    let gap = styles.clone_border_spacing().0;
    if !is_sound(gap.width.px()) || !is_sound(gap.height.px()) {
        change("border-spacing", "0");
    }

    for (name, width) in [
        ("border-top-width", styles.slow_clone_border_top_width()),
        ("border-right-width", styles.slow_clone_border_right_width()),
        (
            "border-bottom-width",
            styles.slow_clone_border_bottom_width(),
        ),
        ("border-left-width", styles.slow_clone_border_left_width()),
    ] {
        if !is_sound(width.0.to_f32_px()) {
            change(name, "0");
        }
    }
    for (name, corner) in [
        (
            "border-top-left-radius",
            styles.slow_clone_border_top_left_radius(),
        ),
        (
            "border-top-right-radius",
            styles.slow_clone_border_top_right_radius(),
        ),
        (
            "border-bottom-right-radius",
            styles.slow_clone_border_bottom_right_radius(),
        ),
        (
            "border-bottom-left-radius",
            styles.slow_clone_border_bottom_left_radius(),
        ),
    ] {
        if !is_moderate(&corner.0.width.0) || !is_moderate(&corner.0.height.0) {
            change(name, "0");
        }
    }
    for (name, padding) in [
        ("padding-top", styles.slow_clone_padding_top()),
        ("padding-right", styles.slow_clone_padding_right()),
        ("padding-bottom", styles.slow_clone_padding_bottom()),
        ("padding-left", styles.slow_clone_padding_left()),
    ] {
        if !is_moderate(&padding.0) {
            change(name, "0");
        }
    }
    // Une marge latérale négative en pourcentage élargit l'élément au-delà de son parent.
    let mut widened = false;
    for (name, margin, sideways) in [
        ("margin-top", styles.slow_clone_margin_top(), false),
        ("margin-right", styles.slow_clone_margin_right(), true),
        ("margin-bottom", styles.slow_clone_margin_bottom(), false),
        ("margin-left", styles.slow_clone_margin_left(), true),
    ] {
        if let GenericMargin::LengthPercentage(it) = margin {
            if !is_moderate(&it) {
                change(name, "0");
            } else if sideways && parts(&it).1 < 0.0 {
                widened = true;
            }
        }
    }

    for (name, limit_name, size, least, most, widened) in [
        (
            ("width", "min-width"),
            "max-width",
            styles.slow_clone_width(),
            styles.slow_clone_min_width(),
            styles.slow_clone_max_width(),
            widened,
        ),
        (
            ("height", "min-height"),
            "max-height",
            styles.slow_clone_height(),
            styles.slow_clone_min_height(),
            styles.slow_clone_max_height(),
            false,
        ),
    ] {
        let mut multiplies = widened;
        if let GenericSize::LengthPercentage(it) = size {
            if is_sound(parts(&it.0).0) {
                multiplies |= grows(&it.0);
            } else {
                change(name.0, "auto");
            }
        }
        // Un minimum l'emporte sur le maximum : il ne peut pas multiplier du tout.
        if matches!(least, GenericSize::LengthPercentage(it)
            if !is_sound(parts(&it.0).0) || grows(&it.0))
        {
            change(name.1, "0");
        }
        let capped = match most {
            GenericMaxSize::LengthPercentage(it) => {
                if is_sound(parts(&it.0).0) && !grows(&it.0) {
                    true
                } else {
                    multiplies = true;
                    false
                }
            }
            _ => false,
        };
        if multiplies && !capped {
            change(limit_name, &format!("{LIMIT}px"));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::engine::{Engine, Page};

    fn page(html: &str) -> Page {
        Engine::default()
            .lay_out(html, Vec::new(), 400, 1.0)
            .unwrap()
    }

    /// Là où le texte qui suit l'élément est posé : il doit rester à portée de défilement.
    fn is_near(html: &str) {
        let page = page(html);
        let link = page.links.first().and_then(|it| it.1.first());
        let link = link.unwrap_or_else(|| panic!("lien perdu : {html}"));
        assert!(link.y < 5_000 && link.x < 5_000, "{link:?} : {html}");
    }

    const HUGE: [&str; 11] = [
        "1e999px",
        "-1e999px",
        "1e38px",
        "999999999px",
        "1e999em",
        "1e999%",
        "1e30pt",
        "calc(1e999px)",
        "calc(1e30px * 1e30)",
        "calc(1px / 0)",
        "calc(100% + 1e38px)",
    ];

    /// Chaque propriété de longueur que l'assainisseur laisse passer, avec chaque valeur démesurée.
    #[test]
    fn no_huge_length_hides_a_message() {
        for name in [
            "font-size",
            "line-height",
            "letter-spacing",
            "word-spacing",
            "text-indent",
            "vertical-align",
            "margin",
            "margin-left",
            "padding",
            "padding-top",
            "border-width",
            "border-radius",
            "border-spacing",
            "width",
            "min-width",
            "max-width",
            "height",
            "min-height",
            "max-height",
        ] {
            for value in HUGE {
                for tag in ["div", "span", "table"] {
                    let html = format!(
                        "<{tag} style='border:1px solid red;{name}:{value}'>\
                         <a href='https://x.invalid/'>lien</a></{tag}>"
                    );
                    is_near(&html);
                }
            }
        }
    }

    #[test]
    fn a_huge_length_marked_important_is_forgotten_too() {
        is_near(
            "<div style='padding:1e999px !important;margin:1e999px!important'>\
             <a href='https://x.invalid/'>lien</a></div>",
        );
    }

    #[test]
    fn attributes_are_bounded_as_well() {
        for html in [
            "<table width=1e999 cellpadding=99999999999 cellspacing=99999999999 border=9999999>",
            "<table><tr><td width='99999999999%' height=99999999999>",
            "<table width='1e999%'><tr><td style='width:1e38px'>",
            "<hr size=99999999999 width=99999999999><font size='+99999999999'>",
        ] {
            is_near(&format!("{html}<a href='https://x.invalid/'>lien</a>"));
        }
    }

    /// Chaque niveau est raisonnable, leur produit ne l'est pas.
    #[test]
    fn nested_lengths_do_not_multiply() {
        for open in [
            "<div style='font-size:10em'>",
            "<div style='font-size:900%;padding:1em'>",
            "<div style='width:1000%'>",
            "<div style='margin:0 -900%'>",
            "<div style='min-width:900%'>",
            "<div style='max-width:900%;width:900%'>",
            "<div style='width:calc(500% + 1px)'>",
            "<span style='display:inline-block;padding:0 900%'>",
        ] {
            let html = format!("{}<a href='https://x.invalid/'>lien</a>", open.repeat(60));
            // Il se dessine, sans quoi `lay_out` n'aurait rien rendu ; il peut être loin.
            assert!(page(&html).height > 0, "{open}");
        }
        let tables = "<table width='900%'><tr><td>".repeat(40);
        assert!(page(&format!("{tables}x")).height > 0);
    }

    /// Le contrôle inverse : ce qu'un courrier honnête écrit de grand n'est pas touché.
    #[test]
    fn ordinary_lengths_are_left_alone() {
        let place = |html: &str| {
            let page = page(html);
            let at = page.links[0].1[0];
            (at.x, at.y)
        };
        let link = "<a href='https://x.invalid/'>lien</a>";
        let (x, y) = place(&format!("<div>{link}</div>"));
        let (far, low) = place(&format!(
            "<div style='padding:1200px 0 0 150px;max-width:99999px;border-radius:9999px'>{link}</div>"
        ));
        assert_eq!((far, low), (x + 150, y + 1_200));
        let hidden = page("<div style='text-indent:-9999px'>caché</div>x");
        assert!(hidden.width == 400);
    }
}
