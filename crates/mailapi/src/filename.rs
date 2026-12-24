//! Le nom sous lequel une pièce reçue s'écrit sur le disque.
//!
//! Dans le crate du contrat pour la même raison que `human` : la coquille et la ligne de commande
//! l'écrivent toutes les deux, et un nom choisi par un inconnu doit être lu par une seule règle.

use std::path::Path;

use crate::human::is_bidi;

/// Le nom d'une pièce qui n'en a pas d'utilisable.
pub const FALLBACK: &str = "piece-jointe";

/// Longueur du nom sans son extension, en octets UTF-8.
///
/// Le plafond d'un nom est de 255 — octets sous Linux, unités UTF-16 sous Windows — et le chemin
/// entier est souvent borné à 260 sous Windows. 120 laisse la place du répertoire, de l'extension
/// et du suffixe « (2) ».
pub const MAX_STEM: usize = 120;

/// Longueur maximale d'une extension. Au-delà, ce n'en est pas une.
pub const MAX_EXTENSION: usize = 20;

/// Les extensions que l'explorateur de fichiers **interprète sans qu'on clique** : il va chercher
/// l'icône ou le contenu là où le fichier le dit, donc parfois chez l'expéditeur, avec une
/// authentification Windows en prime. Afficher le dossier Téléchargements suffit.
pub const READ_BY_EXPLORER: &[&str] = &[
    "appref-ms",
    "deskthemepack",
    "inf",
    "library-ms",
    "lnk",
    "scf",
    "search-ms",
    "searchconnector-ms",
    "theme",
    "themepack",
    "url",
    "website",
];

/// Un nom de fichier qu'on peut écrire **et** montrer, à partir de celui que l'expéditeur a choisi.
///
/// - le dernier segment seulement : `../../x` et `C:\y\x` donnent `x` ;
/// - ni séparateur, ni `:` — un flux alternatif NTFS —, ni caractère interdit, ni contrôle ;
/// - ni caractère invisible ou de sens d'écriture : `facture<U+202E>fdp.exe` se lirait `factureexe.pdf` ;
/// - ni point ni espace au bout, que Windows retire en silence, donc `x.exe.` serait `x.exe` ;
/// - pas un nom de périphérique (`CON`, `NUL.txt`), ni un `desktop.ini` que l'explorateur lirait ;
/// - un raccourci et ses semblables reçoivent `.txt` : voir [`READ_BY_EXPLORER`] ;
/// - une longueur bornée, **l'extension réelle gardée** : la couper cacherait un `.exe`.
#[must_use]
pub fn safe_file_name(name: Option<&str>) -> String {
    let clean = clean(name.unwrap_or_default());
    match split(&clean) {
        (stem, Some(extension)) if READ_BY_EXPLORER.contains(&&*extension.to_lowercase()) => {
            // L'ancienne extension rejoint le nom, et compte donc dans sa longueur.
            let stem = trim(cut(stem, MAX_STEM - extension.len() - 1));
            format!("{stem}.{extension}.txt")
        }
        _ => clean,
    }
}

/// Le nom assaini, avant qu'une extension dangereuse ne soit désamorcée : c'est lui
/// qu'on juge.
pub fn clean(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let mut kept = String::with_capacity(last.len());
    for c in last.chars() {
        // Une seule espace de suite : cinquante d'affilée pousseraient l'extension hors de la vue.
        if c.is_whitespace() {
            if !kept.ends_with(' ') {
                kept.push(' ');
            }
        } else if hides_in_a_file_name(c) {
            // Retiré, pas remplacé : il ne se voyait pas.
        } else if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            kept.push('_');
        } else {
            kept.push(c);
        }
    }

    let trimmed = trim(&kept);
    let (stem, extension) = split(trimmed);
    let stem = trim(cut(stem, MAX_STEM));
    let mut out = match (stem.is_empty(), extension) {
        (true, None) => FALLBACK.to_owned(),
        (true, Some(extension)) => format!("{FALLBACK}.{extension}"),
        (false, None) => stem.to_owned(),
        (false, Some(extension)) => format!("{stem}.{extension}"),
    };
    if is_reserved(&out) {
        out.insert(0, '_');
    }
    out
}

/// Sans points ni espaces aux deux bouts. Au début aussi : un `.bashrc` serait un fichier caché.
pub fn trim(name: &str) -> &str {
    name.trim_matches([' ', '.'])
}

