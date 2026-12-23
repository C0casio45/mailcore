//! L'analyse MIME d'un message reçu, avec ses bornes.
//!
//! Toute lecture du **contenu** d'un message passe par [`parse`] : la moisson, l'index, l'ouverture,
//! le carnet, les vecteurs et l'enfant qui lit les PDF. Un message refusé y est un message illisible,
//! et chacun le traite déjà ainsi : il garde ses en-têtes et sa source, et n'a ni texte ni pièces.
//!
//! ## Ce qui est borné
//!
//! `mail-parser` cherche la frontière d'un `multipart` jusqu'au bout du message, et revient sur ses pas
//! s'il ne la trouve pas : autant de relectures que de `multipart` sans frontière. Et il range un
//! message joint dans celui qui le porte sans limite de profondeur, là où un arbre se libère en
//! descendant dans la pile. Enfin il recolle un paramètre écrit en morceaux — `filename*0=` — en
//! relisant tous ceux d'avant, à chaque morceau.
//!
//! ## Un compte, pas un nombre de pièces
//!
//! Un envoi groupé de mille messages a mille `multipart`, tous ordinaires : leur frontière est juste
//! après. [`scanned`] compte donc les **octets relus**. Chaque déclaration est lue par `mail-parser`
//! lui-même, sur ce seul champ : une seconde lecture écrite ici finirait par comprendre autre chose
//! que lui.

use mail_parser::{
    Encoding, HeaderName, HeaderValue, Message, MessageParser, MimeHeaders, PartType,
};
use memchr::memmem;

/// Les octets qu'on accepte de faire relire.
const MAX_SCANNED: usize = 2 * 1024 * 1024 * 1024;

/// Les messages joints les uns dans les autres.
const MAX_NESTED: usize = 64;

/// Les messages joints les uns dans les autres, quand il faut les décoder pour les compter.
const MAX_ENCODED: usize = 16;

/// Ce qui se lit à la place du corps d'un message illisible.
pub const UNREADABLE: &str =
    "Le contenu de ce message n'a pas pu être lu. Sa source reste affichable.";

/// Analyse un message, ou rend `None` s'il est illisible ou s'il coûterait trop cher à lire.
///
/// Ses en-têtes se lisent alors par [`headers`].
#[must_use]
pub fn parse(raw: &[u8]) -> Option<Message<'_>> {
    let parsed = bounded(raw, MAX_ENCODED, &mut { MAX_SCANNED });
    if parsed.is_err() {
        tracing::warn!(octets = raw.len(), "message trop coûteux à analyser");
    }
    parsed.ok().flatten()
}

/// Les seuls en-têtes d'un message : objet, dates, adresses et identifiants.
///
/// Ceux qui décrivent le contenu — `Content-Type` et les autres — ne sont pas analysés : ce sont eux
/// qui peuvent coûter cher, et personne n'en a besoin sans le contenu.
#[must_use]
pub fn headers(raw: &[u8]) -> Option<Message<'_>> {
    MessageParser::new()
        .with_date_headers()
        .with_address_headers()
        .with_message_ids()
        .header_text(HeaderName::Subject)
        .parse_headers(raw)
}

/// Tous les en-têtes d'un message, `Content-Type` compris, sans lire son contenu.
///
/// Le second terme est vrai si ceux qui décrivent le contenu coûteraient trop cher : les autres se
/// lisent alors par [`headers`], et `Content-Type` garde son type sans ses paramètres.
#[must_use]
pub fn headers_and_type(raw: &[u8]) -> (Option<Message<'_>>, bool) {
    // L'analyseur ne reçoit que ce qui a été compté.
    let head = &raw[..end_of_headers(raw, 0)];
    let counted = boundaries(head, &head.to_ascii_lowercase(), &mut { MAX_SCANNED });
    if counted.is_ok() {
        return (MessageParser::default().parse_headers(head), false);
    }
    tracing::warn!(octets = raw.len(), "en-têtes trop coûteux à analyser");
    let mut parsed = headers(head);
    for header in parsed.iter_mut().flat_map(|it| &mut it.parts) {
        for header in &mut header.headers {
            if header.name == HeaderName::ContentType {
                header.value = type_alone(&header.value);
            }
        }
    }
    (parsed, true)
}

