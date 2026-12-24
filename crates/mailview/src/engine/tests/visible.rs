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
    assert_eq!(with.len(), without.len(), "{html}");
    let pixels = with.chunks_exact(4).zip(without.chunks_exact(4));
    let apart = |(a, b): &(&[u8], &[u8])| (0..3).any(|it| a[it].abs_diff(b[it]) >= 25);
    pixels.filter(apart).count() >= 30
}

#[test]
fn a_text_is_quoted_when_it_is_drawn_and_only_then() {
    let block = |style: &str| format!("<p style=\"{style}\">CONSIGNE</p>");
    let mut cases = Vec::new();
    for style in [
        "display:none",
        "display:none;display:sottise",
        "opacity:0",
        "opacity:0.05",
        "color:#ffffff;line-height:1px",
        "font-size:0",
        "font:0/0 a",
        "font-size:calc(1px - 1px)",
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
    ] {
        let mut page = page(&cleaned(&html));
        let (red, blue) = (rows(&mut page, RED), rows(&mut page, BLUE));
        eprintln!("RELEVE {html} : rouge {red:?}, bleu {blue:?}");
    }
}