/// Coupe à `max` octets, sur une frontière de caractère.
pub fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Le nom et son extension, sans le point.
pub fn split(name: &str) -> (&str, Option<&str>) {
    match name.rsplit_once('.') {
        Some((stem, extension))
            if !extension.is_empty()
                && extension.len() <= MAX_EXTENSION
                && !extension.contains(' ') =>
        {
            (stem, Some(extension))
        }
        _ => (name, None),
    }
}

/// L'extension en minuscules, vide s'il n'y en a pas.
pub fn extension(name: &str) -> String {
    split(name).1.unwrap_or_default().to_lowercase()
}

/// Un nom que Windows donne à un périphérique, ou que l'explorateur lit de lui-même.
///
/// Le radical s'arrête au **premier** point et perd ses espaces : `nul.tar.gz` et `con .txt` ouvrent
/// le périphérique.
pub fn is_reserved(name: &str) -> bool {
    let lower = name.to_lowercase();
    if matches!(lower.as_str(), "desktop.ini" | "autorun.inf" | "thumbs.db") {
        return true;
    }
    let stem = lower.split('.').next().unwrap_or_default().trim_end();
    if matches!(stem, "con" | "prn" | "aux" | "nul" | "conin$" | "conout$") {
        return true;
    }
    // `COM¹` compte : Windows lit les exposants comme des chiffres.
    ["com", "lpt"].iter().any(|port| {
        stem.strip_prefix(port).is_some_and(|rest| {
            let mut chars = rest.chars();
            matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        })
    })
}

/// Vrai si le nom reçu portait des caractères invisibles : [`safe_file_name`] les retire, et il faut
/// le dire, parce qu'un nom honnête n'en a pas.
///
/// Sauf un : le sélecteur qui met un signe en couleur — « ❤️ » en porte un. Juste après un caractère
/// qui se voit, il ne cache rien ; seul, ou répété, si. De même pour la touche « 1️⃣ », et pour le
/// sélecteur qui choisit la forme d'un idéogramme dans un nom japonais.
pub fn hides_characters(name: Option<&str>) -> bool {
    let Some(name) = name else {
        return false;
    };
    let mut before = None;
    let mut rest = name.chars().peekable();
    while let Some(c) = rest.next() {
        let blank = hides_in_a_file_name(c);
        let chosen = before.is_some_and(|it: char| match c {
            EMOJI if it.is_ascii() => rest.peek() == Some(&'\u{20e3}'),
            EMOJI => !it.is_whitespace(),
            '\u{fe00}'..='\u{fe02}' | '\u{e0100}'..='\u{e01ef}' => matches!(
                it,
                '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{3ffff}'
            ),
            _ => false,
        });
        if blank && !chosen {
            return true;
        }
        before = (!blank).then_some(c);
    }
    false
}

/// Le sélecteur qui met en couleur le signe qui le précède.
const EMOJI: char = '\u{fe0f}';

/// Ce qui ne se voit pas dans un nom de **fichier** : plus large que [`is_invisible`], qui juge aussi
/// le nom d'une personne, où « Léa ❤️ » ne cache rien.
const fn hides_in_a_file_name(c: char) -> bool {
    is_invisible(c)
        || matches!(
            c,
            // Des voyelles khmères et des sélecteurs mongols, sans dessin à eux seuls.
            '\u{17b4}'
                | '\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                // Le motif braille vide : un blanc que `is_whitespace` ne connaît pas.
                | '\u{2800}'
                | '\u{fe00}'..=EMOJI
                | '\u{e0100}'..='\u{e01ef}'
        )
}

/// Un caractère qui ne se voit pas, sens d'écriture compris.
pub const fn is_invisible(c: char) -> bool {
    is_bidi(c)
        || matches!(
            c,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200d}'
                | '\u{2060}'..='\u{2065}'
                | '\u{206a}'..='\u{206f}'
                | '\u{3164}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// Pose la « marque du Web » : Windows avertit alors avant d'ouvrir, et Office ouvre en lecture
/// protégée. C'est un flux NTFS à côté du contenu, qui s'écrit par son chemin.
///
/// `ZoneId=3` et rien d'autre : ni expéditeur, ni message — le fichier peut être transmis.
///
/// **Windows peut retenir cette écriture** : quelques millisecondes d'ordinaire, vingt et une
/// secondes relevées sur une machine saturée d'écritures. Jamais sur le fil d'une interface.
#[cfg(windows)]
pub fn mark_from_internet(path: &Path) -> bool {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, b"[ZoneTransfer]\r\nZoneId=3\r\n").is_ok()
}

/// Rien à poser : cette marque n'existe que sous Windows.
#[cfg(not(windows))]
pub fn mark_from_internet(_path: &Path) -> bool {
    false
}
