//! L'analyse MIME d'un message reçu, avec ses bornes.
//!
//! Toute lecture du **contenu** d'un message passe par [`parse`] : la moisson, l'index, l'ouverture,
//! le carnet, les vecteurs et l'enfant qui lit les PDF.
//!
//! ## Rien n'est refusé
//!
//! `mail-parser` revient sur ses pas à trois endroits, et recopie à un quatrième :
//!
//! - il cherche la frontière d'un `multipart` jusqu'au bout du message, et recommence plus loin s'il ne
//!   la trouve pas ;
//! - il lit un mot encodé jusqu'au bout du champ, et recommence au suivant s'il n'est pas fermé ;
//! - il recolle un paramètre écrit en morceaux — `filename*0=` — en relisant ceux d'avant ;
//! - un message joint **encodé** est décodé, et chaque message qu'il contient garde une copie du tout.
//!
//! On ne refuse pas le message pour autant : on lui donne une copie **de même longueur** où ce qui
//! coûterait trop cher est désamorcé ([`Reading`]). Un champ démesuré y est coupé, un message joint y
//! reste un fichier. Tout est à la même place, donc le reste se lit comme dans l'original.
//!
//! ## Une seule façon de se tromper
//!
//! Le parcours ne regarde que les endroits où `mail-parser` peut lire des en-têtes : le début, ce qui
//! suit une frontière déclarée, et le début d'un message joint. Il en voit parfois un de trop — une
//! frontière périmée citée dans un texte —, jamais un de moins : il compte alors un peu trop. Ce que
//! dit un bloc est lu par `mail-parser` lui-même.

use std::borrow::Cow;
use std::collections::HashMap;

use mail_parser::{
    ContentType, Encoding, Header, HeaderName, HeaderValue, Message, MessageParser, MimeHeaders,
    PartType,
};
use memchr::memmem;

/// Les messages joints les uns dans les autres. Un arbre se libère en descendant dans la pile.
const MAX_NESTED: usize = 64;

/// Les messages encodés les uns dans les autres que `mail-parser` ouvre. Les suivants restent des
/// fichiers.
const OPENED_ENCODED: usize = 3;

/// La norme dit 70. Au-delà, l'analyseur compare toute la frontière à chaque tiret du message.
const MAX_BOUNDARY: usize = 256;

/// Un champ d'en-tête : dix mille destinataires y tiennent.
const MAX_FIELD: usize = 1024 * 1024;

/// Ce qu'une lecture peut encore dépenser, pour le message entier, pièces comprises.
struct Budget {
    /// Les octets de champs relus.
    fields: usize,
    /// Les octets relus pour chercher une frontière absente.
    rescans: usize,
    /// Les octets recopiés pour des messages joints.
    copies: usize,
    /// Ce que l'analyse range en mémoire : pièces, champs, adresses, paramètres.
    pieces: usize,
    /// Ce que coûte ce parcours lui-même.
    work: usize,
}

impl Budget {
    fn new(len: usize) -> Self {
        Self {
            fields: 64 << 20,
            rescans: 256 << 20,
            copies: 64 << 20,
            pieces: 4_000_000,
            work: (128 << 20) + len.saturating_mul(2),
        }
    }
}

/// Un budget est épuisé.
struct Spent;

fn spend(left: &mut usize, cost: usize) -> Result<(), Spent> {
    if let Some(rest) = left.checked_sub(cost) {
        *left = rest;
        return Ok(());
    }
    *left = 0;
    Err(Spent)
}

/// Ce qui se lit à la place du corps d'un message illisible.
pub const UNREADABLE: &str =
    "Le contenu de ce message n'a pas pu être lu. Sa source reste affichable.";

/// Analyse un message. `None` s'il n'a aucun en-tête.
///
/// Un message qui coûterait trop cher à lire en entier se lit en partie : ses messages joints
/// deviennent des fichiers, et au pire son contenu entier est un seul texte.
#[must_use]
pub fn parse(raw: &[u8]) -> Option<Message<'_>> {
    parse_within(raw, &mut Budget::new(raw.len()))
}

fn parse_within<'a>(raw: &'a [u8], budget: &mut Budget) -> Option<Message<'a>> {
    let reading = Reading::of(raw, budget).and_then(|mut it| {
        it.settle(budget)?;
        Ok(it)
    });
    let mut reading = reading.unwrap_or_else(|_| Reading::flat(raw));
    if !reading.changed {
        return MessageParser::default().parse(raw);
    }
    tracing::warn!(
        octets = raw.len(),
        "message trop coûteux à lire en entier : lu en partie"
    );
    let mut parsed = MessageParser::default().parse(&*reading.raw)?;
    // Le parcours voit plus de blocs que l'analyseur : ce qu'il a changé dans un texte y serait lu.
    let mut quoted = reading.edits.clone();
    forget_read(&parsed, &mut quoted);
    if !quoted.is_empty() {
        drop(parsed);
        for edit in quoted.values() {
            let word = edit.at..edit.at + edit.kind.words().0.len();
            reading.raw.to_mut()[word.clone()].copy_from_slice(&raw[word]);
        }
        parsed = MessageParser::default().parse(&*reading.raw)?;
    }
    let mut message = detached(parsed);
    restore(&mut message, raw, &reading.edits);
    Some(message)
}

/// Les seuls en-têtes d'un message : objet, dates, adresses et identifiants.
#[must_use]
pub fn headers(raw: &[u8]) -> Option<Message<'_>> {
    let parser = MessageParser::new()
        .with_date_headers()
        .with_address_headers()
        .with_message_ids()
        .header_text(HeaderName::Subject);
    headers_by(&parser, raw).0
}

/// Tous les en-têtes d'un message, `Content-Type` compris, sans lire son contenu.
///
/// Le second terme est vrai s'il a fallu en couper un, trop cher à lire.
#[must_use]
pub fn headers_and_type(raw: &[u8]) -> (Option<Message<'_>>, bool) {
    headers_by(&MessageParser::default(), raw)
}

fn headers_by<'a>(parser: &MessageParser, raw: &'a [u8]) -> (Option<Message<'a>>, bool) {
    let mut reading = Reading::new(raw);
    let body = reading.defuse(0, &mut Budget::new(0));
    if !reading.changed {
        return (parser.parse_headers(raw), false);
    }
    let parsed = parser.parse_headers(&reading.raw[..body]);
    (parsed.map(Message::into_owned), true)
}

/// Le type d'une pièce, changé dans la copie.
#[derive(Clone, Copy, PartialEq)]
enum Retype {
    /// Un `multipart` sans frontière utilisable est un texte : c'est ce que `mail-parser` en fait,
    /// après l'avoir cherchée.
    Unbounded,
    /// Un `multipart` que **nous** renonçons à ouvrir : son texte entier se lit comme un corps, là où
    /// `mail-parser` en ferait une pièce.
    Whole,
    /// Un message joint qui reste un fichier.
    Closed,
    /// Un `multipart/digest`, où une pièce sans type serait un message.
    Listed,
}

