//! Le texte qu'un corps HTML **montre**, pour le citer, le transférer ou le donner à lire.
//!
//! Un message peut porter deux textes : celui que l'écran dessine, et un autre — une partie
//! `text/plain` différente, un paragraphe à `display:none`. Citer le second fait partir chez
//! quelqu'un une phrase que l'utilisateur n'a jamais vue, et la donner à un modèle lui fait lire des
//! consignes que personne n'a lues avant lui. L'écran fait foi : [`text`] part du HTML **assaini**,
//! celui qui se dessine, et en retire ce qui ne se voit pas.
//!
//! ## Ce qui est tenu pour caché
//!
//! `display:none`, une opacité presque nulle, une police ou un interligne de moins de quatre pixels —
//! les seuils de `mailview` —, et un retrait qui sort la ligne de la page. La taille, l'interligne et
//! le retrait s'héritent **et se redéfinissent** : un gabarit courant met `font-size:0` sur une
//! cellule et une vraie taille sur ce qu'elle contient.
//!
//! Deux absents, parce que l'écran les montre : `visibility`, que la liste blanche de
//! [`crate::sanitize`] retire, et la couleur — `mailview` redonne une encre lisible au texte
//! confondu avec son fond.
//!
//! Ce n'est pas un moteur de style. `mailview` vérifie que les deux disent la même chose des mêmes
//! cas (`engine/tests/visible.rs`).
//!
//! **Ni l'index plein texte ni les vecteurs ne passent par ici** : ils prennent tous les mots.

use std::borrow::Cow;

use crate::blocks::{Block, Kind, Tag, blocks, raw_attribute};

/// Le texte visible d'un HTML **assaini**, une ligne par ligne affichée.
///
/// Les citations sont préfixées de `> `, comme dans un courrier en texte brut. Un message qui n'est
/// fait que d'images rend leur texte de remplacement, que l'écran montre à leur place.
#[must_use]
pub fn text(html: &str) -> String {
    let blocks = blocks(&without_hidden(html));
    let out = lines(&blocks);
    if !out.is_empty() {
        return out;
    }
    let alts = blocks.iter().filter_map(|it| match &it.kind {
        Kind::Image { alt, .. } if !alt.trim().is_empty() => Some(alt.trim()),
        _ => None,
    });
    alts.collect::<Vec<_>>().join("\n")
}

/// Vrai si ce HTML assaini n'est que du texte : des paragraphes et des citations, sans un attribut.
///
/// Le lecteur le dessine alors lui-même, et montre la partie texte du message s'il n'y a rien dedans.
/// Tout autre HTML a une mise en page, même vide : c'est elle qu'on voit.
#[must_use]
pub fn is_plain(html: &str) -> bool {
    const PLAIN: &[&str] = &["p", "br", "div", "blockquote", "b", "strong", "i", "em"];
    // L'assainisseur échappe tout `<` du texte : ceux qui restent ouvrent une balise.
    html.split('<').skip(1).all(|tag| {
        let name = tag.split('>').next().unwrap_or(tag);
        PLAIN.contains(&name.trim_matches(['/', ' ']))
    })
}

fn lines(blocks: &[Block]) -> String {
    let mut out = String::new();
    let mut before = 0;
    for block in blocks {
        let text = block.text();
        let text = text.trim_end();
        if text.trim().is_empty() {
            continue;
        }
        let depth = match block.kind {
            Kind::Quote(depth) => usize::from(depth),
            _ => 0,
        };
        if !out.is_empty() {
            out.push('\n');
            if !block.tight {
                // Une ligne vide entre deux paragraphes cités reste dans la citation.
                out.push_str("> ".repeat(depth.min(before)).trim_end());
                out.push('\n');
            }
        }
        before = depth;
        out.push_str(&"> ".repeat(depth));
        if let Kind::Item { depth, .. } = block.kind {
            out.push_str(&"  ".repeat(usize::from(depth.saturating_sub(1))));
            out.push_str("- ");
        }
        out.push_str(text);
    }
    out
}

