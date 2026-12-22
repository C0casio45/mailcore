//! `background: <couleur>` réécrit en `background-color: <couleur>`, **et rien d'autre**.
//!
//! La propriété `background` peut porter une `url()` : elle est hors de la liste blanche, et elle y
//! reste (`docs/PRIVACY.md` §5). Mais beaucoup de courriers l'emploient pour une simple couleur, et
//! la retirer laissait du texte blanc sur fond blanc.
//!
//! ## Ce n'est pas un analyseur CSS
//!
//! Un attribut n'est découpé en déclarations que s'il ne contient **rien** qui rende le découpage
//! discutable : ni échappement, ni commentaire, ni bloc, ni chaîne ou parenthèse mal fermée. Au
//! moindre doute, il ressort identique, et la liste blanche fait son travail comme avant. La valeur
//! passe une grammaire fermée, et **elle est recomposée** depuis ce qui a été compris : aucun octet
//! de l'expéditeur n'est recopié dans la déclaration écrite.
//!
//! La liste blanche passe **après** : une erreur ici ne laisserait pas entrer une propriété de plus.

use std::borrow::Cow;

/// Réécrit les `background` qui ne sont qu'une couleur. L'ordre des déclarations est gardé.
pub(crate) fn as_colour(style: &str) -> Cow<'_, str> {
    // Le cas courant : rien à faire, donc rien à découper.
    if !style.to_ascii_lowercase().contains("background") {
        return Cow::Borrowed(style);
    }
    let Some(declarations) = declarations(style) else {
        return Cow::Borrowed(style);
    };
    let mut changed = false;
    let rewritten: Vec<Cow<'_, str>> = declarations
        .into_iter()
        .map(|declaration| match colour_of(declaration) {
            Some(colour) => {
                changed = true;
                Cow::Owned(format!("background-color:{colour}"))
            }
            None => Cow::Borrowed(declaration),
        })
        .collect();
    if changed {
        Cow::Owned(rewritten.join(";"))
    } else {
        Cow::Borrowed(style)
    }
}

/// Les blancs du CSS, et eux seuls : une espace insécable fait partie d'un mot.
const BLANK: [char; 5] = [' ', '\t', '\n', '\r', '\u{c}'];