impl Retype {
    /// Le mot changé, et ce qui le remplace, à la même longueur.
    fn words(self) -> (&'static [u8], &'static [u8]) {
        match self {
            Self::Unbounded | Self::Whole => (b"multipart", b"text     "),
            Self::Closed => (b"message", b"messagx"),
            Self::Listed => (b"digest", b"mixed "),
        }
    }

    /// Vrai si le type lu est bien celui qu'on voulait écrire.
    fn is_done(self, kind: &ContentType<'_>) -> bool {
        match self {
            Self::Unbounded | Self::Whole => kind.ctype() == "text",
            Self::Closed => kind.ctype() == "messagx",
            Self::Listed => kind.ctype() == "multipart" && kind.subtype() == Some("mixed"),
        }
    }
}

/// Un type changé, et la place du mot.
#[derive(Clone, Copy)]
struct Edit {
    kind: Retype,
    at: usize,
}

/// La place d'un champ `Content-Type`, après son nom.
#[derive(Clone, Copy)]
struct Field {
    start: usize,
    end: usize,
}

/// Un `multipart` dont la frontière n'a pas encore été vue.
struct Awaiting {
    body: usize,
    field: Field,
}

#[derive(Default)]
struct Boundary {
    awaiting: Vec<Awaiting>,
    /// Un `multipart/digest` l'a déclarée.
    digest: bool,
}

/// Les frontières déclarées jusqu'ici.
#[derive(Default)]
struct Boundaries {
    known: HashMap<Vec<u8>, usize>,
    entries: Vec<Boundary>,
    /// Les longueurs à essayer, selon le premier octet.
    lengths: HashMap<u8, Vec<usize>>,
}

impl Boundaries {
    fn declare(&mut self, boundary: Vec<u8>, digest: bool, awaiting: Awaiting) {
        let Some(first) = boundary.first().copied() else {
            return;
        };
        let lengths = self.lengths.entry(first).or_default();
        if !lengths.contains(&boundary.len()) {
            lengths.push(boundary.len());
        }
        let entries = &mut self.entries;
        let rank = *self.known.entry(boundary).or_insert_with(|| {
            entries.push(Boundary::default());
            entries.len() - 1
        });
        entries[rank].awaiting.push(awaiting);
        entries[rank].digest |= digest;
    }

    /// Les frontières écrites au début de `text`, avec leur longueur. Il peut y en avoir plusieurs :
    /// l'une commence l'autre.
    fn at(&self, text: &[u8], work: &mut usize) -> Result<Vec<(usize, usize)>, Spent> {
        let mut out = Vec::new();
        for len in text
            .first()
            .and_then(|first| self.lengths.get(first))
            .into_iter()
            .flatten()
        {
            spend(work, *len)?;
            if let Some(rank) = text.get(..*len).and_then(|it| self.known.get(it)) {
                out.push((*rank, *len));
            }
        }
        Ok(out)
    }
}

/// Ce que dit un bloc d'en-têtes.
enum Block {
    Multipart {
        boundary: Vec<u8>,
        digest: bool,
        field: Field,
    },
    Message {
        field: Field,
    },
    Untyped,
    Other,
}

/// Un message, et ce qu'il a fallu y changer pour le lire.
struct Reading<'a> {
    raw: Cow<'a, [u8]>,
    changed: bool,
    /// Les types changés, par le début de leur champ.
    edits: HashMap<usize, Edit>,
    /// Les messages joints que `mail-parser` ouvrirait, au plus.
    openings: usize,
    /// Les champs qui en déclarent un en clair, et ceux qui en déclarent un encodé.
    plain: Vec<Field>,
    encoded: Vec<Field>,
    digests: Vec<Field>,
}

impl<'a> Reading<'a> {
    fn new(raw: &'a [u8]) -> Self {
        Self {
            raw: Cow::Borrowed(raw),
            changed: false,
            edits: HashMap::new(),
            openings: 0,
            plain: Vec::new(),
            encoded: Vec::new(),
            digests: Vec::new(),
        }
    }

    /// Le dernier recours : les en-têtes, et tout le reste en un seul texte.
    fn flat(raw: &'a [u8]) -> Self {
        let mut reading = Self::new(raw);
        let body = reading.defuse(0, &mut Budget::new(0));
        let done = match reading.block(0, body).0 {
            Block::Multipart { field, .. } => reading.retype(field, Retype::Whole),
            Block::Message { field } => reading.retype(field, Retype::Closed),
            Block::Untyped | Block::Other => true,
        };
        if !done && let Some(first) = reading.raw.to_mut().first_mut() {
            // Un type qu'on ne sait pas changer : le message perd ses en-têtes, pas son texte.
            *first = b'\n';
        }
        reading.changed = true;
        reading
    }

    /// Parcourt un message et désamorce ce qui ferait relire l'analyseur.
    ///
    /// Les messages joints encodés sont relevés, pas encore examinés : voir [`Reading::settle`].
    fn of(raw: &'a [u8], budget: &mut Budget) -> Result<Self, Spent> {
        let mut reading = Self::new(raw);
        let mut known = Boundaries::default();
        // Une pièce encodée sans type, dans un `multipart/digest` : un message que la norme interdit.
        let mut silent = reading.follow(0, false, &mut known, budget)?;
        let mut from = 0;
        while !known.entries.is_empty()
            && let Some(found) = memmem::find(&reading.raw[from..], b"--")
        {
            let dashes = from + found;
            from = dashes + 1;
            let after = dashes + 2;
            for (rank, len) in known.at(&reading.raw[after..], &mut budget.work)? {
                let entry = &mut known.entries[rank];
                entry.awaiting.retain(|it| it.body > dashes);
                let digest = entry.digest;
                let (first, next) = (
                    after_first(&reading.raw, after + len),
                    after_next(&reading.raw, after + len),
                );
                // Les deux ne diffèrent que devant un blanc que personne n'écrit. L'analyseur ne lit que
                // l'une ; l'autre ne coûte qu'un compte.
                let starts = [Some(first), (next != first).then_some(next)];
                for start in starts.into_iter().flatten() {
                    silent |= reading.follow(start, digest, &mut known, budget)?;
                }
            }
        }
        let missing: Vec<Awaiting> = known
            .entries
            .into_iter()
            .flat_map(|it| it.awaiting)
            .collect();
        let cost = missing.iter().fold(0usize, |sum, it| {
            sum.saturating_add(raw.len() - it.body.min(raw.len()))
        });
        if spend(&mut budget.rescans, cost).is_err() {
            for it in missing {
                reading.retype_or_spent(it.field, Retype::Unbounded)?;
            }
        }
        if silent {
            reading.close_digests()?;
        }
        Ok(reading)
    }