/// Le même HTML, sans les textes qui ne se voient pas.
///
/// L'entrée sort de l'assainisseur : ses balises sont équilibrées, une pile suffit donc à savoir de
/// quoi chaque texte hérite. Un document coupé la laisse pleine, ce qui ne change rien.
fn without_hidden(html: &str) -> Cow<'_, str> {
    if !html.contains(" style=") {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut stack: Vec<Look> = Vec::new();
    let mut look = Look::PAGE;
    let mut index = 0;
    while index < html.len() {
        // Un texte commence où finit une balise, ou au début : jamais au milieu d'un caractère.
        let opens = html.as_bytes()[index] == b'<';
        let tag = if opens { Tag::at(html, index) } else { None };
        let end = tag.as_ref().map_or_else(
            || {
                let from = index + usize::from(opens);
                html[from..].find('<').map_or(html.len(), |at| from + at)
            },
            |it| it.end.max(index + 1),
        );
        let piece = &html[index..end];
        index = end;
        let Some(tag) = tag else {
            if look.is_seen() {
                out.push_str(piece);
            }
            continue;
        };
        if tag.closing {
            if !look.gone {
                out.push_str(piece);
            }
            look = stack.pop().unwrap_or(Look::PAGE);
            continue;
        }
        let inner = look.of(tag.name, tag.attributes(html));
        if !inner.gone {
            out.push_str(piece);
        }
        if !matches!(tag.name, "" | "br" | "hr" | "img" | "col" | "wbr") {
            stack.push(look);
            look = inner;
        }
    }
    Cow::Owned(out)
}

/// L'interligne : un nombre suit la taille de chaque élément, une longueur s'hérite telle quelle.
#[derive(Debug, Clone, Copy)]
enum Line {
    Times(f32),
    Pixels(f32),
}

/// Ce dont un texte hérite.
#[derive(Debug, Clone, Copy)]
struct Look {
    /// `display:none` ou opacité nulle : rien dedans ne peut se remontrer.
    gone: bool,
    opacity: f32,
    size: f32,
    line: Line,
    indent: f32,
    /// Le retrait du bloc qui porte la ligne : sur un `<span>`, `text-indent` ne fait rien.
    shift: f32,
}

/// Les balises que le retrait ne concerne pas : elles ne font pas de bloc.
const INLINE: &[&str] = &[
    "a", "abbr", "b", "big", "cite", "code", "del", "dfn", "em", "font", "i", "ins", "kbd", "mark",
    "q", "s", "samp", "small", "span", "strike", "strong", "sub", "sup", "time", "tt", "u", "var",
];

/// En pixels : une police ou un interligne plus petit est fait pour ne pas se lire.
pub(crate) const TINY: f32 = 4.0;

/// L'opacité au-dessous de laquelle même un texte noir ne se lit plus : le seuil de `mailview`.
const FAINT: f32 = 0.1;

impl Look {
    const PAGE: Self = Self {
        gone: false,
        opacity: 1.0,
        size: 16.0,
        line: Line::Times(1.2),
        indent: 0.0,
        shift: 0.0,
    };

    fn is_seen(&self) -> bool {
        let line = match self.line {
            Line::Times(it) => it * self.size,
            Line::Pixels(it) => it,
        };
        !self.gone && self.size >= TINY && line >= TINY && self.shift > -100.0
    }

    /// L'apparence dans cet élément.
    fn of(&self, name: &str, attributes: &str) -> Self {
        let mut inner = *self;
        if name == "font" && raw_attribute(attributes, "size").is_some() {
            inner.size = 16.0;
        }
        let mut block = !INLINE.contains(&name);
        if let Some(style) = raw_attribute(attributes, "style") {
            let style = unescaped(style).to_ascii_lowercase();
            let all: Vec<(&str, &str, bool)> = crate::sanitize::declarations(&style)
                .into_iter()
                .filter_map(|it| {
                    let (name, value) = it.split_once(':')?;
                    let (value, important) = match value.split_once('!') {
                        Some((value, _)) => (value, true),
                        None => (value, false),
                    };
                    Some((name.trim(), value.trim(), important))
                })
                .collect();
            // La dernière déclaration valide gagne, et `!important` passe devant toutes.
            let (mut hidden, mut opacity) = (false, 1.0);
            // La taille d'abord : l'interligne et le retrait en `em` la suivent.
            for sizes in [true, false] {
                let ordered = [false, true]
                    .into_iter()
                    .flat_map(|rank| all.iter().filter(move |it| it.2 == rank));
                for (name, value, _) in ordered {
                    if matches!(*name, "font" | "font-size") == sizes {
                        inner.declare(self, name, value, &mut block, &mut hidden, &mut opacity);
                    }
                }
            }
            inner.opacity *= opacity;
            inner.gone |= hidden || inner.opacity < FAINT;
        }
        if block {
            inner.shift = inner.indent;
        }
        inner
    }