/// Le type que déclare un `Content-Type` laissé brut, lu par l'analyseur sur ce qui précède le
/// premier paramètre.
fn type_alone(value: &HeaderValue<'_>) -> HeaderValue<'static> {
    let declared = value.as_text().unwrap_or_default();
    let kind = declared.split(';').next().unwrap_or_default();
    let alone = format!("Content-Type: {}\r\n\r\n", kind.trim());
    MessageParser::default()
        .parse_headers(&alone)
        .and_then(|it| it.header(HeaderName::ContentType).cloned())
        .map_or(HeaderValue::Empty, HeaderValue::into_owned)
}

/// Le message passe une borne.
struct TooCostly;

/// `left` est ce qui reste à relire, pour le message entier, pièces comprises.
fn bounded<'a>(
    raw: &'a [u8],
    encoded: usize,
    left: &mut usize,
) -> Result<Option<Message<'a>>, TooCostly> {
    let lower = raw.to_ascii_lowercase();
    let declared = boundaries(raw, &lower, left)?;
    let spent = scanned(raw, &declared, *left);
    *left = left.checked_sub(spent).ok_or(TooCostly)?;
    // Un message joint encodé ne se voit pas d'ici. On le fait donc trouver sans le faire ouvrir, et
    // il passe à son tour par les mêmes bornes.
    if has_encoded_messages(&lower) {
        let closed = Closed::new(raw, &lower, &declared, left)?;
        if let Some(parsed) = shallow(MessageParser::default().parse(&closed.raw))? {
            closed.check(raw, &parsed, encoded, left)?;
        }
    }
    shallow(MessageParser::default().parse(raw))
}