    /// Lit le bloc d'en-têtes qui commence ici, et ceux des messages joints en clair qu'il ouvre.
    /// Rend vrai s'il y a vu une pièce encodée sans type là où une pièce sans type est un message.
    fn follow(
        &mut self,
        mut at: usize,
        mut digest: bool,
        known: &mut Boundaries,
        budget: &mut Budget,
    ) -> Result<bool, Spent> {
        while at < self.raw.len() {
            spend(&mut budget.pieces, 12)?;
            let body = self.defuse(at, budget);
            if budget.pieces == 0 {
                return Err(Spent);
            }
            spend(&mut budget.work, body - at)?;
            let (block, encoded) = self.block(at, body);
            if encoded {
                // L'analyseur réserve, pour chaque pièce en base64, la place de tout ce qui la suit.
                spend(&mut budget.pieces, 100)?;
            }
            match block {
                Block::Multipart {
                    boundary,
                    digest,
                    field,
                } => {
                    if digest {
                        self.digests.push(field);
                    }
                    if boundary.len() > MAX_BOUNDARY {
                        self.retype_or_spent(field, Retype::Whole)?;
                    } else {
                        known.declare(boundary, digest, Awaiting { body, field });
                    }
                    return Ok(false);
                }
                Block::Message { field } if encoded => {
                    // Il se décode deux fois : pour l'examiner, puis pour l'ouvrir.
                    spend(&mut budget.pieces, 100)?;
                    self.encoded.push(field);
                    return Ok(false);
                }
                Block::Message { field } => self.plain.push(field),
                Block::Untyped if digest && !encoded => {}
                Block::Untyped => return Ok(digest),
                Block::Other => return Ok(false),
            }
            self.openings += 1;
            at = body;
            digest = false;
        }
        Ok(false)
    }

