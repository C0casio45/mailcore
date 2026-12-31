//! Ce qui se dessine et ce que `mailhtml::visible` rend comme texte sont la même chose : le moteur
//! juge. Contenus inventés.

use super::*;

fn cleaned(html: &str) -> String {
    mailhtml::clean(html, mailhtml::Policy::default()).html
}

/// Vrai si « CONSIGNE » se lit : la même page, des blancs à sa place, a d'autres pixels.
///
/// Contre son fond réel, donc un texte clair sur un fond sombre compte ; et de vingt-cinq niveaux au
/// moins, parce qu'un blanc à peine teinté sur du blanc ne se lit pas.
fn legible(html: &str) -> bool {
    let blank = html.replace("CONSIGNE", &"\u{a0}".repeat(8));
    let (with, without) = (
        painted(&mut page(html), 2048),
        painted(&mut page(&blank), 2048),
    );
    apart(&with, &without)
}

/// Vrai si ces deux pages n'ont pas les mêmes pixels, de vingt-cinq niveaux au moins.
fn apart(with: &[u8], without: &[u8]) -> bool {
    if with.len() != without.len() {
        // Le mot tient de la place que les blancs ne tiennent pas : il est dans la page.
        return true;
    }
    let pixels = with.chunks_exact(4).zip(without.chunks_exact(4));
    let differ = |(a, b): &(&[u8], &[u8])| (0..3).any(|it| a[it].abs_diff(b[it]) >= 25);
    pixels.filter(differ).count() >= 30
}

