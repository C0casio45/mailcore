//! L'encodage de ce qu'on écrit : le corps en lignes courtes, et les noms de fichier.
//!
//! ## Pourquoi un corps ne part pas brut
//!
//! Aucune ligne d'un message ne dépasse 998 octets — RFC 5322 §2.1.1, RFC 5321 §4.5.3.1.6 —, et
//! annoncer `8bit` n'en dispense pas. Un paragraphe tapé sans retour, ou la partie HTML d'un
//! message signé, qui tient sur **une** ligne, la dépassaient : selon le serveur, le message est
//! refusé après le transfert, ou la ligne est coupée au milieu d'un caractère.
//!
//! Et `8bit` suppose que le serveur annonce `8BITMIME`, qu'on ne demandait pas. Ce qui part est
//! donc toujours de l'ASCII en lignes courtes.

use std::fmt::Write as _;
use std::io::Write;

use base64::Engine as _;

use crate::compose::{Wrapping, encode_word, put};
use crate::error::Result;

/// La plus longue ligne écrite, hors `CRLF` : la borne de la RFC 5322 §2.1.1.
pub(crate) const LINE_MAX: usize = 998;

/// La longueur d'une ligne de quoted-printable, `=` de coupure compris — RFC 2045 §6.7.
const QP_LINE: usize = 76;

/// Comment une partie texte est transportée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transfer {
    /// Telle quelle : de l'ASCII en lignes courtes, lisible dans la source du message.
    Plain,
    /// Lisible à l'œil dès que le texte est surtout latin.
    QuotedPrintable,
    /// Plus court dès qu'un octet sur six est à échapper — arabe, hébreu, chinois.
    Base64,
}

impl Transfer {
    fn of(text: &str) -> Self {
        // Les caractères de contrôle ne survivent pas à tous les relais ; la tabulation, si.
        let clean = |it: u8| matches!(it, b'\t' | b'\r' | b'\n' | b' '..=b'~');
        let short = text.split("\r\n").all(|line| line.len() <= LINE_MAX);
        if short && text.bytes().all(clean) {
            return Self::Plain;
        }
        let escaped = text.bytes().filter(|it| !clean(*it) || *it == b'=').count();
        // Trois caractères par octet échappé contre un tiers de plus sur tout : l'égalité est à un
        // octet sur six.
        if escaped.saturating_mul(6) > text.len() {
            Self::Base64
        } else {
            Self::QuotedPrintable
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Plain => "7bit",
            Self::QuotedPrintable => "quoted-printable",
            Self::Base64 => "base64",
        }
    }
}

/// Écrit une partie texte : ses en-têtes, puis son corps, encodé s'il le faut.
pub(crate) fn write_text<W: Write>(sink: &mut W, subtype: &str, text: &str) -> Result<()> {
    let text = with_crlf(text);
    let transfer = Transfer::of(&text);
    put(
        sink,
        format!(
            "Content-Type: text/{subtype}; charset=utf-8\r\n\
             Content-Transfer-Encoding: {}\r\n\r\n",
            transfer.label()
        )
        .as_bytes(),
    )?;
    match transfer {
        Transfer::Plain => put(sink, text.as_bytes()),
        Transfer::QuotedPrintable => put(sink, quoted_printable(&text).as_bytes()),
        Transfer::Base64 => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
            let mut wrapped = Wrapping::new(sink);
            put(&mut wrapped, encoded.as_bytes())?;
            wrapped.finish()
        }
    }
}

/// Le texte avec les fins de ligne du protocole : `\n` nu et `\r` seul deviennent `CRLF`.
///
/// C'est ce que `Stuffing` fait de toute façon sur le fil. Le faire ici rend l'encodage juste —
/// une fois encodée, une fin de ligne n'est plus visible de personne —, et fait que la taille
/// annoncée par `SIZE` est celle qui voyage.
fn with_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 32);
    let mut chars = text.chars().peekable();
    while let Some(it) = chars.next() {
        match it {
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push_str("\r\n");
            }
            '\n' => out.push_str("\r\n"),
            other => out.push(other),
        }
    }
    out
}

/// Le quoted-printable de la RFC 2045 §6.7. L'entrée a ses fins de ligne en `CRLF`.
fn quoted_printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    for (index, line) in text.split("\r\n").enumerate() {
        if index > 0 {
            out.push_str("\r\n");
        }
        let mut column = 0;
        let bytes = line.as_bytes();
        for (at, byte) in bytes.iter().enumerate() {
            let literal = match byte {
                b'=' => false,
                // Un blanc en fin de ligne se fait retirer en route : il s'écrit `=20`.
                b' ' | b'\t' => at + 1 < bytes.len(),
                other => other.is_ascii_graphic(),
            };
            let width = if literal { 1 } else { 3 };
            // La place du `=` de coupure est gardée, et un `=XX` n'est jamais coupé.
            if column + width > QP_LINE - 1 {
                out.push_str("=\r\n");
                column = 0;
            }
            if literal {
                out.push(char::from(*byte));
            } else {
                // Écrire dans une `String` n'échoue pas.
                let _ = write!(out, "={byte:02X}");
            }
            column += width;
        }
    }
    out
}

/// Le plus long nom ASCII écrit d'un seul tenant.
const NAME_WHOLE: usize = 200;