/// Découpe un attribut `style` sur ses points-virgules, ou `None` au moindre doute.
///
/// Sans échappement, commentaire ni bloc, il ne reste que deux endroits où un `;` ne sépare pas :
/// une chaîne et une parenthèse. La première est suivie ; un `;` ou une chaîne dans la seconde fait
/// tout refuser, comme une parenthèse dans un `url(`, que le CSS lit autrement que les autres.
fn declarations(style: &str) -> Option<Vec<&str>> {
    if style.contains(['\\', '{', '}', '[', ']', '@', '\0'])
        || ["/*", "*/", "<!--", "-->"]
            .iter()
            .any(|it| style.contains(it))
    {
        return None;
    }
    let mut found = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut depth = 0_usize;
    let mut in_url = false;
    for (at, c) in style.char_indices() {
        if let Some(open) = quote {
            match c {
                // Une chaîne coupée par une fin de ligne : le CSS la déclare mauvaise.
                '\n' | '\r' | '\u{c}' => return None,
                _ if c == open => quote = None,
                _ => {}
            }
            continue;
        }
        match c {
            '"' | '\'' if depth > 0 => return None,
            '"' | '\'' => quote = Some(c),
            '(' if in_url => return None,
            '(' => {
                depth += 1;
                // Trois octets, jamais tout ce qui précède : un attribut fait de parenthèses
                // coûterait sinon le carré de sa longueur.
                let before = &style.as_bytes()[at.saturating_sub(3)..at];
                in_url = before.eq_ignore_ascii_case(b"url");
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                in_url = false;
            }
            ';' if depth > 0 => return None,
            ';' => {
                found.push(&style[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() || depth > 0 {
        return None;
    }
    found.push(&style[start..]);
    Some(found)
}

/// La couleur recomposée d'une déclaration `background`, si sa valeur entière en est une.
fn colour_of(declaration: &str) -> Option<String> {
    let (name, value) = declaration.split_once(':')?;
    if !name.trim_matches(BLANK).eq_ignore_ascii_case("background") {
        return None;
    }
    let value = value.trim_matches(BLANK);
    let (value, important) = match value.split_once('!') {
        Some((value, flag)) if flag.trim_matches(BLANK).eq_ignore_ascii_case("important") => {
            (value.trim_matches(BLANK), " !important")
        }
        Some(_) => return None,
        None => (value, ""),
    };
    Some(format!("{}{important}", colour(value)?))
}

/// Une couleur, recomposée.
fn colour(value: &str) -> Option<String> {
    if let Some(digits) = value.strip_prefix('#') {
        let known = matches!(digits.len(), 3 | 4 | 6 | 8)
            && digits.bytes().all(|it| it.is_ascii_hexdigit());
        return known.then(|| format!("#{}", digits.to_ascii_lowercase()));
    }
    let lower = value.to_ascii_lowercase();
    if let Some(name) = NAMES.iter().find(|it| **it == lower) {
        return Some((*name).to_owned());
    }
    let inner = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))?
        .strip_suffix(')')?;
    let parts: Vec<&str> = inner.split(',').map(|it| it.trim_matches(BLANK)).collect();
    let (red, green, blue, alpha) = match parts[..] {
        [red, green, blue] => (red, green, blue, None),
        [red, green, blue, alpha] => (red, green, blue, Some(alpha)),
        _ => return None,
    };
    let channels = [number(red)?, number(green)?, number(blue)?];
    // Le CSS n'accepte pas de mélanger nombres et pourcentages.
    if channels.iter().any(|it| it.percent != channels[0].percent) {
        return None;
    }
    let [red, green, blue] = channels.map(|it| {
        let full = if it.percent {
            it.value * 255.0 / 100.0
        } else {
            it.value
        };
        full.round().clamp(0.0, 255.0)
    });
    match alpha {
        None => Some(format!("rgb({red},{green},{blue})")),
        Some(alpha) => {
            let alpha = number(alpha)?;
            let alpha = if alpha.percent {
                alpha.value / 100.0
            } else {
                alpha.value
            };
            let alpha = (alpha.clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
            Some(format!("rgba({red},{green},{blue},{alpha})"))
        }
    }
}

#[derive(Clone, Copy)]
struct Number {
    value: f64,
    percent: bool,
}

/// Un nombre positif, simple, avec ou sans `%`. Ni signe, ni exposant, ni unité.
fn number(text: &str) -> Option<Number> {
    let (digits, percent) = match text.strip_suffix('%') {
        Some(digits) => (digits, true),
        None => (text, false),
    };
    let plain = !digits.is_empty()
        && digits.len() <= 12
        && digits.bytes().all(|it| it.is_ascii_digit() || it == b'.')
        && digits.bytes().next_back() != Some(b'.');
    let value = plain.then(|| digits.parse().ok()).flatten()?;
    Some(Number { value, percent })
}

/// Les couleurs nommées du CSS, et `transparent`. Ni `currentcolor`, ni les couleurs du système :
/// la première suit le texte, donc le cacherait, les secondes disent quelque chose de la machine.
const NAMES: &[&str] = &[
    "aliceblue",
    "antiquewhite",
    "aqua",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
    "black",
    "blanchedalmond",
    "blue",
    "blueviolet",
    "brown",
    "burlywood",
    "cadetblue",
    "chartreuse",
    "chocolate",
    "coral",
    "cornflowerblue",
    "cornsilk",
    "crimson",
    "cyan",
    "darkblue",
    "darkcyan",
    "darkgoldenrod",
    "darkgray",
    "darkgreen",
    "darkgrey",
    "darkkhaki",
    "darkmagenta",
    "darkolivegreen",
    "darkorange",
    "darkorchid",
    "darkred",
    "darksalmon",
    "darkseagreen",
    "darkslateblue",
    "darkslategray",
    "darkslategrey",
    "darkturquoise",
    "darkviolet",
    "deeppink",
    "deepskyblue",
    "dimgray",
    "dimgrey",
    "dodgerblue",
    "firebrick",
    "floralwhite",
    "forestgreen",
    "fuchsia",
    "gainsboro",
    "ghostwhite",
    "gold",
    "goldenrod",
    "gray",
    "green",
    "greenyellow",
    "grey",
    "honeydew",
    "hotpink",
    "indianred",
    "indigo",
    "ivory",
    "khaki",
    "lavender",
    "lavenderblush",
    "lawngreen",
    "lemonchiffon",
    "lightblue",
    "lightcoral",
    "lightcyan",
    "lightgoldenrodyellow",
    "lightgray",
    "lightgreen",
    "lightgrey",
    "lightpink",
    "lightsalmon",
    "lightseagreen",
    "lightskyblue",
    "lightslategray",
    "lightslategrey",
    "lightsteelblue",
    "lightyellow",
    "lime",
    "limegreen",
    "linen",
    "magenta",
    "maroon",
    "mediumaquamarine",
    "mediumblue",
    "mediumorchid",
    "mediumpurple",
    "mediumseagreen",
    "mediumslateblue",
    "mediumspringgreen",
    "mediumturquoise",
    "mediumvioletred",
    "midnightblue",
    "mintcream",
    "mistyrose",
    "moccasin",
    "navajowhite",
    "navy",
    "oldlace",
    "olive",
    "olivedrab",
    "orange",
    "orangered",
    "orchid",
    "palegoldenrod",
    "palegreen",
    "paleturquoise",
    "palevioletred",
    "papayawhip",
    "peachpuff",
    "peru",
    "pink",
    "plum",
    "powderblue",
    "purple",
    "rebeccapurple",
    "red",
    "rosybrown",
    "royalblue",
    "saddlebrown",
    "salmon",
    "sandybrown",
    "seagreen",
    "seashell",
    "sienna",
    "silver",
    "skyblue",
    "slateblue",
    "slategray",
    "slategrey",
    "snow",
    "springgreen",
    "steelblue",
    "tan",
    "teal",
    "thistle",
    "tomato",
    "transparent",
    "turquoise",
    "violet",
    "wheat",
    "white",
    "whitesmoke",
    "yellow",
    "yellowgreen",
];

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sanitize::{Policy, clean};

    /// L'attribut `style` tel qu'il ressort de l'assainisseur entier, vide s'il a disparu.
    fn sanitised(style: &str) -> String {
        let style = style.replace('&', "&amp;").replace('"', "&quot;");
        let html = clean(&format!(r#"<p style="{style}">x</p>"#), Policy::default()).html;
        html.split_once("style=\"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map_or(String::new(), |(style, _)| style.replace("&quot;", "\""))
    }

    #[test]
    fn a_background_that_is_only_a_colour_becomes_one() {
        for (value, expected) in [
            ("#334C85", "#334c85"),
            ("#fff", "#fff"),
            ("#fff8", "#fff8"),
            ("#11223344", "#11223344"),
            ("Navy", "navy"),
            ("transparent", "transparent"),
            ("rgb(1, 2,3)", "rgb(1,2,3)"),
            ("RGB(100%,0%,50%)", "rgb(255,0,128)"),
            ("rgb(999,0,0)", "rgb(255,0,0)"),
            ("rgba(1,2,3,.5)", "rgba(1,2,3,0.5)"),
            ("rgba(1,2,3,50%)", "rgba(1,2,3,0.5)"),
            ("#fff !important", "#fff !important"),
            ("red!IMPORTANT", "red !important"),
        ] {
            let out = as_colour(&format!("background: {value}")).into_owned();
            assert_eq!(out, format!("background-color:{expected}"), "{value}");
            // Idempotent, et la suite de l'assainisseur la garde.
            assert_eq!(as_colour(&out), out);
            let kept = sanitised(&format!("BACKGROUND : {value} ;"));
            assert!(kept.starts_with("background-color:"), "{value} → {kept:?}");
            assert_eq!(sanitised(&kept), kept, "instable : {value}");
        }
    }

    #[test]
    fn the_other_declarations_keep_their_place_and_their_text() {
        assert_eq!(
            as_colour("color:#fff; background:#334c85;font-family:'A; B', serif;;padding:1px"),
            "color:#fff;background-color:#334c85;font-family:'A; B', serif;;padding:1px"
        );
        // L'ordre décide de qui l'emporte : la dernière, comme avant réécriture.
        assert_eq!(
            sanitised("background-color:red;background:blue"),
            "background-color:red;background-color:blue"
        );
        assert_eq!(
            sanitised("background:blue;background-color:red"),
            "background-color:blue;background-color:red"
        );
        // Un `;` dans une chaîne n'ouvre pas une déclaration.
        let quoted = "font-family:'x; background:red'";
        assert_eq!(as_colour(quoted), quoted);
    }

    #[test]
    fn anything_that_is_not_one_plain_colour_is_removed_as_before() {
        for value in [
            "url(https://pisteur.fr/p.gif)",
            "URL(//pisteur.fr/p.gif) red",
            "red url(https://pisteur.fr/p.gif)",
            "#fff url('https://pisteur.fr/p.gif')",
            r"u\72l(https://pisteur.fr/p.gif)",
            r"\75rl(https://pisteur.fr/p.gif)",
            r"r\65d",
            "/**/red",
            "red/**/",
            "url/**/(https://pisteur.fr/p.gif)",
            "image-set('https://pisteur.fr/p.gif' 1x)",
            "linear-gradient(red, blue)",
            "var(--x)",
            "var(--x, url(https://pisteur.fr/p.gif))",
            "rgb(var(--x),0,0)",
            "rgb(calc(1),0,0)",
            "rgb(1,2)",
            "rgb(1,2,3,4,5)",
            "rgb(1,2%,3)",
            "rgb(-1,2,3)",
            "rgb(1e3,2,3)",
            "rgb(1px,2,3)",
            "rgb(1,2,3) url(x)",
            "rgb (1,2,3)",
            "rgb(,,)",
            "rgb(1.,2,3)",
            "rgb(1.2.3,2,3)",
            "red blue",
            "red, blue",
            "#ggg",
            "#ffff0",
            "#",
            "#é",
            "",
            "currentcolor",
            "canvas",
            "inherit",
            "red !important !important",
            "red !ie",
            "red\u{a0}",
            "\u{ff52}ed",
            "expression(alert(1))",
        ] {
            let style = format!("background: {value}");
            assert_eq!(as_colour(&style), style, "réécrit : {value}");
            assert_eq!(sanitised(&style), "", "gardé : {value}");
        }
    }

    #[test]
    fn an_ambiguous_attribute_is_left_alone_entirely() {
        // La même déclaration, seule, est réécrite : c'est bien l'entourage qui la fait refuser.
        assert_ne!(as_colour("background:red"), "background:red");
        for around in [
            "color:red/*;background:red;*/",
            "color:red;/*;background:red",
            r"color:\3b;background:red",
            "font-family:'x;background:red",
            "font-family:\"x\n;background:red",
            "width:url(a;background:red)",
            "width:url(a'b);background:red",
            "width:url(a(b);background:red",
            "width:f(;background:red",
            "width:);background:red",
            "x{;background:red;}",
            "x[;background:red]",
            "@x;background:red",
            "<!--;background:red",
            "\0;background:red",
        ] {
            assert_eq!(as_colour(around), around);
        }
    }

    #[test]
    fn no_rewriting_ever_lets_an_address_out() {
        // Chaque morceau de CSS hostile avant et après une couleur : ce qui sort n'a jamais
        // d'adresse, ni la propriété `background` elle-même.
        let bits = [
            "url(https://pisteur.fr/p)",
            "'",
            "\"",
            ";",
            "/*",
            "*/",
            "\\",
            "(",
            ")",
            "{",
            "}",
            "!",
            "background:",
            "background-image:",
            ",",
            "\n",
            "url(",
            "red",
            "@import ",
        ];
        for a in bits {
            for b in bits {
                for c in bits {
                    for style in [
                        format!("background:red{a}{b}{c}"),
                        format!("{a}{b}{c};background:red"),
                        format!("background:{a}{b}red{c}"),
                    ] {
                        let out = sanitised(&style);
                        assert!(
                            !out.contains("background:")
                                && !out.contains("background-image")
                                && !out.contains("pisteur")
                                && !out.contains("url"),
                            "{style:?} → {out:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn an_attribute_made_of_parentheses_stays_linear() {
        // Huit fois plus long : huit fois plus cher si c'est linéaire, soixante-quatre sinon.
        let cost = |pairs: usize| {
            let style = format!("background:red;x:{}", "()".repeat(pairs));
            (0..3)
                .map(|_| {
                    let start = std::time::Instant::now();
                    assert_ne!(as_colour(&style), style);
                    start.elapsed()
                })
                .min()
                .unwrap()
        };
        let (small, large) = (cost(4_000), cost(32_000));
        assert!(
            large < small * 24 + std::time::Duration::from_millis(5),
            "temps non linéaire : {small:?} puis {large:?}"
        );
    }
}