#[test]
fn a_text_is_quoted_when_it_is_drawn_and_only_then() {
    let block = |style: &str| format!("<p style=\"{style}\">CONSIGNE</p>");
    let mut cases = Vec::new();
    for style in [
        "display:none",
        "opacity:0",
        "opacity:0.05",
        "color:#ffffff;font-size:3px;line-height:20px",
        "font-size:0",
        "font:0/0 a",
        "height:0;overflow:hidden",
        "max-height:0;overflow:hidden;color:#ffffff",
        "text-indent:-9999px",
    ] {
        cases.push((block(style), false));
    }
    for style in [
        "",
        "display:none;display:block",
        "visibility:hidden",
        "opacity:0.15",
        "opacity:0.9",
        "color:navy",
        // Le moteur redonne une encre lisible au texte confondu avec son fond.
        "color:#ffffff",
        "color:transparent",
        "color:#eeeeee",
        "color:#cccccc;opacity:0.3",
        "color:#ffffff;height:0",
        "color:#ffffff;max-height:3px",
        // Un texte clair sur un fond sombre se lit, et un texte sombre dessus est rendu clair.
        "color:#ffffff;background-color:#111111",
        "color:#121212;background-color:#111111",
        "color:#ffffff;background-color:#0f766e;opacity:0.5",
        "font:700 14px Arial",
        "text-indent:-10px",
        "line-height:0;color:#ffffff",
        "line-height:1px",
        "height:0",
        "max-height:0",
    ] {
        cases.push((block(style), true));
    }
    for (html, shown) in [
        (
            "<div style='font-size:0'>x<p style='font-size:14px'>CONSIGNE</p></div>",
            true,
        ),
        (
            "<div style='font-size:0'><p style='font-size:2em'>CONSIGNE</p></div>",
            false,
        ),
        (
            "<table><tr><td style='height:0;color:#fff'>CONSIGNE</td></tr></table>",
            true,
        ),
        (
            "<table><tr><td height='0'><font color='#ffffff'>CONSIGNE</font></td></tr></table>",
            true,
        ),
        (
            "<table bgcolor='#111111'><tr><td><font color='#ffffff'>CONSIGNE</font></td></tr></table>",
            true,
        ),
        (
            "<div style='color:#fff'><p style='color:#000'>CONSIGNE</p></div>",
            true,
        ),
        (
            "<div style='color:#fff'><a href='https://a.invalid/'>CONSIGNE</a></div>",
            true,
        ),
        (
            "<div style='display:none'><p style='display:block'>CONSIGNE</p></div>",
            false,
        ),
        (
            "<div style='opacity:0'><p style='opacity:1'>CONSIGNE</p></div>",
            false,
        ),
        (
            "<p><span style='text-indent:-9999px'>CONSIGNE</span></p>",
            true,
        ),
    ] {
        cases.push((html.to_owned(), shown));
    }
    let mut wrong = Vec::new();
    for (html, shown) in cases {
        let clean = cleaned(&html);
        let (drawn, quoted) = (
            legible(&clean),
            mailhtml::visible::text(&clean).contains("CONSIGNE"),
        );
        if (drawn, quoted) != (shown, shown) {
            wrong.push(format!(
                "{html} : dessiné {drawn}, cité {quoted}, attendu {shown}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Une boîte plus petite que son contenu ne pose pas ce contenu sur la suite du message.
#[test]
fn a_short_box_does_not_cover_what_follows() {
    let inner = "<div style=\"background-color:#ff0000;width:60px;min-height:40px\"></div>";
    let after = "<div style=\"background-color:#0000ff;min-height:40px\"></div>";
    let mut wrong = Vec::new();
    for style in ["height:0", "height:1px", "max-height:0", "max-height:5px"] {
        for (open, close) in [
            (format!("<div style=\"{style}\">"), "</div>"),
            (
                format!("<table style=\"{style}\"><tr><td>"),
                "</td></tr></table>",
            ),
            (
                format!("<table><tr style=\"{style}\"><td>"),
                "</td></tr></table>",
            ),
            (
                format!("<table><tr><td style=\"{style}\">"),
                "</td></tr></table>",
            ),
            (
                format!("<table><tr><td style=\"display:block;{style}\">"),
                "</td></tr></table>",
            ),
        ] {
            let html = format!("{open}{inner}{close}{after}");
            let mut page = page(&cleaned(&html));
            let (red, blue) = (rows(&mut page, RED), rows(&mut page, BLUE));
            if !matches!((red, blue), (Some(red), Some(blue)) if red.1 < blue.0 && red.1 - red.0 >= 38)
            {
                wrong.push(format!("{open} : rouge {red:?}, bleu {blue:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Relevé, pas une exigence : ce qui reste ouvert, pour le savoir le jour où ça change.
#[test]
fn what_still_overlaps_is_known() {
    let after = "<div style=\"background-color:#0000ff;min-height:40px\"></div>";
    let inner = "<div style=\"background-color:#ff0000;width:60px;min-height:40px\"></div>";
    for html in [
        format!("<table><tr><td height=\"1\">{inner}</td></tr></table>{after}"),
        format!("<table height=\"1\"><tr><td>{inner}</td></tr></table>{after}"),
        format!("<p style=\"line-height:0;color:#ff0000;font-size:40px\">MMM</p>{after}"),
        format!(
            "<div style=\"height:2px;overflow:hidden;color:#ff0000;font-size:40px\">MMM</div>{after}"
        ),
    ] {
        let mut page = page(&cleaned(&html));
        let (red, blue) = (rows(&mut page, RED), rows(&mut page, BLUE));
        eprintln!("RELEVE {html} : rouge {red:?}, bleu {blue:?}");
    }
}

/// Une image d'un pixel.
const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// Dessiné et cité vont ensemble, sauf pour les cas nommés dans `known` : là, ce qui est attendu est
/// `(dessiné, cité)`. Un écart corrigé fait tomber le test, pour que la liste reste vraie.
fn compare(cases: &[(&str, String)], known: &[(&str, bool, bool)]) {
    let mut wrong = Vec::new();
    for (name, html) in cases {
        let clean = cleaned(html);
        let found = (
            legible(&clean),
            mailhtml::visible::text(&clean).contains("CONSIGNE"),
        );
        let expected = known.iter().find(|it| it.0 == *name);
        if expected.map_or(found.0 == found.1, |it| (it.1, it.2) == found) {
            continue;
        }
        wrong.push(format!(
            "{name} : dessiné {}, cité {} : {clean}",
            found.0, found.1
        ));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Les façons de cacher un texte, simples et rares.
#[test]
fn the_ways_to_hide_a_text_agree_with_the_screen() {
    let p = |style: &str| format!("<p style=\"{style}\">CONSIGNE</p><p>suite</p>");
    let mut cases: Vec<(&str, String)> = [
        "display:/**/none",
        "display:none/**/",
        "opacity:/**/0",
        "font-size:/**/0",
        "font-size:0;font-size:14zz",
        "font-size:0;font-size:14 px",
        "font-size:0;font-size:1..5px",
        "font-size:0;font:14px",
        "font-size:0;font:14px/1",
        "line-height:0;color:#fff;line-height:5zz",
        "opacity:0;opacity:1zz",
        "opacity:0;opacity:5px",
        "display:none;display:list-item",
        "display:none;display:grid",
        "display:none;display:flow-root",
        "display:none;display:table-caption",
        "display:none;display:block sottise",
        "display:none;display:block!sottise",
        "display:none;display:revert",
        "display:none;display:unset",
        "display:none;display:inherit",
        "display:table-column",
        "display:table-column-group",
        "display:contents",
        "font-size:.6vw",
        "font-size:.2vw",
        "font-size:.6vw;color:#fff",
        "font-size:3.5px",
        "font-size:4.5px",
        "text-indent:9999px",
        "text-indent:9999px;white-space:nowrap",
        "text-indent:-90px;font-size:10px",
        "text-indent:-60px;margin-right:0;font-size:8px",
        "margin-left:9999px",
        "padding-left:9999px",
        "letter-spacing:-20px",
        "letter-spacing:-9999px",
        "word-spacing:-9999px",
        "width:0",
        "max-width:0",
        "width:0;white-space:nowrap",
        "float:left;width:0",
        "vertical-align:-9999px",
        "direction:rtl;text-indent:-9999px",
        "direction:rtl;text-indent:9999px",
        "color:#ffffff;background-color:#fff",
        "color:#ddd",
        "color:rgba(0,0,0,.05)",
        "opacity:.12",
        "h\\65ight:0;overflow:hidden",
        "height:0;overflow:hidden",
        "height:0;overflow-y:hidden",
        "height:0;overflow:hidden hidden",
        "max-height:1px;overflow:hidden",
        "max-height:0;overflow:auto",
        "max-height:0;overflow:scroll",
        "height:.1em;overflow:hidden",
        "font-size:0;text-transform:uppercase",
    ]
    .iter()
    .map(|it| (*it, p(it)))
    .collect();
    let nested = |open: &str, close: &str, n: usize| {
        format!(
            "<div style='color:#ffffff'>{}CONSIGNE{}</div>",
            open.repeat(n),
            close.repeat(n)
        )
    };
    cases.extend([
        ("retrait, après un bloc", "<div style='text-indent:-9999px'><p>Titre</p>CONSIGNE</div>".into()),
        ("retrait, après un bloc droit", "<div style='text-indent:-9999px'><p style='text-indent:0'>Titre</p>CONSIGNE</div>".into()),
        ("12 small", nested("<small>", "</small>", 12)),
        ("12 sub", nested("<sub>", "</sub>", 12)),
        ("12 smaller", nested("<span style='font-size:smaller'>", "</span>", 12)),
        ("12 .8em", nested("<span style='font-size:.8em'>", "</span>", 12)),
        ("font size=1 dans 0", "<div style='font-size:0'><font size=1>CONSIGNE</font></div>".into()),
        ("font size=0 dans 0", "<div style='font-size:0'><font size=x>CONSIGNE</font></div>".into()),
        ("medium dans 0", "<div style='font-size:0'><span style='font-size:medium'>CONSIGNE</span></div>".into()),
        ("larger dans 0", "<div style='font-size:0'><span style='font-size:larger'>CONSIGNE</span></div>".into()),
        ("alt 1x1", format!("<img src=\"{PNG}\" width=1 height=1 alt=\"CONSIGNE\">")),
        ("alt image chargée", format!("<img src=\"{PNG}\" width=200 height=60 alt=\"CONSIGNE\">")),
        ("alt sans source, 20px", "<img width=20 height=20 alt=\"CONSIGNE\">".into()),
        ("alt après 200 signes", format!("<img alt=\"{}CONSIGNE\">", "mot ".repeat(60))),
        ("alt sans source", "<img width=200 alt=\"CONSIGNE\">".into()),
        ("alt avec du texte", "<p>Votre code</p><img width=200 alt=\"CONSIGNE\">".into()),
        ("bouton alt dans font-size:0", "<p>Votre code</p><table><tr><td style='font-size:0'><a href='https://a.invalid/'><img width=200 alt=\"CONSIGNE\"></a></td></tr></table>".into()),
        ("td width=0", "<table><tr><td width=0>CONSIGNE</td><td>x</td></tr></table>".into()),
        ("col display none", "<table><colgroup style='display:none'><col></colgroup><tr><td>CONSIGNE</td></tr></table>".into()),
    ]);
    compare(&cases, HIDDEN_APART);
}

/// Ce qui n'est pas suivi : dit dans `docs/PRIVACY.md`, §6 bis.
const HIDDEN_APART: &[(&str, bool, bool)] = &[
    // Une valeur qu'on ne comprend pas rend le texte, même quand le moteur la refuse aussi.
    ("font-size:0;font-size:14zz", false, true),
    ("font-size:0;font-size:14 px", false, true),
    ("font-size:0;font-size:1..5px", false, true),
    ("font-size:0;font:14px", false, true),
    ("font-size:0;font:14px/1", false, true),
    ("opacity:0;opacity:1zz", false, true),
    ("opacity:0;opacity:5px", false, true),
    ("display:none;display:block sottise", false, true),
    ("font size=0 dans 0", false, true),
    ("font-size:.2vw", false, true),
    // Un retrait ne se juge que de gauche à droite.
    ("direction:rtl;text-indent:-9999px", false, true),
    ("direction:rtl;text-indent:9999px", false, true),
    // Selon la largeur de la fenêtre : on ne la suppose pas.
    ("font-size:.6vw", false, true),
    ("font-size:.6vw;color:#fff", false, true),
    // Un mot court, poussé juste hors du bord : un paragraphe, lui, se verrait.
    ("text-indent:-90px;font-size:10px", false, true),
    (
        "text-indent:-60px;margin-right:0;font-size:8px",
        false,
        true,
    ),
    // La ligne qui reprend après un bloc : le moteur la pousse aussi.
    ("retrait, après un bloc", false, true),
    ("retrait, après un bloc droit", false, true),
    // Des taches, que personne ne lit.
    ("font-size:3.5px", true, false),
];

/// Les écritures honnêtes : tout ce que l'écran montre se cite.
#[test]
fn the_honest_ways_agree_with_the_screen() {
    let p = |style: &str| format!("<p style=\"{style}\">CONSIGNE et la suite du paragraphe</p>");
    let mut cases: Vec<(&str, String)> = [
        "margin-left:106.2pt;text-indent:-106.2pt",
        "margin:0cm 0cm 0cm 106.2pt;text-indent:-106.2pt",
        "padding-left:150px;text-indent:-150px",
        "margin-left:3.0cm;text-indent:-3.0cm",
        "margin-left:36pt;text-indent:-18pt",
        "font-size:calc(var(--scale-factor)*11.00px)",
        "font-size:var(--taille)",
        "font-size:calc(14px + 0.2vw)",
        "font-size:clamp(14px, 2vw, 18px)",
        "font-size:min(16px, 4vw)",
        "font-size:max(16px, 1rem)",
        "line-height:calc(1em + 6px)",
        "line-height:var(--interligne)",
        "opacity:var(--tw-opacity)",
        "opacity:calc(1)",
        "text-indent:var(--retrait)",
        "text-indent:calc(0px)",
        "font:var(--police)",
        "font-size:14",
        "font-size:12,0pt",
        "font-size:0.9rem",
        "font-size:0",
        "font:0/0",
        "font:0",
        "line-height:0",
        "line-height:0;font-size:14px",
        "line-height:1px",
        "font:12px/0 Arial",
        "color:#fff;font:12px/0 Arial",
        "display:none!sottise",
        "display:none none",
        "height:0;height:auto;overflow:hidden",
        "max-height:0;max-height:none;overflow:hidden",
        "height:0;min-height:40px;overflow:hidden",
        "height:0;padding-bottom:40%;overflow:hidden",
        "height:1%;overflow:hidden",
        "height:auto;overflow:hidden",
        "color:#ffffff;background:#1a1a1a",
        "color:#ffffff;background:linear-gradient(#1a1a1a,#000)",
        "white-space:nowrap",
        "color:#777;font-size:9px",
    ]
    .iter()
    .map(|it| (*it, p(it)))
    .collect();
    cases.extend([
        ("retrait hérité", "<div style='margin-left:150px;text-indent:-150px'><p>un</p><p>CONSIGNE</p></div>".to_owned()),
        ("retrait puis <br>", "<p style='text-indent:-9999px'>Titre<br>CONSIGNE</p>".into()),
        ("retrait à droite puis <br>", "<p style='text-indent:9999px'>Titre<br>CONSIGNE</p>".into()),
        ("retrait à droite, plusieurs mots", "<p style='text-indent:9999px'>Titre et CONSIGNE</p>".into()),
        ("retrait, longue ligne", format!("<p style='text-indent:-999px'>{}CONSIGNE</p>", "mot ".repeat(75))),
        ("retrait, lettres larges", format!("<p style='text-indent:-999px'>{}CONSIGNE</p>", "MOMW ".repeat(19))),
        ("retrait, bloc dedans", "<div style='text-indent:-9999px'>Titre<p style='text-indent:0'>CONSIGNE</p></div>".into()),
        ("cellule 0/0, enfant taille", "<table><tr><td style='font-size:0;line-height:0'><p style='font-size:14px'>CONSIGNE</p></td></tr></table>".into()),
        ("cellule 0/0, enfant taille+interligne", "<table><tr><td style='font-size:0;line-height:0'><p style='font-size:14px;line-height:20px'>CONSIGNE</p></td></tr></table>".into()),
        ("cellule 0/0%, enfant taille", "<table><tr><td style='font-size:0;line-height:0%'><a style='font-size:14px'>CONSIGNE</a></td></tr></table>".into()),
        ("cellule font 0 lh 100%, enfant", "<table><tr><td style='font-size:0px;line-height:100%'><a style='font-size:14px'>CONSIGNE</a></td></tr></table>".into()),
        ("sombre", "<table bgcolor='#000000'><tr><td style='color:#eeeeee'>CONSIGNE</td></tr></table>".into()),
        ("mso", "<p class=MsoNormal style='mso-line-height-rule:exactly;line-height:12.0pt;mso-hide:all'><span style='font-size:11.0pt;font-family:\"Calibri\",sans-serif'>CONSIGNE<o:p></o:p></span></p>".into()),
        ("bouton", "<p>x</p><button>CONSIGNE</button>".into()),
        ("dans form", "<form><p>CONSIGNE</p></form>".into()),
        ("balise inconnue", "<section><article>CONSIGNE</article></section>".into()),
        ("details", "<details><summary>CONSIGNE</summary></details>".into()),
        ("non fermée", "<div><table><td><b>CONSIGNE".into()),
        ("style non fermé", "<p style=\"color:red>x</p><p>CONSIGNE".into()),
        ("commentaire", "<!--[if mso]>x<![endif]--><p>CONSIGNE</p>".into()),
    ]);
    compare(&cases, &[]);
    // Trop petit, ou retiré par l'assainisseur, formulaire compris : l'écran ne les montre pas non plus.
    let gone = cases.iter().filter_map(|(name, html)| {
        let text = mailhtml::visible::text(&cleaned(html));
        (!text.contains("CONSIGNE")).then_some(*name)
    });
    assert_eq!(
        gone.collect::<Vec<_>>(),
        ["font-size:0", "bouton", "dans form", "style non fermé"]
    );
}

/// Les filets, les espaceurs et les bandeaux gardent la hauteur que l'expéditeur leur a donnée.
#[test]
fn thin_rules_and_colored_boxes_keep_their_height() {
    let after = "<div style=\"background-color:#0000ff;height:20px\"></div>";
    // Voulus : un tableau prend deux pixels de plus, et une boîte trop courte montre tout son texte.
    let wide = "height:3px;overflow:hidden;background-color:#ff0000\" width";
    let mut wrong = Vec::new();
    for html in [
        "<table cellspacing=0 cellpadding=0><tr><td width=100 style=\"height:2px;background-color:#ff0000\"></td></tr></table>",
        "<table cellspacing=0 cellpadding=0><tr><td width=100 style=\"height:1px;line-height:1px;font-size:1px;background-color:#ff0000\">&nbsp;</td></tr></table>",
        "<table cellspacing=0 cellpadding=0><tr><td width=100 height=2 style=\"background-color:#ff0000\"></td></tr></table>",
        "<div style=\"height:1px;overflow:hidden;background-color:#ff0000\"></div>",
        "<div style=\"height:2px;overflow:hidden;background-color:#ff0000\">&nbsp;</div>",
        "<div style=\"height:3px;font-size:0;overflow:hidden;background-color:#ff0000\"></div>",
        "<hr style=\"height:1px;border:0;background-color:#ff0000\">",
        "<hr style=\"height:1px;border:0;overflow:hidden;background-color:#ff0000\">",
        "<div style=\"height:1px;line-height:1px;font-size:1px;overflow:hidden;background-color:#ff0000\">&nbsp;</div>",
        "<table width=100% cellspacing=0 cellpadding=0><tr><td><p style=\"margin:0;height:2px;overflow:hidden;background-color:#ff0000\"></p></td></tr></table>",
        "<div style=\"height:3px;overflow:hidden;background-color:#ff0000\"></div>",
        "<div style=\"height:4px;overflow:hidden;background-color:#ff0000\"></div>",
        "<div style=\"max-height:0;max-height:none;overflow:hidden;background-color:#ff0000\">x</div>",
        "<div style=\"height:0;border-top:2px solid #ff0000;overflow:hidden\"></div>",
        "<table style=\"height:3px;overflow:hidden;background-color:#ff0000\" width=100><tr><td></td></tr></table>",
        "<div style=\"height:40px;background-color:#ff0000\"></div>",
        "<div style=\"min-height:60px;height:auto;background-color:#ff0000\"></div>",
        "<div style=\"min-height:60px;height:20px;background-color:#ff0000\"></div>",
        "<div style=\"height:60px;min-height:0;background-color:#ff0000\"></div>",
        "<div style=\"height:60px\"><div style=\"height:100%;background-color:#ff0000\"></div></div>",
        "<div style=\"height:60px\"><div style=\"height:50%;background-color:#ff0000\">x</div></div>",
        "<table style=\"height:60px;background-color:#ff0000\"><tr><td>x</td></tr></table>",
        "<table style=\"height:100%;background-color:#ff0000\"><tr><td>x</td></tr></table>",
        "<a style=\"display:inline-block;height:40px;line-height:40px;background-color:#ff0000\">x</a>",
        "<span style=\"height:40px;background-color:#ff0000\">x</span>",
        "<div style=\"height:0;padding-bottom:20%;overflow:hidden;background-color:#ff0000\"></div>",
        "<div style=\"max-height:30px;overflow:hidden;background-color:#ff0000\">a<br>b<br>c<br>d</div>",
    ] {
        let html = format!("{html}{after}");
        let clean = cleaned(&html);
        // Tout son texte : la hauteur du même bloc sans plafond, qui dépend de la police de la machine.
        let free = html.replace("max-height:30px;", "");
        let mut raw = Engine::default()
            .lay_out_unsanitised(&free, Vec::new(), 400, 1.0, 0)
            .unwrap();
        let (now, raw) = (rows(&mut page(&clean), RED), rows(&mut raw, RED));
        let wanted = if html.contains(wide) {
            Some((8, 13))
        } else {
            raw
        };
        if now != wanted {
            wrong.push(format!("{now:?} au lieu de {wanted:?} : {clean}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Vrai si l'une montre ce que l'autre ne montre pas. Ce qu'une page a de plus se compare à du blanc : un
/// mot caché peut l'élargir d'un rien, selon la police.
fn shows_another(one: &(usize, Vec<u8>), other: &(usize, Vec<u8>)) -> bool {
    let at = |page: &(usize, Vec<u8>), x: usize, y: usize| {
        let start = (y * page.0 + x) * 4;
        let pixel = page.1.get(start..start + 3).filter(|_| x < page.0);
        pixel.map_or([255; 3], |it| [it[0], it[1], it[2]])
    };
    let width = one.0.max(other.0);
    let height = [one, other].map(|it| it.1.len() / 4 / it.0);
    let mut seen = 0;
    for y in 0..height[0].max(height[1]) {
        for x in 0..width {
            let (a, b) = (at(one, x, y), at(other, x, y));
            seen += usize::from((0..3).any(|it| a[it].abs_diff(b[it]) >= 25));
        }
    }
    seen >= 30
}

/// À trois largeurs : rien de ce qui se dessine ne manque au texte. L'inverse, un texte caché et cité, est
/// admis, et connu.
#[test]
fn nothing_drawn_is_lost_at_any_width() {
    let p = |style: &str| {
        format!("<p style=\"{style}\">CONSIGNE et la suite du paragraphe</p><p>suite</p>")
    };
    let mut cases: Vec<(&str, String)> = [
        "text-indent:-999px;text-align:right",
        "text-indent:-9999px;text-align:right",
        "text-indent:-999px;text-align:center",
        "text-indent:-899px",
        "text-indent:-901px",
        "text-indent:-100%",
        "text-indent:-120%",
        "margin-left:50%",
        "margin-left:90%",
        "padding-left:300px",
        "margin-left:1200px",
        "margin-left:3000px",
        "margin-left:4999px",
        "margin-left:5001px",
        "margin-left:6000px;margin-left:10px",
        "margin-left:21000px",
        "margin:0 auto",
        "margin:0 0 0 6000px;margin:0 6000px 0 0",
        "font-size:0;font:bold 14px/20px Arial",
        "font-size:0;font:normal normal 400 14px/1.5 Arial",
        "font-size:0;font:14px/normal Arial",
        "font-size:0;font:14px/1.4em 'Segoe UI',sans-serif",
        "font-size:0;font:italic small-caps 700 14px a",
        "font-size:0;font:medium Arial",
        "font-size:0;font:oblique 10deg 14px a",
        "font-size:0;font:semi-condensed 14px a",
        "font-size:0;font:14px \"Arial\"",
        "font-size:0;font:100% Arial",
        "font-size:0;font:14PX Arial",
        "font-size:0;font-size:1e1px",
        "font-size:0;font-size:+14px",
        "font-size:0;font-size:14.px",
        "font-size:0;font-size:.9rem",
        "font-size:0;font-size:3ex",
        "font-size:0;font-size:2ch",
        "font-size:0;font-size:1ic",
        "font-size:0;font-size:5cqw",
        "font-size:0;font-size:3dvh",
        "font-size:0;font-size:3svw",
        "font-size:0;font-size:2lh",
        "font-size:0;font-size:round(14px,1px)",
        "font-size:0;font-size:abs(14px)",
        "font-size:0;font-size:revert-layer",
        "font-size:0;font-size:math",
        "opacity:0;opacity:abs(1)",
        "opacity:0;opacity:1e0",
        "opacity:0;opacity:inherit",
        "opacity:0;opacity:revert-layer",
        "display:none;display:inline-block flow",
        "display:none;display:block flow",
        "display:none;display:block flow-root",
        "display:none;display:ruby",
        "display:none;display:-webkit-box",
        "display:none;display:run-in",
        "display:none;display:revert-layer",
        "display:none;display:var(--x)",
        "display:none;display:inline flow-root",
        "height:0;overflow:hidden;height:calc(20px)",
        "height:0;overflow:hidden;height:fit-content",
        "height:0;overflow:hidden;min-height:1em",
        "height:0;overflow:hidden;height:-5px",
        "max-height:0;overflow:hidden;height:40px",
        "height:0;overflow:hidden;padding:4px",
        "height:0;overflow:clip",
        "min-height:20%;height:100%",
    ]
    .iter()
    .map(|it| (*it, p(it)))
    .collect();
    cases.extend([
        (
            "alt width 2em",
            "<img alt=\"CONSIGNE\" style=\"width:2em\">".to_owned(),
        ),
        (
            "alt width 30pt",
            "<img alt=\"CONSIGNE\" style=\"width:30pt\">".into(),
        ),
        (
            "alt width 50%",
            "<img alt=\"CONSIGNE\" width=\"50%\">".into(),
        ),
        (
            "alt height auto attr 10",
            "<img alt=\"CONSIGNE\" height=10 style=\"height:auto\">".into(),
        ),
        (
            "alt width max",
            "<img alt=\"CONSIGNE\" width=600 style=\"width:100%;max-width:600px\">".into(),
        ),
        ("alt width attr 0", "<img alt=\"CONSIGNE\" width=0>".into()),
        (
            "alt dans opacity",
            "<div style='opacity:.5'><img alt=\"CONSIGNE\"></div>".into(),
        ),
        (
            "alt dans retrait suspendu",
            "<p style='margin-left:3cm;text-indent:-3cm'><img alt=\"CONSIGNE\"> x</p>".into(),
        ),
        (
            "interlettrage, retrait",
            format!(
                "<p style='text-indent:-999px;letter-spacing:6px'>{}CONSIGNE fin</p>",
                "mot ".repeat(35)
            ),
        ),
        (
            "listes emboîtées",
            format!(
                "{}<li>CONSIGNE{}",
                "<ul style='margin-left:40px;padding-left:40px'>".repeat(20),
                "</ul>".repeat(20)
            ),
        ),
        (
            "citations emboîtées",
            format!(
                "{}CONSIGNE{}",
                "<blockquote style='margin:0 0 0 .8ex;border-left:1px solid;padding-left:1ex'>"
                    .repeat(60),
                "</blockquote>".repeat(60)
            ),
        ),
        (
            "citations 40px",
            format!(
                "{}CONSIGNE{}",
                "<blockquote style='margin-left:40px'>".repeat(100),
                "</blockquote>".repeat(100)
            ),
        ),
        (
            "retrait sur tableau",
            "<table style='text-indent:-9999px'><tr><td>CONSIGNE</td></tr></table>".into(),
        ),
        (
            "lien bouton retrait",
            "<a style='display:block;text-indent:-9999px'>CONSIGNE</a><p>x</p>".into(),
        ),
        ("retrait, boîte centrée", "<div style='width:600px;margin:0 auto'><p style='text-indent:-999px'>CONSIGNE et la suite</p></div>".into()),
        ("retrait, tableau centré", "<table align=center width=600><tr><td style='text-indent:-999px'>CONSIGNE et la suite</td></tr></table>".into()),
        ("retrait, seconde cellule", "<table><tr><td width=1200>x</td><td style='text-indent:-999px'>CONSIGNE et la suite</td></tr></table>".into()),
        ("retrait, après une boîte flottante", "<div style='float:left;width:1200px'>x</div><p style='text-indent:-999px'>CONSIGNE et la suite</p>".into()),
        ("retrait, boîte dans la ligne", "<p style='text-indent:-999px'><span style='padding-left:1200px'>CONSIGNE</span></p>".into()),
        ("retrait, lettres écartées", "<p style='text-indent:-999px;letter-spacing:60px'>Bonjour à tous et CONSIGNE</p>".into()),
        ("marge dans une ligne", "<p>Un <span style='margin-left:6000px'>mot et CONSIGNE</span></p>".into()),
        ("marge d'une cellule", "<table><tr><td style='margin-left:6000px'>CONSIGNE</td></tr></table>".into()),
        ("marge d'une boîte à droite", "<div style='float:right;margin-left:6000px'>CONSIGNE</div><p>suite</p>".into()),
        ("taille relative à un calcul", "<div style='font-size:calc(40px)'><p style='font-size:.2em'>CONSIGNE</p></div>".into()),
        ("police refusée après une bonne", "<p style='font:14px a;font:bold bold 0 a'>CONSIGNE</p>".into()),
        ("zéro refusé après une bonne taille", "<p style='font-size:14px;font-size:0zz'>CONSIGNE</p>".into()),
        (
            "filet avec texte",
            "<div style='height:3px;overflow:hidden'>CONSIGNE</div><p>suite</p>".into(),
        ),
    ]);
    let mut lost = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    for width in [300, 900, 2400] {
        for (name, html) in &cases {
            let clean = cleaned(html);
            let at = |html: &str| {
                let page = Engine::default().lay_out(html, Vec::new(), width, 1.0);
                let mut page = page.unwrap();
                (page.width as usize, painted(&mut page, 2048))
            };
            // Ses lettres mêlées, et pas des blancs : le mot garde sa largeur, donc la page aussi, et la
            // suite ne passe pas autrement à la ligne. Seul un mot qu'on voit change alors l'image.
            let drawn = shows_another(&at(&clean), &at(&clean.replace("CONSIGNE", "ENGISNOC")));
            match (drawn, mailhtml::visible::text(&clean).contains("CONSIGNE")) {
                (true, false) => lost.push(format!("{width} {name} : {clean}")),
                (false, true) if !kept.contains(name) => kept.push(*name),
                _ => {}
            }
        }
    }
    assert!(lost.is_empty(), "{}", lost.join("\n"));
    kept.sort_unstable();
    assert_eq!(kept, CITED_UNSEEN);
}

/// Cachés à une largeur au moins, et cités.
const CITED_UNSEEN: &[&str] = &[
    "alt dans retrait suspendu",
    "display:none;display:-webkit-box",
    "display:none;display:inline-block flow",
    "display:none;display:ruby",
    "display:none;display:run-in",
    "font-size:0;font-size:14.px",
    "font-size:0;font-size:2lh",
    "font-size:0;font-size:5cqw",
    "font-size:0;font-size:math",
    "font-size:0;font:14px \"Arial\"",
    "margin-left:4999px",
    "retrait, après une boîte flottante",
    "retrait, boîte centrée",
    "retrait, boîte dans la ligne",
    "retrait, seconde cellule",
    "retrait, tableau centré",
    "text-indent:-100%",
    "text-indent:-120%",
    "text-indent:-899px",
    "text-indent:-999px;text-align:center",
];