    fn declare(
        &mut self,
        parent: &Self,
        name: &str,
        value: &str,
        block: &mut bool,
        hidden: &mut bool,
        opacity: &mut f32,
    ) {
        let word = value.split_whitespace().next().unwrap_or_default();
        match name {
            "display" if DISPLAYS.contains(&word) => {
                *hidden = word == "none";
                *block = word != "inline";
            }
            "opacity" => {
                let plain = || number(value).map(|it| it.0);
                *opacity = length(value, 1.0).or_else(plain).unwrap_or(*opacity);
            }
            "font-size" => self.size = size(value, parent.size).unwrap_or(self.size),
            "font" => {
                let found = value.split_whitespace().find_map(|it| {
                    let (head, line) = it.split_once('/').unwrap_or((it, "normal"));
                    Some((size(head, parent.size)?, line))
                });
                if let Some((size, line)) = found {
                    self.size = size;
                    self.line = interline(line, size).unwrap_or(Line::Times(1.2));
                }
            }
            "line-height" => self.line = interline(value, self.size).unwrap_or(self.line),
            "text-indent" => {
                // Un calcul, comme dans [`length`] : tenu pour caché.
                let word = if word.contains('(') { "-9999px" } else { word };
                // Un pourcentage l'est de la largeur du bloc, qu'on ne connaît pas ici.
                let whole = if word.ends_with('%') {
                    800.0
                } else {
                    self.size
                };
                self.indent = length(word, whole).unwrap_or(self.indent);
                // Au-delà, `mailview` remet le retrait à zéro.
                if self.indent.abs() > 20_000.0 {
                    self.indent = 0.0;
                }
            }
            _ => {}
        }
    }
}

fn interline(value: &str, size: f32) -> Option<Line> {
    if matches!(value, "normal" | "initial" | "revert") {
        return Some(Line::Times(1.2));
    }
    match number(value) {
        Some((times, "")) => Some(Line::Times(times)),
        _ => length(value, size).map(Line::Pixels),
    }
}

/// Les valeurs de `display` : une autre est ignorée, et la déclaration d'avant reste en vigueur.
const DISPLAYS: &[&str] = &[
    "none",
    "block",
    "inline",
    "inline-block",
    "flow-root",
    "list-item",
    "contents",
    "flex",
    "inline-flex",
    "grid",
    "inline-grid",
    "table",
    "inline-table",
    "table-row",
    "table-cell",
    "table-caption",
    "table-column",
    "table-column-group",
    "table-row-group",
    "table-header-group",
    "table-footer-group",
    "inherit",
    "initial",
    "unset",
    "revert",
];

/// Une taille de police en pixels ; `None` pour une valeur que le moteur ignorerait.
fn size(value: &str, parent: f32) -> Option<f32> {
    match value {
        "inherit" | "unset" | "smaller" | "larger" => Some(parent),
        "initial" | "revert" | "xx-small" | "x-small" | "small" | "medium" | "large"
        | "x-large" | "xx-large" | "xxx-large" => Some(16.0),
        _ => length(value, parent).filter(|it| *it >= 0.0),
    }
}

/// Une longueur en pixels. `whole` est ce que valent `1em` et `100%`.
///
/// Un calcul vaut zéro : personne n'en écrit dans un courrier honnête, et on ne sait pas s'il montre
/// quelque chose. Mieux vaut perdre ce texte-là que citer une phrase que l'écran ne montre pas.
pub(crate) fn length(value: &str, whole: f32) -> Option<f32> {
    if value.contains('(') {
        return Some(0.0);
    }
    let (number, unit) = number(value)?;
    let one = match unit {
        "px" => 1.0,
        "pt" => 4.0 / 3.0,
        "pc" | "rem" => 16.0,
        "in" => 96.0,
        "cm" => 37.8,
        "mm" => 3.78,
        "q" => 0.945,
        "em" => whole,
        "%" => whole / 100.0,
        "ex" | "ch" => whole / 2.0,
        // Sans unité, seul zéro est une longueur.
        "" => return (number == 0.0).then_some(0.0),
        _ => 8.0,
    };
    Some(number * one)
}

/// Un nombre et ce qui le suit.
fn number(value: &str) -> Option<(f32, &str)> {
    // `inf` et `nan` se lisent comme des nombres en Rust, pas en CSS.
    if value.len() > 40 || !value.starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c)) {
        return None;
    }
    (1..=value.len())
        .rev()
        .filter(|at| value.is_char_boundary(*at))
        .find_map(|at| {
            let read = value[..at]
                .parse::<f32>()
                .ok()
                .filter(|it| it.is_finite())?;
            Some((read, &value[at..]))
        })
}