/// Vrai si ce nom de fichier s'écrit entre guillemets, sans encodage.
fn plain_name(name: &str) -> bool {
    name.len() <= NAME_WHOLE && name.bytes().all(|it| matches!(it, b' '..=b'~'))
}

/// Le nom sans caractère de contrôle : chez le destinataire, il devient un nom de fichier.
fn visible(name: &str) -> String {
    name.replace(char::is_control, "_")
}

/// Un nom ordinaire, échappé.
fn escaped(name: &str) -> String {
    name.replace('\\', r"\\").replace('"', "\\\"")
}

/// Le paramètre `name` de `Content-Type`, pour les lecteurs qui ne connaissent que lui.
///
/// Un nom accentué y va en mots encodés, l'usage que ces lecteurs attendent. La forme normée est
/// dans `filename`, et c'est elle que les autres lisent.
pub(crate) fn name_parameter(name: &str) -> String {
    if plain_name(name) {
        return format!("; name=\"{}\"", escaped(name));
    }
    let words = encode_word(&visible(name)).replace(' ', "\r\n ");
    format!(";\r\n name=\"{words}\"")
}

/// Le paramètre `filename` d'une pièce jointe, chaque morceau sur sa ligne.
///
/// Un nom ASCII ordinaire s'écrit entre guillemets. Les autres prennent la forme de la RFC 2231,
/// `filename*=UTF-8''…` : un mot encodé entre guillemets est interdit par la RFC 2047 §5, et
/// certains lecteurs en affichent le code. Un nom long se découpe en `filename*0*`, `filename*1*`.
pub(crate) fn filename_parameter(name: &str) -> String {
    /// La valeur la plus longue d'un morceau encodé.
    const PIECE: usize = 60;

    if plain_name(name) {
        return format!("; filename=\"{}\"", escaped(name));
    }
    let mut pieces = vec![String::new()];
    // Par caractère, jamais par octet : des lecteurs décodent chaque morceau à part, et un caractère
    // coupé entre deux y perd ses deux moitiés.
    for it in visible(name).chars() {
        // `attribute-char` de la RFC 2231 §7, réduit à ce qui ne se discute nulle part.
        let encoded = if it.is_ascii_alphanumeric() || matches!(it, '-' | '.' | '_') {
            it.to_string()
        } else {
            it.encode_utf8(&mut [0; 4])
                .bytes()
                .map(|byte| format!("%{byte:02X}"))
                .collect()
        };
        match pieces.last_mut() {
            Some(last) if last.len() + encoded.len() <= PIECE => last.push_str(&encoded),
            _ => pieces.push(encoded),
        }
    }
    if let [only] = pieces.as_slice() {
        return format!(";\r\n filename*=UTF-8''{only}");
    }
    pieces
        .iter()
        .enumerate()
        .map(|(index, piece)| {
            let charset = if index == 0 { "UTF-8''" } else { "" };
            format!(";\r\n filename*{index}*={charset}{piece}")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Transfer, filename_parameter, quoted_printable, with_crlf};

    #[test]
    fn the_encoding_follows_the_content() {
        assert_eq!(Transfer::of("Bonjour.\r\n"), Transfer::Plain);
        assert_eq!(Transfer::of(&"x".repeat(998)), Transfer::Plain);
        assert_eq!(Transfer::of(&"x".repeat(999)), Transfer::QuotedPrintable);
        assert_eq!(
            Transfer::of("Réunion demain à dix heures."),
            Transfer::QuotedPrintable
        );
        assert_eq!(Transfer::of("فاتورة"), Transfer::Base64);
        assert_eq!(Transfer::of("a\0b"), Transfer::Base64);
    }

    #[test]
    fn quoted_printable_keeps_what_a_relay_would_change() {
        assert_eq!(quoted_printable("a = b"), "a =3D b");
        assert_eq!(quoted_printable("fin  \r\nsuite\t"), "fin =20\r\nsuite=09");
        assert_eq!(quoted_printable("été"), "=C3=A9t=C3=A9");
        // Soixante-seize colonnes au plus, `=` compris, et jamais au milieu d'un `=XX`.
        for size in 70..80 {
            let line = format!("{}é{}", "x".repeat(size), "y".repeat(100));
            let out = quoted_printable(&line);
            assert!(out.split("\r\n").all(|it| it.len() <= 76), "{out}");
            assert_eq!(out.replace("=\r\n", ""), quoted_whole(&line));
        }
    }

    /// Le même encodage sans coupure, pour comparer.
    fn quoted_whole(line: &str) -> String {
        line.replace('é', "=C3=A9")
    }

    #[test]
    fn line_ends_become_those_of_the_protocol() {
        assert_eq!(
            with_crlf("a\nb\r\nc\rd\r\r\ne"),
            "a\r\nb\r\nc\r\nd\r\n\r\ne"
        );
    }

    #[test]
    fn a_filename_is_quoted_or_encoded_never_both() {
        assert_eq!(filename_parameter("a b.pdf"), "; filename=\"a b.pdf\"");
        assert_eq!(
            filename_parameter("été.pdf"),
            ";\r\n filename*=UTF-8''%C3%A9t%C3%A9.pdf"
        );
        let long = filename_parameter(&"é".repeat(40));
        assert!(long.contains(" filename*0*=UTF-8''"), "{long}");
        assert!(long.contains(" filename*1*=%"), "{long}");
        assert!(!filename_parameter("a\r\nX: y").contains("\r\nX"));
    }
}