/// Refuse un arbre trop profond, et le défait **à plat** : le laisser se libérer tout seul viderait
/// la pile du fil, ce qui arrête le processus.
fn shallow(message: Option<Message<'_>>) -> Result<Option<Message<'_>>, TooCostly> {
    let Some(message) = message else {
        return Ok(None);
    };
    if !deeper_than(&message, MAX_NESTED) {
        return Ok(Some(message));
    }
    let mut left = vec![message];
    while let Some(mut message) = left.pop() {
        for part in &mut message.parts {
            if let PartType::Message(inner) = std::mem::take(&mut part.body) {
                left.push(inner);
            }
        }
    }
    Err(TooCostly)
}

fn deeper_than(message: &Message<'_>, levels: usize) -> bool {
    message.parts.iter().any(|part| match &part.body {
        PartType::Message(inner) => levels == 0 || deeper_than(inner, levels - 1),
        _ => false,
    })
}

/// Combien d'octets l'analyseur relirait pour chercher les frontières, au plus.
///
/// S'arrête à `most` : au-delà, le nombre dit seulement qu'il est passé.
fn scanned(raw: &[u8], declared: &[Declared], most: usize) -> usize {
    let mut total = 0usize;
    for it in declared {
        let body = end_of_headers(raw, it.at);
        let line = [b"--", it.boundary.as_slice()].concat();
        let end = memmem::find(&raw[body..], &line).map_or(raw.len(), |found| body + found);
        total = total.saturating_add(end - it.at);
        if total > most {
            break;
        }
    }
    total
}

/// La frontière qu'un champ `Content-Type` déclare.
struct Declared {
    /// Le début du champ, après son nom.
    at: usize,
    boundary: Vec<u8>,
}

/// Toutes les frontières déclarées, où que ce soit. Un texte qui cite un en-tête en donne une de
/// trop, ce qui ne coûte qu'un compte.
fn boundaries(raw: &[u8], lower: &[u8], left: &mut usize) -> Result<Vec<Declared>, TooCostly> {
    let mut out = Vec::new();
    for colon in memchr::memchr_iter(b':', lower) {
        let kind = is_named(&lower[..colon], b"content-type");
        if !kind && !is_named(&lower[..colon], b"content-disposition") {
            continue;
        }
        let at = colon + 1;
        let field = &raw[at..end_of_field(raw, at)];
        // Recoller un paramètre écrit en morceaux relit tous les autres : la longueur du champ, à
        // chaque marque de morceau.
        let marks = memchr::memchr2_iter(b'*', b'\'', field).count();
        let cost = field.len().saturating_mul(marks + 1);
        *left = left.checked_sub(cost).ok_or(TooCostly)?;
        if kind && let Some(boundary) = boundary_in(field) {
            out.push(Declared { at, boundary });
        }
    }
    Ok(out)
}

/// Vrai si ce qui précède un `:` est ce nom de champ. Comme l'analyseur, on ignore les blancs, même
/// au milieu du nom.
fn is_named(before: &[u8], name: &[u8]) -> bool {
    let mut read = before
        .iter()
        .rev()
        .take_while(|byte| **byte != b'\n')
        .filter(|byte| !byte.is_ascii_whitespace());
    name.iter().rev().all(|byte| read.next() == Some(byte))
}

/// La frontière d'un `multipart`, telle que l'analyseur la lit.
fn boundary_in(field: &[u8]) -> Option<Vec<u8>> {
    let alone = [b"Content-Type:", field, b"\r\n\r\n"].concat();
    let parsed = MessageParser::default().parse_headers(&alone)?;
    let kind = parsed.content_type()?;
    if !kind.ctype().eq_ignore_ascii_case("multipart") {
        return None;
    }
    let boundary = kind.attribute("boundary")?;
    (!boundary.is_empty()).then(|| boundary.as_bytes().to_vec())
}

/// La fin du champ d'en-tête : la première fin de ligne qu'aucun blanc ne prolonge.
fn end_of_field(raw: &[u8], from: usize) -> usize {
    memchr::memchr_iter(b'\n', &raw[from..])
        .map(|at| from + at)
        .find(|at| !matches!(raw.get(at + 1), Some(b' ' | b'\t')))
        .unwrap_or(raw.len())
}

/// Le début du corps : après la première ligne vide.
fn end_of_headers(raw: &[u8], from: usize) -> usize {
    memchr::memchr_iter(b'\n', &raw[from..])
        .map(|at| from + at + 1)
        .find_map(|at| match raw.get(at..) {
            Some([b'\n', ..]) => Some(at + 1),
            Some([b'\r', b'\n', ..]) => Some(at + 2),
            _ => None,
        })
        .unwrap_or(raw.len())
}

/// Vrai si le message peut porter un message joint encodé.
fn has_encoded_messages(lower: &[u8]) -> bool {
    // `=?` : l'encodage peut être écrit lui-même en mot encodé.
    let encoded = |block: &[u8]| {
        [&b"base64"[..], b"quoted-printable", b"=?"]
            .iter()
            .any(|word| memmem::find(block, word).is_some())
    };
    // `Message-ID` n'est pas un type.
    let message = |block: &[u8]| {
        memmem::find_iter(block, b"message")
            .any(|at| !matches!(block.get(at + 7), Some(b'-' | b'a'..=b'z' | b'0'..=b'9')))
    };
    if !encoded(lower) {
        return false;
    }
    // Dans un `multipart/digest`, une pièce qui ne dit rien est un message.
    let mut found = memmem::find(lower, b"digest").is_some();
    let mut start = 0;
    while !found && start < lower.len() {
        let end = end_of_headers(lower, start);
        found = message(&lower[start..end]) && encoded(&lower[start..end]);
        start = end;
    }
    found
}

/// Le même message, où aucun message joint ne sera ouvert : `message` et `digest` y ont une autre
/// dernière lettre.
///
/// Ils changent **partout**, corps compris, pour qu'une frontière qui en contient un change dans sa
/// déclaration et dans le corps à la fois. Le contenu des pièces se lit donc dans l'original, où tout
/// est à la même place.
struct Closed {
    raw: Vec<u8>,
    letter: u8,
}

impl Closed {
    /// Refuse un message dont la copie n'aurait pas les mêmes pièces que lui.
    fn new(
        raw: &[u8],
        lower: &[u8],
        declared: &[Declared],
        left: &mut usize,
    ) -> Result<Self, TooCostly> {
        // Une lettre qui ne forme aucun mot déjà présent.
        let letter = *b"xqjkwz"
            .iter()
            .find(|letter| !contains_closed(lower, **letter))
            .ok_or(TooCostly)?;
        let mut copy = raw.to_vec();
        close(&mut copy, lower, letter);

        let again = boundaries(&copy, &copy.to_ascii_lowercase(), left)?;
        let same = again.len() == declared.len()
            && declared.iter().zip(&again).all(|(before, after)| {
                let lower = before.boundary.to_ascii_lowercase();
                let mut expected = before.boundary.clone();
                close(&mut expected, &lower, letter);
                before.at == after.at
                    && expected == after.boundary
                    && !contains_closed(&lower, letter)
            });
        if !same {
            return Err(TooCostly);
        }
        Ok(Self { raw: copy, letter })
    }

    /// Fait passer les bornes à chaque message gardé fermé.
    ///
    /// La récursion est bornée : l'arbre sort de [`shallow`], et `encoded` descend.
    fn check(
        &self,
        raw: &[u8],
        message: &Message<'_>,
        encoded: usize,
        left: &mut usize,
    ) -> Result<(), TooCostly> {
        let closed = [b"messag", &[self.letter][..]].concat();
        for (rank, part) in message.parts.iter().enumerate() {
            // Une pièce sans type n'est un message que dans un `multipart/digest` ; la première est le
            // message lui-même.
            let is_message = part.content_type().map_or(rank > 0, |it| {
                it.ctype().as_bytes().eq_ignore_ascii_case(&closed)
            });
            if !is_message || matches!(part.body, PartType::Multipart(_)) {
                continue;
            }
            let range = part.offset_body as usize..part.offset_end as usize;
            let body = raw.get(range).unwrap_or_default();
            let encoded = encoded.checked_sub(1).ok_or(TooCostly)?;
            let name = match part.encoding {
                Encoding::None => {
                    bounded(body, encoded, left)?;
                    continue;
                }
                Encoding::Base64 => "base64",
                Encoding::QuotedPrintable => "quoted-printable",
            };
            let head = format!(
                "Content-Type: application/octet-stream\r\nContent-Transfer-Encoding: {name}\r\n\r\n"
            );
            let alone = [head.as_bytes(), body].concat();
            if let Some(decoded) = MessageParser::default().parse(&alone)
                && let Some(part) = decoded.parts.first()
            {
                bounded(part.contents(), encoded, left)?;
            }
        }
        Ok(())
    }
}

/// Change la dernière lettre de `message` et de `digest`. `lower` est le même texte en minuscules.
fn close(text: &mut [u8], lower: &[u8], letter: u8) {
    for word in [&b"message"[..], b"digest"] {
        for at in memmem::find_iter(lower, word) {
            text[at + word.len() - 1] = letter;
        }
    }
}

fn contains_closed(lower: &[u8], letter: u8) -> bool {
    [&b"messag"[..], b"diges"]
        .iter()
        .any(|word| memmem::find(lower, &[word, &[letter][..]].concat()).is_some())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;

    /// Un message dont chaque pièce annonce une frontière qui n'arrive jamais.
    pub(crate) fn without_boundaries(parts: usize) -> String {
        format!(
            "From: Marie <marie@exemple.invalid>\r\nSubject: devis\r\n\
             Content-Type: multipart/mixed; boundary=A\r\n\r\n{}--A--\r\n",
            "--A\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\nx\r\n".repeat(parts)
        )
    }

    /// En `quoted-printable`, les noms de champ cachés aussi : du dehors, on ne voit aucune
    /// déclaration.
    fn quoted(inner: &str) -> String {
        inner
            .replace('=', "=3D")
            .replace("Content-Type", "=43ontent-Type")
    }

    /// Le même message, joint à un autre et encodé.
    fn enclosed(kind: &str, part: &str, inner: &str) -> String {
        format!(
            "Subject: tr\r\nContent-Type: multipart/{kind}; boundary=\"dehors\"\r\n\r\n\
             --dehors\r\n{part}\r\n\r\n{}\r\n--dehors--\r\n",
            quoted(inner)
        )
    }

    const ENCODED: &str = "Content-Type: message/rfc822\r\n\
                           Content-Transfer-Encoding: quoted-printable";

    #[test]
    fn boundaries_that_never_come_are_refused_and_the_headers_stay() {
        let raw = without_boundaries(12_000);
        let started = mailbound::ThreadClock::start();
        assert!(parse(raw.as_bytes()).is_none());
        assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
        assert_eq!(headers(raw.as_bytes()).unwrap().subject(), Some("devis"));
        // Le même, court, se lit.
        assert!(parse(without_boundaries(50).as_bytes()).is_some());
    }

    #[test]
    fn an_encoded_message_is_counted_like_the_others() {
        let silent = "Content-Transfer-Encoding: quoted-printable";
        // L'encodage écrit en mot encodé, et une frontière qui contient le mot changé.
        let disguised = "Content-Type: message/rfc822\r\n\
                         Content-Transfer-Encoding: =?utf-8?q?quoted=2Dprintable?=";
        for (kind, part) in [("mixed", ENCODED), ("digest", silent), ("mixed", disguised)] {
            let large = enclosed(kind, part, &without_boundaries(12_000));
            assert!(parse(large.as_bytes()).is_none(), "{kind} {part}");
            let named = large.replace("dehors", "message-dehors");
            assert!(parse(named.as_bytes()).is_none(), "{kind} {part}");
            let small = enclosed(kind, part, &without_boundaries(50));
            let read = parse(small.as_bytes()).unwrap();
            assert!(read.parts[1].message().is_some(), "{kind} {part}");
        }
        let twice = enclosed("mixed", ENCODED, &without_boundaries(12_000));
        let twice = twice.replace("dehors", "dedans");
        assert!(parse(enclosed("mixed", ENCODED, &twice).as_bytes()).is_none());
        // Beaucoup de messages, dont aucun ne passe la borne à lui seul.
        let inner = quoted(&without_boundaries(4_000));
        let many = format!("--dehors\r\n{ENCODED}\r\n\r\n{inner}\r\n").repeat(12);
        let many =
            format!("Content-Type: multipart/mixed; boundary=dehors\r\n\r\n{many}--dehors--\r\n");
        assert!(parse(many.as_bytes()).is_none());
    }

    #[test]
    fn messages_nested_without_end_are_refused_without_emptying_the_stack() {
        let nested = |levels: usize| {
            format!(
                "Subject: dehors\r\n{}Subject: dedans\r\n\r\nx\r\n",
                "Content-Type: message/rfc822\r\n\r\n".repeat(levels)
            )
        };
        assert!(parse(nested(100_000).as_bytes()).is_none());
        assert!(parse(enclosed("mixed", ENCODED, &nested(100_000)).as_bytes()).is_none());
        assert!(parse(nested(30).as_bytes()).is_some());
    }

    #[test]
    fn a_parameter_in_too_many_pieces_is_refused_and_the_headers_stay() {
        let field = |pieces: usize| {
            let all: String = (0..pieces).map(|i| format!(" a{i}*1=b;\r\n")).collect();
            format!("Content-Type: text/plain;\r\n{all} x=y\r\n")
        };
        let started = mailbound::ThreadClock::start();
        for before in ["", ":", " \t"] {
            let raw = format!("{before}{}Subject: devis\r\n\r\nx\r\n", field(60_000));
            assert!(parse(raw.as_bytes()).is_none(), "{before:?}");
            assert_eq!(headers(raw.as_bytes()).unwrap().subject(), Some("devis"));
        }
        assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
        // Un nom de fichier coupé en vingt se lit, et se recolle.
        let name: String = (0..20).map(|i| format!(" name*{i}=ab;\r\n")).collect();
        let raw = format!("Content-Type: text/plain;\r\n{name} x=y\r\n\r\nx\r\n");
        let read = parse(raw.as_bytes()).unwrap();
        let kind = read.parts[0].content_type().unwrap();
        assert_eq!(kind.attribute("name").map(str::len), Some(40));
    }

    /// Un type trop coûteux à lire se connaît quand même, et rien d'autre ne se perd.
    #[test]
    fn a_costly_type_is_known_without_its_parameters() {
        let pieces: String = (0..60_000).map(|i| format!(" a{i}*1=b;\r\n")).collect();
        for (written, expected) in [
            ("multipart/mixed; boundary=z;", Some("mixed")),
            ("Multipart/MIXED (a) ;", Some("mixed")),
            ("text/plain;", Some("plain")),
            (";", None),
        ] {
            let raw =
                format!("Content-Type: {written}\r\n{pieces} x=y\r\nSubject: devis\r\n\r\nx\r\n");
            let (read, costly) = headers_and_type(raw.as_bytes());
            let read = read.unwrap();
            assert!(costly, "{written}");
            assert_eq!(read.subject(), Some("devis"));
            let kind = read.content_type().and_then(|it| it.subtype());
            assert_eq!(
                kind.map(str::to_ascii_lowercase).as_deref(),
                expected,
                "{written}"
            );
        }
    }

    /// Un gros envoi ordinaire : mille messages transférés, chacun avec son `multipart` et ses
    /// pièces. Il se lit comme `mail-parser` seul le lirait, et ne coûte presque rien.
    #[test]
    fn a_large_ordinary_message_is_far_below_the_bounds() {
        let piece = format!(
            "Content-Type: image/png; name=\"a.png\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{}\r\n",
            "QUJD".repeat(500)
        );
        let forwarded = |i: usize| {
            let line = format!("----=_Part_{i}_boundary");
            format!(
                "--dehors\r\nContent-Type: message/rfc822\r\n\r\nSubject: message {i}\r\n\
                 Content-Type: multipart/related;\r\n\ttype=\"multipart/alternative\"; boundary=\"{line}\"\r\n\
                 \r\n--{line}\r\nContent-Type: text/html\r\n\r\n<p>multipart, boundary</p>\r\n\
                 --{line}\r\n{piece}--{line}--\r\n"
            )
        };
        let all: String = (0..1_000).map(forwarded).collect();
        let raw = format!(
            "Content-Type: multipart/mixed; boundary=\"dehors\"\r\n\r\n{all}--dehors--\r\n"
        );
        let spent = cost(&raw);
        assert!(spent < raw.len(), "{spent}");
        let alone = MessageParser::default().parse(raw.as_bytes()).unwrap();
        assert_eq!(alone.parts.len(), 1_001);
        assert_eq!(parse(raw.as_bytes()).unwrap(), alone);
    }

    fn cost(raw: &str) -> usize {
        let raw = raw.as_bytes();
        let mut left = usize::MAX;
        let declared = boundaries(raw, &raw.to_ascii_lowercase(), &mut left)
            .ok()
            .unwrap();
        (usize::MAX - left) + scanned(raw, &declared, usize::MAX)
    }

    /// Aucune façon d'écrire la déclaration ne fait compter moins que ce que l'analyseur relit.
    #[test]
    fn a_declaration_written_oddly_is_counted_as_the_parser_reads_it() {
        for odd in [
            "Con tent - Type : multipart/mixed; boundary=z",
            ": Content-Type: MULTIPART/mixed (x);\r\n\tBoundary=\"z\"",
            "Content-Type: multipart/mixed; boundary*0=z",
            "Content-Type: multipart/mixed; boundary*=utf-8''%7A",
            "Content-Type: multipart/mixed; boundary=\"\\z\"",
            "Content-Type: multipart/mixed; x=\"; boundary=A\"; boundary=z",
        ] {
            let part = format!("--A\r\n{odd}\r\n\r\nx\r\n");
            let raw = format!(
                "Content-Type: multipart/mixed; boundary=A\r\n\r\n{}--A--\r\n",
                part.repeat(100)
            );
            // Chaque pièce fait relire tout ce qui la suit.
            assert!(cost(&raw) > part.len() * 4_900, "{odd}");
        }
    }

    /// La copie où les messages joints restent fermés ne se laisse pas tromper sur leur contenu.
    #[test]
    fn the_words_that_are_changed_cannot_hide_a_message() {
        // La frontière du contenu contient le mot, et le mot changé suit chaque pièce.
        let part = "--A\r\nContent-Type: multipart/mixed; boundary=digest\r\n\r\n--digesx\r\n";
        let inner = format!(
            "Content-Type: multipart/mixed; boundary=A\r\n\r\n{}--A--\r\n",
            part.repeat(12_000)
        );
        let raw = enclosed("mixed", ENCODED, &inner);
        assert!(parse(raw.as_bytes()).is_none());
        // La même ruse dehors, la déclaration écrite sans le mot.
        let inner = without_boundaries(12_000);
        let raw = enclosed("mixed", ENCODED, &inner)
            .replace("--dehors", "--digest")
            .replace("\"dehors\"", "\"x\"; boundary*=utf-8''dige%73t")
            .replace("; boundary=\"x\"", "");
        assert!(parse(raw.as_bytes()).is_none());
    }
}