/// Une valeur d'attribut, ses entités décodées. Pas [`crate::text::to_text`] : un `<` écrit dans une
/// chaîne CSS y ferait disparaître les déclarations qui le suivent.
fn unescaped(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let (decoded, consumed) = crate::text::entity(rest, at);
        out.push(decoded.unwrap_or('&'));
        rest = &rest[at + consumed.max(1)..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(html: &str) -> String {
        text(&crate::clean(html, crate::Policy::default()).html)
    }

    #[test]
    fn the_lines_of_the_screen_are_kept() {
        assert_eq!(
            seen(
                "<p>Bonjour,</p><p>un<br>deux</p><blockquote><p>cité</p><p>encore</p></blockquote><ul><li>a</li><li>b</li></ul>"
            ),
            "Bonjour,\n\nun\ndeux\n\n> cité\n>\n> encore\n\n- a\n- b"
        );
    }

    #[test]
    fn what_a_style_hides_is_not_text() {
        for style in [
            "display:none",
            "display : None !important; display:block",
            "display:none;display:sottise",
            "font-family:'<b';display:none",
            "opacity:0",
            "opacity:0%",
            "opacity:.01",
            "font-size:0",
            "font-size:0px",
            "font-size:1px",
            "font-size:calc(1px - 1px)",
            "font:0/0 a",
            "font:bold 0px Arial",
            "text-indent:-9999px",
            "line-height:0",
            "line-height:1px",
            "font-size:3px;line-height:20px",
            "height:0;overflow:hidden",
            "max-height:0px;overflow:hidden;display:block !important",
            "text-indent:calc(-9999px)",
        ] {
            let html = format!("<div style=\"{style}\">CACHE</div><p>montré</p>");
            assert_eq!(seen(&html), "montré", "{style}");
            let html = format!("<p>a <span style=\"{style}\">CACHE</span>b</p>");
            if !style.starts_with("text-indent") {
                assert_eq!(seen(&html), "a b", "{style}");
            }
        }
    }

    /// Le contrôle inverse : un texte qui se voit ne se perd pas.
    #[test]
    fn what_is_shown_stays() {
        for style in [
            "",
            "display:block",
            "display:none;display:block",
            "visibility:hidden",
            "opacity:1",
            "opacity:50%",
            "font-size:9px",
            "font:700 12px Arial",
            "font:12px/0 Arial",
            "text-indent:-18pt",
            "color:#999",
            "color:navy",
            // Le moteur lui redonne une encre lisible.
            "color:#fff",
            "color:transparent",
            "line-height:1",
            "line-height:100%",
            "line-height:normal",
            "height:0",
            "max-height:0",
            "height:20px;overflow:hidden",
        ] {
            let html = format!("<div style=\"{style}\">vu</div>");
            assert_eq!(seen(&html), "vu", "{style}");
        }
        // Un `text-indent` sur un `<span>` ne déplace rien.
        assert_eq!(
            seen("<p><span style='text-indent:-9999px'>vu</span></p>"),
            "vu"
        );
    }

    #[test]
    fn a_child_redefines_size_and_line_but_not_display() {
        assert_eq!(
            seen(
                "<table><tr><td style='font-size:0'>x<div style='font-size:14px'>vu</div></td></tr></table>"
            ),
            "vu"
        );
        assert_eq!(
            seen("<div style='font-size:0'><b style='font-size:2em'>x</b></div>"),
            ""
        );
        assert_eq!(
            seen("<div style='line-height:0'>x<p style='line-height:1.5'>vu</p></div>"),
            "vu"
        );
        for parent in ["display:none", "opacity:0"] {
            let html = format!(
                "<div style='{parent}'><p style='display:block;opacity:1;font-size:20px'>x</p></div>y"
            );
            assert_eq!(seen(&html), "y", "{parent}");
        }
        // Une balise sans contenu dans un bloc caché ne décale pas la pile.
        assert_eq!(
            seen("<div style='display:none'>a<br>b<img alt=z><hr>c</div>vu"),
            "vu"
        );
    }

    #[test]
    fn a_message_of_images_gives_their_captions() {
        assert_eq!(seen("<img alt='Soldes'><img alt=''>"), "Soldes");
        assert_eq!(seen("<img alt='logo'><p>texte</p>"), "texte");
        assert_eq!(seen("<div style='display:none'><img alt='x'></div>"), "");
    }

    /// Une entrée hostile donne une sortie plus pauvre, jamais une panique.
    #[test]
    fn broken_input_never_panics() {
        for html in [
            "",
            "<",
            "<p style=",
            "<p style=\"",
            "</p></p>é",
            "<p style=\"color:#é\">é</p>",
            "<p style=\"color:rgb(\">é</p>",
            "<p style=\"font-size:é\">é</p>",
            "<p style=\"font-size:1é\">é</p>",
            "<é style=\"\">é",
            "a & b &é; <3 é",
        ] {
            let _ = text(html);
            let _ = seen(html);
        }
        let deep = "<div style='font-size:0'>".repeat(20_000);
        let _ = text(&deep);
    }
}