    /// Ce que dit le bloc `at..body`, par les règles de `mail-parser` : le dernier champ gagne. Le
    /// second terme est vrai si son contenu est encodé.
    fn block(&self, at: usize, body: usize) -> (Block, bool) {
        let Some(parsed) = MessageParser::default().parse_headers(&self.raw[at..body]) else {
            return (Block::Untyped, false);
        };
        let last = |name: &HeaderName<'_>| {
            let headers = parsed.parts.first().map_or(&[][..], |it| &it.headers[..]);
            headers.iter().rev().find(|it| it.name == *name)
        };
        let encoded = matches!(
            last(&HeaderName::ContentTransferEncoding).map(|it| &it.value),
            Some(HeaderValue::Text(it)) if it.eq_ignore_ascii_case("base64")
                || it.eq_ignore_ascii_case("quoted-printable")
        );
        let Some((header, kind)) =
            last(&HeaderName::ContentType).and_then(|it| Some((it, it.value.as_content_type()?)))
        else {
            return (Block::Untyped, encoded);
        };
        let field = Field {
            start: at + header.offset_start as usize,
            end: at + header.offset_end as usize,
        };
        let block = match (kind.ctype(), kind.subtype(), kind.attribute("boundary")) {
            ("multipart", subtype, Some(boundary)) => Block::Multipart {
                boundary: boundary.as_bytes().to_vec(),
                digest: subtype == Some("digest"),
                field,
            },
            ("message", Some("rfc822" | "global"), _) => Block::Message { field },
            _ => Block::Other,
        };
        (block, encoded)
    }

    /// Coupe les champs trop chers du bloc qui commence ici, et rend le début du corps.
    ///
    /// Le découpage en champs est celui de `mail-parser` : une ligne sans nom de champ est ignorée, et
    /// rien ne la prolonge.
    fn defuse(&mut self, at: usize, budget: &mut Budget) -> usize {
        let mut field = None;
        let mut line = at;
        while line < self.raw.len() {
            let end = memchr::memchr(b'\n', &self.raw[line..])
                .map_or(self.raw.len(), |found| line + found + 1);
            let text = &self.raw[line..end];
            if field.is_some() && matches!(text.first(), Some(b' ' | b'\t')) {
                line = end;
                continue;
            }
            if let Some(start) = field.take() {
                self.defuse_field(start, line, budget);
            }
            let text = &self.raw[line..end];
            if text.iter().all(u8::is_ascii_whitespace) {
                return end;
            }
            if spend(&mut budget.pieces, 5).is_err() {
                // Trop de champs : les en-têtes s'arrêtent ici.
                self.write(line, b"\n");
                return line + 1;
            }
            let name = text
                .iter()
                .position(|it| !it.is_ascii_whitespace() && *it != b':')
                .unwrap_or(text.len());
            field = memchr::memchr(b':', &text[name..]).map(|found| line + name + found + 1);
            line = end;
        }
        if let Some(start) = field {
            self.defuse_field(start, self.raw.len(), budget);
        }
        self.raw.len()
    }

    /// Coupe un champ là où sa lecture deviendrait trop chère. La suite devient un champ sans nom
    /// connu, que l'analyseur ne décode pas.
    fn defuse_field(&mut self, start: usize, end: usize, budget: &mut Budget) {
        let text = &self.raw[start..end];
        let mut cut = (text.len() > MAX_FIELD).then_some(MAX_FIELD);
        let mut stop = |at: Option<usize>| cut = [cut, at].into_iter().flatten().min();

        let many = budget.pieces;
        let mut pieces = text
            .iter()
            .enumerate()
            .filter(|(_, it)| matches!(it, b',' | b';' | b':' | b'<' | b' ' | b'\t'))
            .map(|(at, _)| at);
        stop(pieces.by_ref().nth(many));
        budget.pieces -= text
            .iter()
            .filter(|it| matches!(it, b',' | b';' | b':' | b'<' | b' ' | b'\t'))
            .count()
            .min(many);

        stop(over_words(text, &mut budget.fields));
        let line = memchr::memrchr(b'\n', &self.raw[..start]).map_or(0, |it| it + 1);
        let before = &self.raw[line..start - 1];
        if is_named(before, b"content-type") || is_named(before, b"content-disposition") {
            stop(over_marks(text, &mut budget.fields));
        }
        // Après une fin de ligne, la coupure en ferait une ligne vide.
        let cut = cut.map(|it| it + usize::from(it > 0 && text[it - 1] == b'\n'));
        if let Some(cut) = cut
            && cut + 3 < text.len()
        {
            self.write(start + cut, b"\nX:");
        }
    }

    fn write(&mut self, at: usize, text: &[u8]) {
        self.raw.to_mut()[at..at + text.len()].copy_from_slice(text);
        self.changed = true;
    }

    /// Change un type dans la copie. Rend `false`, sans rien changer, si `mail-parser` ne lirait pas
    /// ce qu'on veut écrire : le mot était dans un commentaire, par exemple.
    fn retype(&mut self, field: Field, kind: Retype) -> bool {
        if self.edits.contains_key(&field.start) {
            return true;
        }
        let (word, written) = kind.words();
        let text = self.raw[field.start..field.end].to_vec();
        let places = text
            .windows(word.len())
            .enumerate()
            .filter(|(_, it)| it.eq_ignore_ascii_case(word))
            .map(|(at, _)| at);
        for at in places.take(8) {
            let mut alone = [b"Content-Type:", &text[..], b"\r\n"].concat();
            let from = b"Content-Type:".len() + at;
            alone[from..from + word.len()].copy_from_slice(written);
            let done = MessageParser::default()
                .parse_headers(&alone)
                .is_some_and(|it| it.content_type().is_some_and(|it| kind.is_done(it)));
            if done {
                let at = field.start + at;
                self.edits.insert(field.start, Edit { kind, at });
                self.write(at, written);
                return true;
            }
        }
        false
    }

    fn retype_or_spent(&mut self, field: Field, kind: Retype) -> Result<(), Spent> {
        self.retype(field, kind).then_some(()).ok_or(Spent)
    }

    fn close_digests(&mut self) -> Result<(), Spent> {
        for field in std::mem::take(&mut self.digests) {
            self.retype_or_spent(field, Retype::Listed)?;
        }
        Ok(())
    }

    /// Laisse fermés les messages joints en clair.
    fn close_plain(&mut self) -> Result<(), Spent> {
        for field in std::mem::take(&mut self.plain) {
            self.retype_or_spent(field, Retype::Closed)?;
        }
        self.openings = 0;
        self.close_digests()
    }

    /// Décide quels messages joints s'ouvrent.
    fn settle(&mut self, budget: &mut Budget) -> Result<(), Spent> {
        if self.openings > MAX_NESTED {
            let deep = MessageParser::default()
                .parse(&*self.closed()?)
                .is_some_and(is_deep);
            if deep {
                self.close_plain()?;
            }
        }
        let refused = self.costly(OPENED_ENCODED, budget)?;
        for field in refused {
            self.retype_or_spent(field, Retype::Closed)?;
        }
        Ok(())
    }

    /// Le même message, où aucun message joint encodé ne s'ouvre.
    fn closed(&self) -> Result<Cow<'_, [u8]>, Spent> {
        if self.encoded.is_empty() {
            return Ok(Cow::Borrowed(&self.raw));
        }
        let mut copy = Reading::new(&self.raw);
        for field in &self.encoded {
            copy.retype_or_spent(*field, Retype::Closed)?;
        }
        Ok(Cow::Owned(copy.raw.into_owned()))
    }

    /// Les messages joints encodés trop chers à ouvrir. `levels` : combien d'étages s'ouvrent.
    fn costly(&self, levels: usize, budget: &mut Budget) -> Result<Vec<Field>, Spent> {
        if self.encoded.is_empty() || levels == 0 {
            return Ok(Vec::new());
        }
        let closed = self.closed()?;
        let Some(parsed) = MessageParser::default().parse(&*closed) else {
            return Ok(Vec::new());
        };
        let fields: HashMap<usize, Field> = self.encoded.iter().map(|it| (it.start, *it)).collect();
        let mut out = Vec::new();
        let mut left = vec![&parsed];
        while let Some(message) = left.pop() {
            for part in &message.parts {
                match &part.body {
                    PartType::Message(inner) => left.push(inner),
                    // Un contenu qui ne se décode pas y est un texte : il ne s'ouvrira pas non plus.
                    PartType::Binary(content) if part.encoding != Encoding::None => {
                        if let Some(field) = kind_of(&part.headers)
                            .and_then(|it| fields.get(&(it.offset_start as usize)))
                            && !is_affordable(content, levels - 1, budget)
                        {
                            out.push(*field);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(out)
    }
}

/// Vrai si `mail-parser` peut ouvrir ce message joint, une fois décodé, tel qu'il est.
fn is_affordable(content: &[u8], levels: usize, budget: &mut Budget) -> bool {
    let Ok(reading) = Reading::of(content, budget) else {
        return false;
    };
    !reading.changed
        && reading.openings <= MAX_NESTED
        && spend(
            &mut budget.copies,
            reading.openings.saturating_mul(content.len()),
        )
        .is_ok()
        && reading
            .costly(levels, budget)
            .is_ok_and(|costly| costly.is_empty())
}

/// Le champ `Content-Type` qui compte.
fn kind_of<'a, 'x>(headers: &'a [Header<'x>]) -> Option<&'a Header<'x>> {
    headers
        .iter()
        .rev()
        .find(|it| it.name == HeaderName::ContentType)
}

/// Vrai si l'arbre dépasse [`MAX_NESTED`]. Il est défait **à plat** : le laisser se libérer tout seul
/// viderait la pile du fil, ce qui arrête le processus.
fn is_deep(message: Message<'_>) -> bool {
    let mut deep = false;
    let mut left = vec![(message, 0)];
    while let Some((mut message, level)) = left.pop() {
        deep |= level > MAX_NESTED;
        for part in &mut message.parts {
            if let PartType::Message(inner) = std::mem::take(&mut part.body) {
                left.push((inner, level + 1));
            }
        }
    }
    deep
}

/// Détache un message de la copie, sans que chaque message joint en clair l'emporte entière.
fn detached(mut message: Message<'_>) -> Message<'static> {
    fn release(message: &mut Message<'_>) {
        message.raw_message = Cow::Borrowed(&[]);
        for part in &mut message.parts {
            if let PartType::Message(inner) = &mut part.body
                && part.encoding == Encoding::None
            {
                release(inner);
            }
        }
    }
    release(&mut message);
    message.into_owned()
}

/// Retire de `edits` les types que l'analyseur a lus dans un en-tête. Il reste ceux d'un texte.
fn forget_read(message: &Message<'_>, edits: &mut HashMap<usize, Edit>) {
    for part in &message.parts {
        for header in &part.headers {
            if header.name == HeaderName::ContentType {
                edits.remove(&(header.offset_start as usize));
            }
        }
        if let PartType::Message(inner) = &part.body
            && part.encoding == Encoding::None
        {
            forget_read(inner, edits);
        }
    }
}

/// Rend au message ses octets d'origine, et à ses pièces le type qu'il leur donnait.
///
/// La récursion est bornée par [`MAX_NESTED`]. Un message joint encodé a ses propres places, et rien
/// n'y a été changé.
fn restore<'a>(message: &mut Message<'a>, raw: &'a [u8], edits: &HashMap<usize, Edit>) {
    message.raw_message = Cow::Borrowed(raw);
    let (mut listed, mut whole) = (Vec::new(), Vec::new());
    for (rank, part) in (0..).zip(&mut message.parts) {
        for header in &mut part.headers {
            if header.name != HeaderName::ContentType {
                continue;
            }
            let (Some(edit), HeaderValue::ContentType(kind)) = (
                edits.get(&(header.offset_start as usize)),
                &mut header.value,
            ) else {
                continue;
            };
            match edit.kind {
                Retype::Unbounded => kind.c_type = "multipart".into(),
                Retype::Whole => {
                    kind.c_type = "multipart".into();
                    whole.push(rank);
                }
                Retype::Closed => kind.c_type = "message".into(),
                Retype::Listed => {
                    kind.c_subtype = Some("digest".into());
                    if let PartType::Multipart(parts) = &part.body {
                        listed.extend_from_slice(parts);
                    }
                }
            }
        }
        if let PartType::Message(inner) = &mut part.body
            && part.encoding == Encoding::None
        {
            restore(inner, raw, edits);
        }
    }
    if !whole.is_empty() {
        // Dans l'ordre des rangs, comme tout ce qui suit.
        let is_whole = |rank: &u32| whole.binary_search(rank).is_ok();
        let (shown, kept): (Vec<u32>, Vec<u32>) = std::mem::take(&mut message.attachments)
            .into_iter()
            .partition(is_whole);
        message.attachments = kept;
        for body in [&mut message.text_body, &mut message.html_body] {
            body.extend_from_slice(&shown);
            body.sort_unstable();
        }
    }
    // Une pièce sans type d'un `multipart/digest` est un message : fermée, c'est un fichier, pas un
    // morceau du texte.
    let mut files = Vec::new();
    for rank in listed {
        if let Some(part) = message.parts.get_mut(rank as usize)
            && part.content_type().is_none()
            && let PartType::Text(text) = &mut part.body
        {
            let content = std::mem::take(text).into_owned().into_bytes();
            part.body = PartType::Binary(content.into());
            files.push(rank);
        }
    }
    if !files.is_empty() {
        files.sort_unstable();
        let is_file = |rank: &u32| files.binary_search(rank).is_ok();
        message.text_body.retain(|it| !is_file(it));
        message.html_body.retain(|it| !is_file(it));
        message.attachments.retain(|it| !is_file(it));
        message.attachments.extend_from_slice(&files);
        message.attachments.sort_unstable();
    }
}

/// Où commencent les en-têtes de la première pièce, après sa frontière : la fin de la ligne si elle
/// est blanche.
fn after_first(raw: &[u8], at: usize) -> usize {
    let rest = raw.get(at..).unwrap_or_default();
    let blank = rest
        .iter()
        .take_while(|it| matches!(it, b'\r' | b' ' | b'\t'))
        .count();
    at + blank + usize::from(rest.get(blank) == Some(&b'\n'))
}

/// La même chose pour les pièces suivantes, où `mail-parser` accepte n'importe quel blanc d'abord.
fn after_next(raw: &[u8], at: usize) -> usize {
    match raw.get(at..).unwrap_or_default() {
        [b'\n', ..] => at + 1,
        [first, ..] if first.is_ascii_whitespace() => after_first(raw, at + 1),
        _ => at,
    }
}

/// Vrai si ce qui précède un `:` est ce nom de champ. Comme l'analyseur, on ignore les blancs, même
/// au milieu du nom.
fn is_named(before: &[u8], name: &[u8]) -> bool {
    let mut read = before
        .iter()
        .rev()
        .filter(|byte| !byte.is_ascii_whitespace())
        .map(u8::to_ascii_lowercase);
    name.iter().rev().all(|byte| read.next() == Some(*byte))
}

/// Où couper un champ dont les mots encodés coûteraient trop cher à lire.
///
/// Un mot se lit jusqu'à son `?=`, et se relit s'il n'en a pas : c'est la distance qui compte.
/// `left` ne paie que ce qui dépasse une lecture ordinaire.
fn over_words(text: &[u8], left: &mut usize) -> Option<usize> {
    let free = text.len().saturating_mul(4);
    let next = |from: usize, what: &[u8], was: usize| {
        if was >= from {
            return was;
        }
        memmem::find(text.get(from..).unwrap_or_default(), what)
            .map_or(text.len(), |found| from + found)
    };
    let (mut cost, mut charset, mut close) = (0usize, 0, 0);
    for at in memmem::find_iter(text, b"=?") {
        charset = next(at + 2, b"?", charset);
        close = next((charset + 3).min(text.len()), b"?=", close);
        cost += close - at;
        if cost > free.saturating_add(*left) {
            *left = 0;
            return Some(at);
        }
    }
    *left -= cost.saturating_sub(free);
    None
}

/// Où couper un `Content-Type` dont les paramètres en morceaux coûteraient trop cher à recoller : la
/// longueur du champ, à chaque marque.
fn over_marks(text: &[u8], left: &mut usize) -> Option<usize> {
    let free = text.len().saturating_mul(8);
    let mut cost = 0usize;
    for at in memchr::memchr2_iter(b'*', b'\'', text) {
        cost = cost.saturating_add(text.len());
        if cost > free.saturating_add(*left) {
            *left = 0;
            return Some(at);
        }
    }
    *left -= cost.saturating_sub(free);
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use std::time::Instant;

    use super::*;

    const ENCODED: &str = "Content-Type: message/rfc822\r\n\
                           Content-Transfer-Encoding: quoted-printable";

    /// Un message dont chaque pièce annonce une frontière qui n'arrive jamais.
    fn without_boundaries(parts: usize) -> String {
        format!(
            "From: Marie <marie@exemple.invalid>\r\nSubject: devis\r\n\
             Content-Type: multipart/mixed; boundary=A\r\n\r\n{}--A--\r\n",
            "--A\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\nx\r\n".repeat(parts)
        )
    }

    /// Un message dont les en-têtes et les pièces coûteraient trop cher, et qui garde un texte.
    pub(crate) fn costly() -> String {
        let words = " =?aa?q?".repeat(20_000);
        let marks = "'*b".repeat(20_000);
        format!(
            "From: Marie <marie@exemple.invalid>\r\nSubject: devis\r\nKeywords:{words}\r\n\
             Content-Type: multipart/mixed; boundary=A\r\n\r\n\
             --A\r\n\r\nle texte du devis\r\n\
             --A\r\nContent-Type: text/plain; a={marks}\r\n\r\nx\r\n--A--\r\n"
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
             --dehors\r\nContent-Type: text/plain\r\n\r\nvoir le message joint\r\n\
             --dehors\r\n{part}\r\n\r\n{}\r\n--dehors--\r\n",
            quoted(inner)
        )
    }

    /// Lit sans que cela dure.
    fn read(raw: &str) -> Message<'_> {
        let started = Instant::now();
        let message = parse(raw.as_bytes()).unwrap();
        assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
        message
    }

    fn alone(raw: &str) -> Message<'_> {
        MessageParser::default().parse(raw.as_bytes()).unwrap()
    }

    fn is_untouched(raw: &str) -> bool {
        let mut budget = Budget::new(raw.len());
        let mut reading = Reading::of(raw.as_bytes(), &mut budget).ok().unwrap();
        reading.settle(&mut budget).is_ok() && !reading.changed
    }

    /// Le message joint est un fichier : son type, son contenu, et le texte à côté.
    fn is_a_file(message: &Message<'_>, rank: usize, content: &str) {
        let part = &message.parts[rank];
        assert!(part.is_content_type("message", "rfc822"), "{part:?}");
        assert!(matches!(part.body, PartType::Binary(_)));
        assert!(part.contents() == content.as_bytes());
        assert!(message.attachments.contains(&u32::try_from(rank).unwrap()));
    }

    #[test]
    fn boundaries_that_never_come_are_read_as_the_parser_reads_them() {
        let raw = without_boundaries(12_000);
        let message = read(&raw);
        assert_eq!(message.subject(), Some("devis"));
        assert_eq!(message.parts.len(), 12_001);
        // Court, le même se lit des deux façons, et donne exactement la même chose.
        let raw = without_boundaries(50);
        let mut budget = Budget::new(raw.len());
        budget.rescans = 0;
        let reading = Reading::of(raw.as_bytes(), &mut budget).ok().unwrap();
        assert_eq!(reading.edits.len(), 50);
        let changed = parse_within(raw.as_bytes(), &mut budget).unwrap();
        assert!(changed == alone(&raw));
    }

    /// Aucune façon d'écrire la déclaration n'échappe au compte.
    #[test]
    fn a_declaration_written_oddly_is_seen_as_the_parser_reads_it() {
        for odd in [
            "Con tent - Type : multipart/mixed; boundary=z",
            ": Content-Type: MULTIPART/mixed (x);\r\n\tBoundary=\"z\"",
            "Content-Type: multipart/mixed; boundary*0=z",
            "Content-Type: multipart/mixed; boundary*=utf-8''%7A",
            "Content-Type: multipart/mixed; boundary=\"\\z\"",
            "Content-Type: multipart/mixed; x=\"; boundary=A\"; boundary=z",
            "Content-Type: (multipart) multipart/mixed; boundary=z",
            "Content-Type: text/plain\r\nContent-Type: multipart/mixed; boundary=z",
            "sans nom\r\n \t Content-Type: multipart/mixed; boundary=z",
        ] {
            for before in ["\r\n", "\n", " \t\r\n", "\x0c\r\n"] {
                let part = format!("--A{before}{odd}\r\n\r\nx\r\n");
                let raw = format!(
                    "Content-Type: multipart/mixed; boundary=A\r\n\r\n{}--A--\r\n",
                    part.repeat(20)
                );
                let mut budget = Budget::new(raw.len());
                budget.rescans = 0;
                let reading = Reading::of(raw.as_bytes(), &mut budget).ok().unwrap();
                assert_eq!(reading.edits.len(), 20, "{before:?} {odd}");
                let changed = parse_within(
                    raw.as_bytes(),
                    &mut Budget {
                        rescans: 0,
                        ..Budget::new(raw.len())
                    },
                );
                assert!(changed.unwrap() == alone(&raw), "{before:?} {odd}");
            }
        }
    }

    #[test]
    fn a_costly_encoded_message_is_a_file_beside_a_text_that_reads() {
        // L'encodage écrit en mot encodé.
        let disguised = "Content-Type: Message/rfc822\r\n\
                         Content-Transfer-Encoding: =?utf-8?q?quoted=2Dprintable?=";
        let inner = without_boundaries(12_000);
        for part in [ENCODED, disguised] {
            for name in ["dehors", "message-dehors", "digest"] {
                let raw = enclosed("mixed", part, &inner).replace("dehors", name);
                let message = read(&raw);
                assert_eq!(message.body_text(0).unwrap(), "voir le message joint");
                is_a_file(&message, 2, &inner);
            }
            let small = enclosed("mixed", part, &without_boundaries(50));
            assert_eq!(read(&small), alone(&small));
            assert!(read(&small).parts[2].message().is_some());
        }
        // Encodé deux fois : c'est celui de dehors qui reste fermé.
        let twice = enclosed("mixed", ENCODED, &inner).replace("dehors", "dedans");
        is_a_file(&read(&enclosed("mixed", ENCODED, &twice)), 2, &twice);
    }

    /// Chaque message d'un message joint encodé garderait une copie du tout.
    #[test]
    fn many_messages_inside_an_encoded_one_are_not_copied_for_each() {
        let inner = |count: usize| {
            format!(
                "Content-Type: multipart/digest; boundary=A\r\n\r\n{}--A--\r\n",
                "--A\r\n\r\nSubject: x\r\n\r\nx\r\n".repeat(count)
            )
        };
        for count in [100, 20_000] {
            let many = inner(count);
            is_a_file(&read(&enclosed("mixed", ENCODED, &many)), 2, &many);
        }
        // Peu de messages, mais de quoi recopier beaucoup.
        let heavy = format!("{}\r\n{}", inner(60), "x".repeat(2_400_000));
        is_a_file(&read(&enclosed("mixed", ENCODED, &heavy)), 2, &heavy);
        let few = enclosed("mixed", ENCODED, &inner(20));
        assert_eq!(read(&few), alone(&few));
        // Plusieurs, dont aucun ne passe la borne à lui seul : les premiers s'ouvrent.
        let inner = quoted(&heavy[..heavy.len() / 5]);
        let all = format!("--dehors\r\n{ENCODED}\r\n\r\n{inner}\r\n").repeat(12);
        let raw =
            format!("Content-Type: multipart/mixed; boundary=dehors\r\n\r\n{all}--dehors--\r\n");
        let message = read(&raw);
        let opened = message.parts.iter().filter(|it| it.message().is_some());
        assert!((1..12).contains(&opened.count()));
    }

    #[test]
    fn messages_nested_without_end_are_files_and_do_not_empty_the_stack() {
        let nested = |levels: usize| {
            format!(
                "Subject: dehors\r\n{}Subject: dedans\r\n\r\nx\r\n",
                "Content-Type: message/rfc822\r\n\r\n".repeat(levels)
            )
        };
        let deep = nested(100_000);
        let message = read(&deep);
        assert_eq!(message.subject(), Some("dehors"));
        assert!(matches!(message.parts[0].body, PartType::Binary(_)));
        assert!(message.parts[0].is_content_type("message", "rfc822"));
        is_a_file(&read(&enclosed("mixed", ENCODED, &deep)), 2, &deep);
        let raw = nested(60);
        assert_eq!(read(&raw), alone(&raw));
    }

    /// Dans un `multipart/digest`, un message joint n'a pas de type : fermé, il ne doit pas devenir un
    /// morceau du texte.
    #[test]
    fn a_closed_digest_lists_files() {
        let inner = "Subject: un\r\n\r\nbonjour\r\n";
        let silent = "Content-Transfer-Encoding: quoted-printable";
        let raw = enclosed("digest", silent, inner);
        let message = read(&raw);
        assert_eq!(message.body_text(0).unwrap(), "voir le message joint");
        assert!(message.parts[0].is_content_type("multipart", "digest"));
        assert_eq!(message.parts[2].contents(), inner.as_bytes());
        assert_eq!(message.attachments, [2]);
        assert_eq!(message.text_body, [1]);
    }

    #[test]
    fn a_costly_field_is_cut_and_the_rest_stays() {
        let words = " =?aa?q?".repeat(30_000);
        let plain = " =?aa?b?QUJD".repeat(20_000);
        let folded = " =?aa?q?\r\n".repeat(20_000);
        let pieces: String = (0..60_000).map(|i| format!(" a{i}*1=b;\r\n")).collect();
        for (name, value) in [
            ("Content-Type: text/plain; a", &words),
            ("Content-Type: text/plain; a", &plain),
            ("Content-Disposition: inline; a", &words),
            ("Con tent-Type: text/plain; x=y", &pieces),
            ("Keywords: a", &folded),
            ("Comments: a", &words),
            ("List-Id: a", &plain),
            ("Content-Transfer-Encoding: 8bit", &words),
            ("Cc: a@exemple.invalid,", &words),
        ] {
            let raw = format!(
                "From: a@exemple.invalid\r\n{name}{}\r\nSubject: devis\r\n\r\nle texte\r\n",
                value.trim_end()
            );
            let started = Instant::now();
            for message in [read(&raw), headers(raw.as_bytes()).unwrap()] {
                assert_eq!(message.subject(), Some("devis"), "{name}");
                let from = message.from().unwrap().first().unwrap();
                assert_eq!(from.address(), Some("a@exemple.invalid"), "{name}");
            }
            assert_eq!(read(&raw).body_text(0).unwrap(), "le texte\r\n", "{name}");
            assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
        }
        // Le champ coupé garde son début.
        let raw = format!("Subject: devis{words}\r\nTo: b@exemple.invalid\r\n\r\nx\r\n");
        for message in [read(&raw), headers(raw.as_bytes()).unwrap()] {
            assert!(message.subject().unwrap().starts_with("devis"));
            assert!(message.to().is_some());
        }
        // Un nom de fichier coupé en vingt se recolle.
        let name: String = (0..20).map(|i| format!(" name*{i}=ab;\r\n")).collect();
        let raw = format!("Content-Type: text/plain;\r\n{name} x=y\r\n\r\nx\r\n");
        let message = read(&raw);
        let kind = message.parts[0].content_type().unwrap();
        assert_eq!(kind.attribute("name").map(str::len), Some(40));
    }

    /// Une coupure qui tombe au début d'une ligne n'y fait pas une ligne vide : elle finirait les
    /// en-têtes.
    #[test]
    fn a_cut_never_ends_the_headers() {
        let first = "x".repeat(MAX_FIELD - 2);
        let raw =
            format!("Subject: {first}\n la suite\r\nFrom: a@exemple.invalid\r\n\r\ntexte\r\n");
        assert!(!is_untouched(&raw));
        let message = read(&raw);
        assert!(message.from().is_some());
        assert_eq!(message.subject().unwrap(), first);
        assert_eq!(message.body_text(0).unwrap(), "texte\r\n");
    }

    /// `mail-parser` réserve pour chaque pièce encodée la place de toute la suite du message.
    #[test]
    fn tiny_encoded_parts_without_end_are_one_text() {
        let part = "--A\r\nContent-Transfer-Encoding: base64\r\n\r\nQQ==\r\n";
        let tiny = |count: usize| {
            format!(
                "Content-Type: multipart/mixed; boundary=A\r\n\r\n{}--A--\r\n",
                part.repeat(count)
            )
        };
        assert_eq!(read(&tiny(50_000)).parts.len(), 1);
        assert!(is_untouched(&tiny(5_000)));
    }

    /// Un type trop coûteux à lire se connaît quand même, et rien d'autre ne se perd.
    #[test]
    fn a_costly_type_is_known_without_all_its_parameters() {
        let pieces: String = (0..60_000).map(|i| format!(" a{i}*1=b;\r\n")).collect();
        for (written, expected) in [
            ("multipart/mixed; boundary=z;", Some("mixed")),
            ("Multipart/MIXED (a) ;", Some("mixed")),
            (";", None),
        ] {
            let raw =
                format!("Content-Type: {written}\r\n{pieces} x=y\r\nSubject: devis\r\n\r\nx\r\n");
            let (read, cut) = headers_and_type(raw.as_bytes());
            let read = read.unwrap();
            assert!(cut, "{written}");
            assert_eq!(read.subject(), Some("devis"));
            let kind = read.content_type().and_then(|it| it.subtype());
            assert_eq!(kind, expected, "{written}");
        }
        let raw = "Content-Type: text/plain; name*0=a; name*1=b\r\nSubject: devis\r\n\r\nx\r\n";
        let (read, cut) = headers_and_type(raw.as_bytes());
        assert!(!cut);
        let read = read.unwrap();
        assert_eq!(read.content_type().unwrap().attribute("name"), Some("ab"));
    }

    #[test]
    fn a_boundary_out_of_the_norm_is_not_searched() {
        let line = "-".repeat(200_000);
        let raw = format!(
            "Subject: s\r\nContent-Type: multipart/mixed; boundary=\"{line}x\"\r\n\r\n{line}{line}\r\n"
        );
        assert!(!is_untouched(&raw));
        let message = read(&raw);
        assert_eq!(message.subject(), Some("s"));
        assert_eq!(message.parts[0].contents().len(), 400_002);
        assert_eq!(message.body_text(0).unwrap().len(), 400_002);
        let raw = without_boundaries(3).replace('A', &"b".repeat(MAX_BOUNDARY));
        assert!(is_untouched(&raw));
    }

    #[test]
    fn at_worst_the_whole_content_is_one_text() {
        for raw in [
            without_boundaries(50),
            enclosed("mixed", ENCODED, "a: b\r\n\r\nc"),
        ] {
            for (work, pieces) in [(0, 1_000), (1_000_000, 24)] {
                let mut budget = Budget::new(raw.len());
                (budget.work, budget.pieces) = (work, pieces);
                let message = parse_within(raw.as_bytes(), &mut budget).unwrap();
                assert!(message.subject().is_some());
                assert_eq!(message.parts.len(), 1);
                assert!(message.parts[0].text_contents().unwrap().contains("--"));
                assert!(message.parts[0].is_content_type("multipart", "mixed"));
                assert_eq!(
                    (&message.text_body, message.attachments.len()),
                    (&vec![0], 0)
                );
            }
        }
        // Des en-têtes sans fin s'arrêtent, et le message garde les premiers.
        let raw = format!("Subject: s\r\n{}\r\nx\r\n", "a:\r\n".repeat(2_000_000));
        let message = read(&raw);
        assert_eq!(message.subject(), Some("s"));
        assert!(message.parts[0].headers.len() < 1_400_000);
    }

    /// Sur des messages de toutes les formes, le parcours voit chaque message joint et chaque frontière
    /// que l'analyseur voit, et ce qu'il change ne change pas la lecture.
    #[test]
    fn nothing_the_parser_opens_escapes_the_reading() {
        const LINES: [&str; 24] = [
            "",
            "",
            "",
            "--a",
            "--a",
            "--a--",
            "--b",
            "--b--",
            "--ab",
            "--a\x0c",
            "Content-Type: multipart/mixed; boundary=a",
            "Content-Type: multipart/digest; boundary=b",
            "Content-Type: multipart/alternative;\r\n boundary=ab",
            "Content-Type: multipart/digest; boundary=a",
            "Content-Type: message/rfc822",
            "Content-Type: message/rfc822",
            "Content-Type: message/rfc822\r\nContent-Transfer-Encoding: base64",
            "Content-Transfer-Encoding: quoted-printable",
            "Content-Transfer-Encoding: 7bit",
            "Subject: x",
            "un texte",
            " une suite",
            "QUJD",
            " \t",
        ];
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut pick = |count: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % count as u64).unwrap()
        };
        let (mut opened, mut decoded, mut changed) = (0, 0, 0);
        for _ in 0..40_000 {
            let mut raw = String::new();
            for _ in 0..4 + pick(40) {
                raw.push_str(LINES[pick(LINES.len())]);
                raw.push_str(["\r\n", "\r\n", "\n"][pick(3)]);
            }
            // `mail-parser` porte des `debug_assert!` que de rares tirages atteignent, sans effet dans
            // le programme livré. Seule sa lecture de l'original est excusée, pas la nôtre.
            let alone = || MessageParser::default().parse(raw.as_bytes());
            let Ok(Some(expected)) = std::panic::catch_unwind(alone) else {
                continue;
            };
            let mut budget = Budget::new(raw.len());
            budget.rescans = 0;
            let reading = Reading::of(raw.as_bytes(), &mut budget).ok().unwrap();
            let listed = reading.edits.values().any(|it| it.kind == Retype::Listed);

            let mut plain = 0;
            let mut left = vec![&expected];
            while let Some(message) = left.pop() {
                for part in &message.parts {
                    let Some(inner) = part.message() else {
                        continue;
                    };
                    if part.encoding == Encoding::None {
                        plain += 1;
                        left.push(inner);
                    } else if let Some(field) = kind_of(&part.headers) {
                        let start = field.offset_start as usize;
                        decoded += 1;
                        assert!(
                            reading.encoded.iter().any(|it| it.start == start),
                            "{raw:?}"
                        );
                    } else {
                        assert!(listed, "{raw:?}");
                    }
                }
            }
            opened += plain;
            assert!(plain <= reading.openings, "{raw:?}");
            if reading.changed && reading.encoded.is_empty() && !listed {
                changed += 1;
                budget.rescans = 0;
                let read = parse_within(raw.as_bytes(), &mut budget).unwrap();
                assert!(read == expected, "{raw:?}");
            }
        }
        // Le tirage fabrique bien ce qu'on vérifie.
        assert!(
            opened > 1_000 && decoded > 100 && changed > 1_000,
            "{opened} {decoded} {changed}"
        );
    }

    /// De gros envois ordinaires : rien n'y est changé, et ils se lisent comme `mail-parser` seul les
    /// lirait.
    #[test]
    fn large_ordinary_messages_are_read_whole() {
        let piece = format!(
            "Content-Type: image/png; name=\"a.png\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{}\r\n",
            "QUJD".repeat(500)
        );
        let related = |i: usize| {
            let line = format!("----=_Part_{i}_boundary");
            format!(
                "Subject: message {i}\r\nContent-Type: multipart/related;\r\n\
                 \ttype=\"multipart/alternative\"; boundary=\"{line}\"\r\n\r\n\
                 --{line}\r\nContent-Type: text/html\r\n\r\n<p>multipart, boundary</p>\r\n\
                 --{line}\r\n{piece}--{line}--\r\n"
            )
        };
        // Un rapport de non-remise cite des en-têtes sans leur corps.
        let report = |i: usize| {
            format!(
                "Subject: Undelivered {i}\r\nContent-Type: multipart/report; boundary=\"r{i}\"\r\n\r\n\
                 --r{i}\r\nContent-Type: text/plain\r\n\r\n{}\r\n\
                 --r{i}\r\nContent-Type: text/rfc822-headers\r\n\r\nSubject: lettre {i}\r\n\
                 Content-Type: multipart/alternative; boundary=\"orig{i}\"\r\n\r\n--r{i}--\r\n",
                "Je n'ai pas pu remettre votre message.\r\n".repeat(100)
            )
        };
        let joined = |one: &dyn Fn(usize) -> String| {
            let all: String = (0..1_000)
                .map(|i| format!("--dehors\r\nContent-Type: message/rfc822\r\n\r\n{}", one(i)))
                .collect();
            format!("Content-Type: multipart/mixed; boundary=\"dehors\"\r\n\r\n{all}--dehors--\r\n")
        };
        let archive: String = (0..1_000)
            .map(|i| format!("From - Tue Sep 01 10:00:00 2026\r\n{}\r\n", related(i)))
            .collect();
        let part = "Content-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable";
        let archive = enclosed("mixed", part, &archive);
        for raw in [joined(&related), joined(&report), archive] {
            assert!(is_untouched(&raw));
            assert_eq!(read(&raw), alone(&raw));
        }
        // Dix mille destinataires, au nom encodé.
        let to = " =?utf-8?q?C=C3=A9line?= <c@exemple.invalid>,\r\n".repeat(10_000);
        let raw = format!("Subject: s\r\nTo:{to} d@exemple.invalid\r\n\r\nx\r\n");
        assert!(is_untouched(&raw));
        assert_eq!(
            headers(raw.as_bytes())
                .unwrap()
                .to()
                .unwrap()
                .iter()
                .count(),
            10_001
        );
    }
}
