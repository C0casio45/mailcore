//! Un dessin SVG joint, en pixels.
//!
//! Un SVG est un document : il peut nommer des fichiers, des serveurs, des scripts. `usvg` n'exécute
//! rien et ne connaît pas le réseau, mais il **ouvre un fichier local** qu'un `<image href>` désigne.
//! Les deux résolveurs sont donc remplacés par un refus, et la lecture des images matricielles n'est
//! pas compilée. Le reste — récursion, filtres géants, entités — est borné comme tout ce que fait
//! l'enfant : mémoire, temps processeur, et sa mort n'est qu'un échec.

use std::sync::LazyLock;

use resvg::{tiny_skia, usvg};

use crate::picture::Shown;
use crate::{Failure, ImageFormat, MAX_SIDE};

/// Le plus long dessin lu.
const SOURCE_CAP: usize = 8 * 1024 * 1024;

/// Les polices du système, lues par la bibliothèque au premier texte à dessiner.
static FONTS: LazyLock<usvg::FontdbResolver> =
    LazyLock::new(|| usvg::FontdbResolver::new(system_fonts));

/// Les polices du système, dont les familles génériques désignent une police **installée**.
///
/// Un texte sans police trouvée n'est pas dessiné du tout. Sous Linux, la bibliothèque prend pour
/// « serif » la première police que `fontconfig` préfère — « Noto Serif » sur Debian et Ubuntu —,
/// présente ou non ; et c'est sur cette famille que retombe toute police absente.
fn system_fonts() -> usvg::fontdb::Database {
    let mut fonts = usvg::fontdb::Database::new();
    fonts.load_system_fonts();
    name_installed_defaults(&mut fonts);
    fonts
}

fn name_installed_defaults(fonts: &mut usvg::fontdb::Database) {
    use usvg::fontdb::{Family, Query, Style};
    let there = |fonts: &usvg::fontdb::Database, family: Family<'_>| {
        let families = &[family];
        fonts
            .query(&Query {
                families,
                ..Query::default()
            })
            .is_some()
    };
    let found = |fonts: &usvg::fontdb::Database, wanted: &[&str]| {
        wanted
            .iter()
            .find(|it| there(fonts, Family::Name(it)))
            .map(|it| (*it).to_owned())
            // À défaut, n'importe laquelle : les caractères qu'elle n'a pas se cherchent ailleurs.
            .or_else(|| {
                let upright = |it: &&usvg::fontdb::FaceInfo| it.style == Style::Normal;
                let face = fonts
                    .faces()
                    .find(upright)
                    .or_else(|| fonts.faces().next())?;
                Some(face.families.first()?.0.clone())
            })
    };
    if !there(fonts, Family::Serif)
        && let Some(name) = found(fonts, &["DejaVu Serif", "Liberation Serif", "DejaVu Sans"])
    {
        fonts.set_serif_family(name);
    }
    if !there(fonts, Family::SansSerif)
        && let Some(name) = found(fonts, &["DejaVu Sans", "Liberation Sans"])
    {
        fonts.set_sans_serif_family(name);
    }
    if !there(fonts, Family::Monospace)
        && let Some(name) = found(fonts, &["DejaVu Sans Mono", "Liberation Mono"])
    {
        fonts.set_monospace_family(name);
    }
}

/// Vrai si ces octets peuvent être un SVG. L'analyseur tranche ensuite.
pub(crate) fn looks_like(bytes: &[u8]) -> bool {
    bytes
        .windows(4)
        .take(64 * 1024)
        .any(|it| it.eq_ignore_ascii_case(b"<svg") || it.eq_ignore_ascii_case(b":svg"))
}

