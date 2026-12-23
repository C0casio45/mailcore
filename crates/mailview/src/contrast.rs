//! Du texte de la couleur de son fond.
//!
//! Un dégradé et une image de fond ne passent pas l'assainisseur : le texte blanc qu'ils portaient
//! se retrouvait blanc sur blanc. Rien ne dit plus ici ce qui a été retiré, donc le texte prend une
//! couleur lisible — la sombre ou la claire, selon le fond qui reste.
//!
//! Seul un texte **presque confondu** avec son fond est touché : un gris pâle est un choix. Et ce
//! que l'expéditeur a rendu trop petit ou trop plat pour être lu reste caché : c'est l'accroche
//! que les boîtes de réception affichent, pas du texte perdu.

use blitz_dom::{BaseDocument, CopyStyleGetters as _, NodeId};
use style::properties::ComputedValues;
use style::values::generics::font::GenericLineHeight;
use style::values::generics::length::{GenericMaxSize, GenericSize};

/// Au-dessous, on ne lit pas. `#eee` sur blanc vaut 1,16, `#ddd` 1,36.
const LEAST: f32 = 1.2;
const DARK: [f32; 3] = [0.12, 0.12, 0.12];
const LIGHT: [f32; 3] = [1.0, 1.0, 1.0];
/// En pixels CSS : une police ou une boîte plus petite est faite pour ne pas se voir.
const TINY: f32 = 4.0;