/// Dessine un SVG à sa taille, réduit pour tenir dans `max_side`.
pub(crate) fn show(bytes: &[u8], max_side: u32) -> Result<Shown, Failure> {
    if bytes.len() > SOURCE_CAP {
        return Err(Failure::TooLarge);
    }
    let source = std::str::from_utf8(bytes).map_err(|_| Failure::Corrupt)?;
    let closed = usvg::ImageHrefResolver {
        resolve_data: Box::new(|_, _, _, _| None),
        resolve_string: Box::new(|_, _, _| None),
    };
    let resolvers = usvg::Resolvers {
        image_href: closed,
        font: &*FONTS,
    };
    let tree = usvg::Tree::from_str(source, &usvg::Options::default(), &resolvers)
        .map_err(|_| Failure::Corrupt)?;
    let size = tree.size();
    let side = max_side.clamp(1, MAX_SIDE);
    #[allow(clippy::cast_precision_loss)]
    let scale = (side as f32 / size.width().max(size.height())).min(1.0);
    let whole = |it: f32, cap: u32| -> u32 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let it = it.ceil().max(1.0) as u32;
        it.min(cap)
    };
    let (width, height) = (
        whole(size.width() * scale, side),
        whole(size.height() * scale, side),
    );
    let mut pixels = tiny_skia::Pixmap::new(width, height).ok_or(Failure::TooLarge)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixels.as_mut(),
    );
    Ok(Shown {
        format: ImageFormat::Svg,
        original: (
            whole(size.width(), u32::MAX),
            whole(size.height(), u32::MAX),
        ),
        size: (width, height),
        rgba: pixels.take_demultiplied(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn svg(inside: &str) -> String {
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
             width=\"40\" height=\"20\">{inside}</svg>"
        )
    }

    fn painted(shown: &Shown) -> usize {
        shown.rgba.chunks_exact(4).filter(|it| it[3] != 0).count()
    }

    #[test]
    fn a_drawing_is_painted_at_its_size_and_never_larger_than_asked() {
        let red =
            svg("<script>alert(1)</script><rect width=\"20\" height=\"20\" fill=\"#ff0000\"/>");
        let shown = show(red.as_bytes(), 400).unwrap();
        assert_eq!((shown.size, shown.original), ((40, 20), (40, 20)));
        assert_eq!(shown.rgba[..4], [255, 0, 0, 255]);
        assert_eq!(painted(&shown), 400, "la moitié droite est transparente");
        let small = show(red.as_bytes(), 10).unwrap();
        assert_eq!((small.size, small.original), ((10, 5), (40, 20)));
        assert_eq!(small.rgba.len(), 10 * 5 * 4);
        // Une taille annoncée démesurée ne réserve que ce qu'on montre.
        let vast = red.replace("\"40\"", "\"4000000\"");
        assert_eq!(show(vast.as_bytes(), 100).unwrap().size, (100, 1));
    }

    #[test]
    fn text_is_drawn_with_the_fonts_of_the_system() {
        let text = svg("<text x=\"2\" y=\"15\" font-size=\"14\">Ab</text>");
        assert!(painted(&show(text.as_bytes(), 40).unwrap()) > 0);
    }

    /// La police préférée du système n'est pas forcément installée : le texte disparaissait.
    #[test]
    fn a_default_font_that_is_not_installed_is_replaced() {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        fonts.set_serif_family("Une police absente");
        fonts.set_monospace_family("Une police absente");
        let drawn = |fonts: usvg::fontdb::Database, family: &str| {
            let fonts = usvg::FontdbResolver::new(move || fonts);
            let resolvers = usvg::Resolvers {
                font: &fonts,
                ..usvg::Resolvers::default()
            };
            let text = svg(&format!(
                "<text y=\"15\" font-family=\"{family}\">Ab</text>"
            ));
            let tree = usvg::Tree::from_str(&text, &usvg::Options::default(), &resolvers).unwrap();
            tree.root().has_children()
        };
        assert!(
            !drawn(fonts.clone(), "Autre absente"),
            "le défaut n'est pas reproduit"
        );
        name_installed_defaults(&mut fonts);
        assert!(drawn(fonts.clone(), "Autre absente"));
        assert!(drawn(fonts, "monospace"));
    }

    /// Un fichier du disque, une adresse, une image `data:` : rien n'est lu.
    #[test]
    fn nothing_outside_the_drawing_is_read() {
        let folder = std::env::temp_dir().join(format!("mailview-svg-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let inner = folder.join("dedans.svg");
        std::fs::write(&inner, svg("<rect width=\"40\" height=\"20\"/>")).unwrap();
        let path = inner.to_string_lossy().replace('\\', "/");
        let data = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='40' \
                    height='20'%3E%3Crect width='40' height='20'/%3E%3C/svg%3E";
        for target in [path.as_str(), "https://loin.example/a.svg", data] {
            for name in ["href", "xlink:href"] {
                let raw = svg(&format!(
                    "<image {name}=\"{target}\" width=\"40\" height=\"20\"/>"
                ));
                assert_eq!(painted(&show(raw.as_bytes(), 40).unwrap()), 0, "{target}");
            }
        }
        // Le contrôle : avec le résolveur d'origine, le fichier du disque serait lu.
        let raw = svg(&format!(
            "<image href=\"{path}\" width=\"40\" height=\"20\"/>"
        ));
        let open =
            usvg::Tree::from_str(&raw, &usvg::Options::default(), &usvg::Resolvers::default())
                .unwrap();
        assert!(
            !open.root().children().is_empty(),
            "le piège n'en est pas un"
        );
        let shut = show(raw.as_bytes(), 40).unwrap();
        assert_eq!(painted(&shut), 0);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn hostile_drawings_end() {
        let laughs = "<!DOCTYPE svg [<!ENTITY a \"aaaaaaaaaa\"><!ENTITY b \"&a;&a;&a;&a;&a;&a;&a;&a;\">\
                      <!ENTITY c \"&b;&b;&b;&b;&b;&b;&b;&b;\"><!ENTITY d \"&c;&c;&c;&c;&c;&c;&c;&c;\">\
                      <!ENTITY e \"&d;&d;&d;&d;&d;&d;&d;&d;\">]>"
            .to_owned()
            + &svg("<text>&e;&e;&e;&e;</text>");
        let itself = svg("<g id=\"a\"><use href=\"#a\"/></g><use href=\"#a\"/>");
        let outside = "<!DOCTYPE svg [<!ENTITY a SYSTEM \"file:///c:/windows/win.ini\">]>"
            .to_owned()
            + &svg("<text>&a;</text>");
        for raw in [
            laughs.as_str(),
            &itself,
            &outside,
            "<svg",
            "<svg/>",
            "<svg width=\"0\" height=\"0\"/>",
            "<html><svg/></html>",
            "",
        ] {
            let started = mailbound::ThreadClock::start();
            if let Ok(shown) = show(raw.as_bytes(), 40) {
                assert!(shown.size.0 <= 40 && shown.size.1 <= 40);
            }
            assert!(started.elapsed().as_secs() < 5, "{raw}");
        }
        assert_eq!(show(b"\xff\xfe<\0", 40).err(), Some(Failure::Corrupt));
        let heavy = vec![b' '; SOURCE_CAP + 1];
        assert_eq!(show(&heavy, 40).err(), Some(Failure::TooLarge));
    }
}