fn luminance(color: [f32; 3]) -> f32 {
    let linear = color.map(|it| {
        if it <= 0.040_45 {
            it / 12.92
        } else {
            ((it + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
}

fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Une couleur posée sur une autre.
fn over(color: [f32; 3], alpha: f32, ground: [f32; 3]) -> [f32; 3] {
    let mut out = ground;
    for (out, color) in out.iter_mut().zip(color) {
        *out += (color - *out) * alpha.clamp(0.0, 1.0);
    }
    out
}

/// Ce qu'un élément reçoit de ceux qui le portent.
#[derive(Clone, Copy)]
struct Around {
    ground: [f32; 3],
    /// L'expéditeur l'a caché.
    hidden: bool,
    /// Un ancêtre a changé de couleur : celle d'ici, si elle se lit, ne doit pas suivre.
    changed: bool,
}

/// La couleur du texte et celle du fond, chacune avec son opacité.
fn colors(styles: &ComputedValues) -> (([f32; 3], f32), ([f32; 3], f32)) {
    let text = styles.clone_color();
    let ground = styles
        .get_background()
        .background_color
        .resolve_to_absolute(&text)
        .into_srgb_legacy();
    let text = text.into_srgb_legacy();
    let (t, g) = (text.components, ground.components);
    (
        ([t.0, t.1, t.2], text.alpha),
        ([g.0, g.1, g.2], ground.alpha),
    )
}

fn is_hidden(styles: &ComputedValues) -> bool {
    let flat = match styles.slow_clone_max_height() {
        GenericMaxSize::LengthPercentage(it) => it.0.to_length().is_some_and(|it| it.px() < TINY),
        _ => false,
    };
    let low = match styles.slow_clone_height() {
        GenericSize::LengthPercentage(it) => it.0.to_length().is_some_and(|it| it.px() <= 0.0),
        _ => false,
    };
    let size = styles.slow_clone_font_size().used_size().px();
    let line = match styles.clone_line_height() {
        GenericLineHeight::Normal => size,
        GenericLineHeight::Number(it) => it.0 * size,
        GenericLineHeight::Length(it) => it.0.px(),
    };
    flat || low || size < TINY || line < TINY || styles.clone_opacity() < 0.1
}

fn css(color: [f32; 3]) -> String {
    let [r, g, b] = color.map(|it| (it * 255.0).round());
    format!("rgb({r}, {g}, {b})")
}

/// Rend lisible le texte confondu avec son fond. Les styles doivent être calculés.
pub(crate) fn settle(doc: &mut BaseDocument) {
    let mut changes: Vec<(NodeId, String)> = Vec::new();
    let page = Around {
        ground: LIGHT,
        hidden: false,
        changed: false,
    };
    let mut stack = vec![(doc.root_node().id, page)];
    while let Some((id, mut around)) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        if let Some(styles) = node.primary_styles() {
            let ((color, alpha), (ground, cover)) = colors(&styles);
            around.ground = over(ground, cover, around.ground);
            around.hidden |= is_hidden(&styles);
            let read = node.children.iter().any(|&it| {
                doc.get_node(it)
                    .and_then(|it| it.text_data())
                    .is_some_and(|it| it.content.chars().any(char::is_alphanumeric))
            });
            let lost = contrast(over(color, alpha, around.ground), around.ground) < LEAST;
            if read && lost && !around.hidden {
                let best = if contrast(DARK, around.ground) >= contrast(LIGHT, around.ground) {
                    DARK
                } else {
                    LIGHT
                };
                changes.push((id, css(best)));
                around.changed = true;
            } else if around.changed {
                let [r, g, b] = color.map(|it| (it * 255.0).round());
                changes.push((id, format!("rgba({r}, {g}, {b}, {alpha})")));
            }
        }
        stack.extend(node.children.iter().map(|&it| (it, around)));
    }
    let mut mutator = doc.mutate();
    for (id, color) in changes {
        // Une déclaration `!important` ne se remplace pas : elle se retire d'abord.
        mutator.remove_style_property(id, "color");
        mutator.set_style_property(id, "color", &color);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::engine::Engine;

    /// La couleur calculée du premier `<b>`.
    fn color(html: &str) -> [u8; 3] {
        let page = Engine::default()
            .lay_out(html, Vec::new(), 400, 1.0)
            .unwrap();
        let doc = page.document();
        let bold = crate::engine::elements(doc, |name| name == "b")[0];
        let ((color, _), _) = colors(&doc.get_node(bold).unwrap().primary_styles().unwrap());
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        color.map(|it| (it * 255.0).round() as u8)
    }

    const INK: [u8; 3] = [31, 31, 31];
    const WHITE: [u8; 3] = [255, 255, 255];

    #[test]
    fn white_text_that_lost_its_gradient_is_read() {
        for html in [
            "<div style='background:linear-gradient(90deg,#7c3aed,#db2777);color:#fff'><b>x</b></div>",
            "<div style='background-image:linear-gradient(#000,#111);color:#fff!important'><b>x</b></div>",
            "<div style='color:rgba(0,0,0,0.02)'><b>x</b></div>",
            "<table bgcolor=white><tr><td><font color=white><b>x</b></font></td></tr></table>",
        ] {
            assert_eq!(color(html), INK, "{html}");
        }
        // Sur un fond sombre qui reste, c'est la claire.
        assert_eq!(
            color("<div style='background-color:#111;color:#121212'><b>x</b></div>"),
            WHITE
        );
    }

    /// Le contrôle inverse : ce qui se lit ne change pas, ni ce qui a été caché exprès.
    #[test]
    fn a_chosen_color_is_kept() {
        for html in [
            "<div style='background-color:#0f766e;color:#fff'><b>x</b></div>",
            "<table bgcolor='#111111'><tr><td style='color:#fff'><b>x</b></td></tr></table>",
            "<p style='color:#fff'>perdu <span style='background-color:#111'><b>x</b></span></p>",
            "<div style='color:#fff;font-size:1px'><b>accroche</b></div>",
            "<div style='color:#fff;max-height:0'><b>accroche</b></div>",
            "<div style='color:#fff;opacity:0'><b>accroche</b></div>",
        ] {
            assert_eq!(color(html), WHITE, "{html}");
        }
        assert_eq!(
            color("<p style='color:#cccccc'><b>pâle</b></p>"),
            [204, 204, 204]
        );
    }
}
