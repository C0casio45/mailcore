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
//! ## Ce qui ne doit jamais arriver
//!
//! **`mail-parser` ne reçoit jamais des octets que le parcours n'a pas acceptés tels quels.** Rien de ce
//! que le parcours a coupé ou refermé n'est rendu à la copie pour la relire : une analyse qui jette des
//! en-têtes sans fin n'en dit rien, et les croire inoffensifs relancerait tout leur coût. Refermer une
//! pièce de plus est permis : l'analyseur en lit moins. Toute analyse passe par [`analyse`] ou
//! [`analyse_headers`], que les tests écoutent.
//!
//! Le prix : un champ coupé le reste, même quand ce n'était que la citation d'un champ dans un texte.
//! Trois octets y sont faux. Les types changés, eux, se rendent au texte **déjà lu** ([`restore`]).
//!
//! ## Une seule façon de se tromper
//!
//! Le parcours ne regarde que les endroits où `mail-parser` peut lire des en-têtes : le début, ce qui
//! suit une frontière déclarée, et le début d'un message joint. Il en voit parfois un de trop — une
//! frontière périmée citée dans un texte —, jamais un de moins : il compte alors un peu trop. Ce que
//! dit un bloc est lu par `mail-parser` lui-même.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ops::{Bound, Range};

use mail_parser::{
    ContentType, Encoding, Header, HeaderName, HeaderValue, Message, MessageParser, MessagePart,
    MimeHeaders, PartType,
};
use memchr::memmem;

use crate::MessageId;

/// Les messages joints les uns dans les autres. Un arbre se libère en descendant dans la pile.
const MAX_NESTED: usize = 64;

/// Les messages encodés les uns dans les autres que `mail-parser` ouvre. Les suivants restent des
/// fichiers.
const OPENED_ENCODED: usize = 3;

/// La norme dit 70. Au-delà, l'analyseur compare toute la frontière à chaque tiret du message.
const MAX_BOUNDARY: usize = 256;

/// Un champ d'en-tête : dix mille destinataires y tiennent.
const MAX_FIELD: usize = 1024 * 1024;

/// Ce qu'une frontière ordinaire fait recomparer : `------------…` en a treize.
const ORDINARY_RESTARTS: usize = 16;

/// Ce qui finit un champ trop cher : la suite devient un champ que l'analyseur ne décode pas.
const CUT: &[u8; 3] = b"\nX:";

/// Ce qu'une lecture peut encore dépenser, pour le message entier, pièces comprises.
#[derive(Clone, Debug)]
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
    /// Les octets que `mail-parser` compare à ses frontières, au-delà d'une lecture ordinaire.
    compared: usize,
}

impl Budget {
    fn new(len: usize) -> Self {
        Self {
            fields: 64 << 20,
            rescans: 256 << 20,
            copies: 64 << 20,
            pieces: 4_000_000,
            work: (128 << 20) + len.saturating_mul(2),
            compared: 1 << 30,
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
    parse_within(raw, &Budget::new(raw.len()), None)
}

/// La même lecture, pour un message **déjà rangé** : s'il n'est lu qu'en partie, le journal donne son
/// numéro, et rien d'autre de lui. C'est ce qui permet de le retrouver.
#[must_use]
pub fn parse_stored(id: MessageId, raw: &[u8]) -> Option<Message<'_>> {
    parse_within(raw, &Budget::new(raw.len()), Some(id))
}

/// La seule porte vers l'analyse d'un message : `accepted` sort du parcours.
fn analyse(accepted: &[u8]) -> Option<Message<'_>> {
    #[cfg(test)]
    tests::note(accepted);
    MessageParser::default().parse(accepted)
}

/// La seule porte vers l'analyse d'un bloc d'en-têtes, aux mêmes conditions.
fn analyse_headers<'a>(parser: &MessageParser, accepted: &'a [u8]) -> Option<Message<'a>> {
    #[cfg(test)]
    tests::note(accepted);
    parser.parse_headers(accepted)
}

/// Ce qu'une lecture n'a pas rendu, pour qui doit le dire. Un message joint resté fichier n'y est pas :
/// ses octets sont là, entiers.
#[derive(Debug, Default)]
pub(crate) struct Loss {
    cuts: Vec<usize>,
    /// Le message n'a pas été séparé en toutes ses pièces : ce qui se lit comme son texte n'en est pas un.
    pub(crate) unsplit: bool,
}

impl Loss {
    /// Vrai si quelque chose manque ailleurs que dans ces pièces.
    pub(crate) fn beyond<'a>(&self, parts: impl Iterator<Item = &'a MessagePart<'a>>) -> bool {
        let spans: Vec<Range<usize>> = parts.map(span).collect();
        self.unsplit
            || self
                .cuts
                .iter()
                .any(|cut| !spans.iter().any(|it| it.contains(cut)))
    }

    /// Vrai si cette pièce a un champ coupé, le sien ou celui d'un message qu'elle contient.
    pub(crate) fn touches(&self, part: &MessagePart<'_>) -> bool {
        self.cuts.iter().any(|cut| span(part).contains(cut))
    }
}

/// La place d'une pièce dans son message, en-têtes compris.
fn span(part: &MessagePart<'_>) -> Range<usize> {
    part.offset_header as usize..part.offset_end as usize
}

/// [`parse`], et ce qui y manque.
pub(crate) fn parse_telling(raw: &[u8]) -> Option<(Message<'_>, Loss)> {
    read_within(raw, &Budget::new(raw.len()), None)
}

fn parse_within<'a>(raw: &'a [u8], budget: &Budget, id: Option<MessageId>) -> Option<Message<'a>> {
    read_within(raw, budget, id).map(|(message, _)| message)
}

fn read_within<'a>(
    raw: &'a [u8],
    budget: &Budget,
    id: Option<MessageId>,
) -> Option<(Message<'a>, Loss)> {
    let reading = Reading::affordable(raw, budget);
    if !reading.changed {
        return analyse(raw).map(|it| (it, Loss::default()));
    }
    if reading.is_partial() {
        tracing::warn!(
            octets = raw.len(),
            id = id.map(|it| it.0),
            lecture = reading.scope.name(),
            "message trop coûteux à lire en entier : lu en partie"
        );
    }
    let mut message = detached(analyse(&reading.raw)?);
    restore(&mut message, raw, &reading);
    let unsplit =
        reading.scope == Scope::Closed || reading.edits.values().any(|it| it.kind == Retype::Whole);
    let cuts = reading.cuts;
    Some((message, Loss { cuts, unsplit }))
}

/// Les seuls en-têtes d'un message : objet, dates, adresses et identifiants.
#[must_use]
pub fn headers(raw: &[u8]) -> Option<Message<'_>> {
    let parser = MessageParser::new()
        .with_date_headers()
        .with_address_headers()
        .with_message_ids()
        .header_text(HeaderName::Subject);
    headers_by(&parser, raw, &mut Budget::new(0)).0
}

/// Tous les en-têtes d'un message, `Content-Type` compris, sans lire son contenu.
///
/// Le second terme est vrai s'il a fallu en couper un, trop cher à lire.
#[must_use]
pub fn headers_and_type(raw: &[u8]) -> (Option<Message<'_>>, bool) {
    headers_by(&MessageParser::default(), raw, &mut Budget::new(0))
}

fn headers_by<'a>(
    parser: &MessageParser,
    raw: &'a [u8],
    budget: &mut Budget,
) -> (Option<Message<'a>>, bool) {
    let mut reading = Reading::new(raw);
    let body = reading.defuse(0, budget);
    if !reading.changed {
        return (analyse_headers(parser, &raw[..body]), false);
    }
    let parsed = analyse_headers(parser, &reading.raw[..body]);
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

/// Les frontières déclarées jusqu'ici, rangées par leurs tirets de tête puis par ce qui les suit.
///
/// Beaucoup de logiciels écrivent `----=_Part_…` ou `------------…`, et beaucoup de textes ont des
/// filets de tirets. Dans une suite de tirets, une frontière à `n` tirets de tête ne peut commencer
/// qu'à **une** place : à `n + 2` tirets de la fin. Un filet ne coûte donc que ce qui se compare
/// vraiment après lui, quelle que soit sa longueur.
#[derive(Default)]
struct Boundaries {
    entries: Vec<Boundary>,
    /// Par nombre de tirets de tête : la suite, et le rang.
    rests: BTreeMap<usize, BTreeMap<Vec<u8>, usize>>,
    /// Celles qui n'ont que des tirets, par longueur.
    bare: BTreeMap<usize, usize>,
    /// Le plus grand [`restarts`] parmi elles.
    restarts: usize,
}

/// Une frontière écrite dans le message : la place de ses deux tirets, son rang, sa longueur.
struct Written {
    dashes: usize,
    rank: usize,
    len: usize,
}

impl Boundaries {
    fn declare(&mut self, mut boundary: Vec<u8>, digest: bool, awaiting: Awaiting) {
        if boundary.is_empty() {
            return;
        }
        self.restarts = self.restarts.max(restarts(&boundary));
        let dashes = leading_dashes(&boundary);
        let rest = boundary.split_off(dashes);
        let next = self.entries.len();
        let rank = if rest.is_empty() {
            *self.bare.entry(dashes).or_insert(next)
        } else {
            let group = self.rests.entry(dashes).or_default();
            *group.entry(rest).or_insert(next)
        };
        if rank == next {
            self.entries.push(Boundary::default());
        }
        let entry = &mut self.entries[rank];
        entry.awaiting.push(awaiting);
        entry.digest |= digest;
    }

    /// Ce que l'analyseur compare au plus après la suite de tirets `run`, la suivante étant en `next`.
    fn compared(&self, run: &Range<usize>, next: usize) -> usize {
        (next - run.start)
            .min(run.len() + MAX_BOUNDARY)
            .saturating_mul(self.restarts)
    }

    /// Les frontières écrites dans la suite de tirets `start..end`, dans l'ordre. Il peut y en avoir
    /// plusieurs : l'une commence l'autre.
    fn within(
        &self,
        raw: &[u8],
        start: usize,
        end: usize,
        budget: &mut Budget,
    ) -> Result<Vec<Written>, Spent> {
        let mut out = Vec::new();
        spend(&mut budget.work, 1)?;
        let Some(most) = (end - start).checked_sub(2) else {
            return Ok(out);
        };
        for (dashes, group) in self.rests.range(..=most) {
            spend(&mut budget.work, 1)?;
            let mut text = &raw[end..raw.len().min(end + MAX_BOUNDARY)];
            // La plus grande qui ne dépasse pas le texte : si elle ne le commence pas, seule une plus
            // courte que leur partie commune le peut.
            while !text.is_empty()
                && let Some((rest, rank)) = group
                    .range::<[u8], _>((Bound::Unbounded, Bound::Included(text)))
                    .next_back()
            {
                let common = rest.iter().zip(text).take_while(|(a, b)| a == b).count();
                spend(&mut budget.work, common + 1)?;
                let mut shorter = common;
                if common == rest.len() {
                    out.push(Written {
                        dashes: end - dashes - 2,
                        rank: *rank,
                        len: dashes + common,
                    });
                    shorter -= 1;
                }
                text = &text[..shorter];
            }
        }
        // Celles-là commencent partout où il reste assez de tirets.
        for (len, rank) in self.bare.range(..=most) {
            for dashes in start..=end - len - 2 {
                spend(&mut budget.pieces, 12)?;
                out.push(Written {
                    dashes,
                    rank: *rank,
                    len: *len,
                });
            }
        }
        out.sort_unstable_by_key(|it| it.dashes);
        Ok(out)
    }
}

/// Combien de fois, au plus, `mail-parser` compare un même octet à cette frontière : il recommence à
/// chaque `--`, et une frontière qui en contient en fait recommencer dans ce qu'il vient de comparer.
fn restarts(boundary: &[u8]) -> usize {
    let whole = [b"--", boundary].concat();
    whole.windows(2).filter(|it| it == b"--").count()
}

fn leading_dashes(text: &[u8]) -> usize {
    text.iter().take_while(|it| **it == b'-').count()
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

/// Jusqu'où un message s'ouvre.
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    /// Tout, tant que c'est payable.
    Everything,
    /// Ses propres pièces : les messages joints sont des fichiers.
    OwnParts,
    /// Ses pièces du premier niveau : un `multipart` dans un autre est un texte.
    FirstLevel,
    /// Rien : son contenu entier est un texte.
    Closed,
}

impl Scope {
    fn name(self) -> &'static str {
        match self {
            Self::Everything => "champs ou messages joints",
            Self::OwnParts => "messages joints fermés",
            Self::FirstLevel => "premier niveau",
            Self::Closed => "un seul texte",
        }
    }
}

/// Un message, et ce qu'il a fallu y changer pour le lire.
struct Reading<'a> {
    raw: Cow<'a, [u8]>,
    changed: bool,
    /// Les types changés, par le début de leur champ.
    edits: HashMap<usize, Edit>,
    /// Où des champs ont été coupés.
    cuts: Vec<usize>,
    scope: Scope,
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
            cuts: Vec::new(),
            scope: Scope::Everything,
            openings: 0,
            plain: Vec::new(),
            encoded: Vec::new(),
            digests: Vec::new(),
        }
    }

    /// La lecture la plus complète qui soit payable. Un budget épuisé referme d'abord les
    /// messages joints, puis les `multipart` les uns dans les autres : les pièces du premier niveau
    /// restent.
    fn affordable(raw: &'a [u8], full: &Budget) -> Self {
        for scope in [Scope::Everything, Scope::OwnParts, Scope::FirstLevel] {
            let mut budget = full.clone();
            let reading = Self::of(raw, scope, &mut budget).and_then(|mut it| {
                it.settle(&mut budget)?;
                Ok(it)
            });
            if let Ok(reading) = reading {
                return reading;
            }
            // Les en-têtes du message, hors de prix, le restent à tous les étages.
            let mut own = full.clone();
            Self::new(raw).defuse(0, &mut own);
            if own.pieces == 0 {
                break;
            }
        }
        Self::flat(raw, full.fields)
    }

    /// Le dernier recours : les en-têtes, et tout le reste en un seul texte. Il ne reste que pour un
    /// premier niveau de centaines de milliers de pièces ou de champs, pour une frontière du message
    /// faite de tirets devant des mégaoctets de tirets, ou pour un type que
    /// [`Reading::retype`] ne sait pas changer.
    fn flat(raw: &'a [u8], fields: usize) -> Self {
        let mut reading = Self::new(raw);
        reading.scope = Scope::Closed;
        let mut own = Budget {
            fields,
            ..Budget::new(0)
        };
        let body = reading.defuse(0, &mut own);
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
    fn of(raw: &'a [u8], scope: Scope, budget: &mut Budget) -> Result<Self, Spent> {
        let mut reading = Self::new(raw);
        reading.scope = scope;
        let mut known = Boundaries::default();
        // Une pièce encodée sans type, dans un `multipart/digest` : un message que la norme interdit.
        let mut silent = reading.follow(0, false, &mut known, budget)?;
        let mut from = 0;
        // Ce que l'analyseur compare, de suite de tirets en suite de tirets.
        let (mut compared, mut last) = (0usize, 0..0);
        while !known.entries.is_empty()
            && let Some(found) = memmem::find(&reading.raw[from..], b"--")
        {
            let start = from + found;
            compared = compared.saturating_add(known.compared(&last, start));
            from = start + leading_dashes(&reading.raw[start..]);
            last = start..from;
            for Written { dashes, rank, len } in known.within(&reading.raw, start, from, budget)? {
                let after = dashes + 2 + len;
                let entry = &mut known.entries[rank];
                let waiting = entry.awaiting.len();
                entry.awaiting.retain(|it| it.body > dashes);
                // Une frontière de fin n'ouvre rien, sauf si c'est la première que voit l'analyseur.
                if entry.awaiting.len() == waiting && reading.raw[after..].starts_with(b"--") {
                    continue;
                }
                let digest = entry.digest;
                let (first, next) = (
                    after_first(&reading.raw, after),
                    after_next(&reading.raw, after),
                );
                // Les deux ne diffèrent que devant un blanc que personne n'écrit. L'analyseur ne lit que
                // l'une ; l'autre ne coûte qu'un compte.
                let starts = [Some(first), (next != first).then_some(next)];
                for start in starts.into_iter().flatten() {
                    silent |= reading.follow(start, digest, &mut known, budget)?;
                }
            }
        }
        compared = compared.saturating_add(known.compared(&last, raw.len()));
        spend(
            &mut budget.compared,
            compared.saturating_sub(raw.len().saturating_mul(ORDINARY_RESTARTS)),
        )?;
        let missing: Vec<Awaiting> = std::mem::take(&mut known.entries)
            .into_iter()
            .flat_map(|it| it.awaiting)
            .collect();
        // Une relecture coûte ce qu'elle compare : bien plus que sa longueur devant un texte de tirets.
        let restarts = known.restarts;
        let cost = missing.iter().fold(0usize, |sum, it| {
            sum.saturating_add((raw.len() - it.body.min(raw.len())).saturating_mul(restarts))
        });
        if spend(&mut budget.rescans, cost).is_err() {
            for it in missing {
                reading.retype_or_spent(it.field, Retype::Unbounded)?;
            }
        }
        if silent || scope != Scope::Everything {
            reading.close_digests()?;
        }
        Ok(reading)
    }

    /// Vrai s'il peut manquer quelque chose à cette lecture. Un `multipart` sans frontière n'y compte
    /// pas : il se lit comme `mail-parser` le lirait.
    fn is_partial(&self) -> bool {
        let closes = |it: &Edit| it.kind != Retype::Unbounded;
        !self.cuts.is_empty() || self.scope == Scope::Closed || self.edits.values().any(closes)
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
                    let nested = self.scope == Scope::FirstLevel && at > 0;
                    if nested || boundary.len() > MAX_BOUNDARY {
                        self.retype_or_spent(field, Retype::Whole)?;
                    } else {
                        known.declare(boundary, digest, Awaiting { body, field });
                    }
                    return Ok(false);
                }
                Block::Message { field } if self.scope != Scope::Everything => {
                    self.retype_or_spent(field, Retype::Closed)?;
                    return Ok(false);
                }
                Block::Message { field } if encoded => {
                    // Il se décode deux fois : pour l'examiner, puis pour l'ouvrir.
                    spend(&mut budget.pieces, 100)?;
                    self.encoded.push(field);
                    return Ok(false);
                }
                Block::Message { field } => self.plain.push(field),
                Block::Untyped if digest && !encoded && self.scope == Scope::Everything => {}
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
        let Some(parsed) = analyse_headers(&MessageParser::default(), &self.raw[at..body]) else {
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
            && cut + CUT.len() < text.len()
        {
            self.cuts.push(start + cut);
            self.write(start + cut, CUT);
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
            let done = analyse_headers(&MessageParser::default(), &alone)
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
            let deep = analyse(&self.closed()?).is_some_and(is_deep);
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
        let Some(parsed) = analyse(&closed) else {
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
    let Ok(reading) = Reading::of(content, Scope::Everything, budget) else {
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

/// Rend au message ses octets d'origine, et à ses pièces le type qu'il leur donnait, sans rien relire.
///
/// La récursion est bornée par [`MAX_NESTED`]. Un message joint encodé a ses propres places, et rien
/// n'y a été changé.
fn restore<'a>(message: &mut Message<'a>, raw: &'a [u8], reading: &Reading<'_>) {
    let mut words: Vec<Range<usize>> = reading
        .edits
        .values()
        .map(|it| it.at..it.at + it.kind.words().0.len())
        .collect();
    words.sort_unstable_by_key(|it| it.start);
    restore_within(message, raw, reading, &words);
}

/// Rend à un contenu les types changés en lui : il les citait, ou c'est un fichier. Un contenu décodé
/// n'a plus les places du message, et les garde changés.
fn restore_words(part: &mut MessagePart<'_>, raw: &[u8], copy: &[u8], words: &[Range<usize>]) {
    let start = part.offset_body as usize;
    let end = start + part.contents().len();
    let first = words.partition_point(|it| it.start < start);
    let last = words.partition_point(|it| it.end <= end);
    let (Some(words), Some(read)) = (words.get(first..last), copy.get(start..end)) else {
        return;
    };
    if words.is_empty() || part.contents() != read {
        return;
    }
    let mut content = read.to_vec();
    for word in words {
        content[word.start - start..word.end - start].copy_from_slice(&raw[word.clone()]);
    }
    match &mut part.body {
        PartType::Text(text) | PartType::Html(text) => {
            *text = String::from_utf8_lossy(&content).into_owned().into();
        }
        PartType::Binary(bytes) | PartType::InlineBinary(bytes) => *bytes = content.into(),
        PartType::Message(_) | PartType::Multipart(_) => {}
    }
}

fn restore_within<'a>(
    message: &mut Message<'a>,
    raw: &'a [u8],
    reading: &Reading<'_>,
    words: &[Range<usize>],
) {
    message.raw_message = Cow::Borrowed(raw);
    let (mut listed, mut whole) = (Vec::new(), Vec::new());
    for (rank, part) in (0..).zip(&mut message.parts) {
        for header in &mut part.headers {
            if header.name != HeaderName::ContentType {
                continue;
            }
            let (Some(edit), HeaderValue::ContentType(kind)) = (
                reading.edits.get(&(header.offset_start as usize)),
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
            restore_within(inner, raw, reading, words);
        } else {
            restore_words(part, raw, &reading.raw, words);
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
    use std::cell::RefCell;

    use super::*;

    const ENCODED: &str = "Content-Type: message/rfc822\r\n\
                           Content-Transfer-Encoding: quoted-printable";

    /// Un message dont chaque pièce annonce une frontière qui n'arrive jamais.
    pub(crate) fn without_boundaries(parts: usize) -> String {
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

    fn dice(mut seed: u64) -> impl FnMut(usize) -> usize {
        move |count| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % count as u64).unwrap()
        }
    }

    thread_local!(static GIVEN: RefCell<Option<Vec<Vec<u8>>>> = const { RefCell::new(None) });

    /// Ce que `mail-parser` reçoit, quand un test l'écoute.
    pub(super) fn note(given: &[u8]) {
        GIVEN.with_borrow_mut(|it| {
            if let Some(all) = it {
                all.push(given.to_vec());
            }
        });
    }

    pub(crate) fn given_during(run: impl FnOnce()) -> Vec<Vec<u8>> {
        GIVEN.set(Some(Vec::new()));
        run();
        GIVEN.take().unwrap()
    }

    /// Le travail que `mail-parser` ferait sur ces octets : ce qu'il relit et ce qu'il recopie. Compté
    /// ici d'après ce qu'il a lu, pas d'après le parcours. Une fin est ajoutée : sans elle, il lirait
    /// des en-têtes sans fin, et les jetterait sans le dire.
    pub(crate) fn work_on(given: &[u8]) -> usize {
        fn within(message: &Message<'_>, source: &[u8]) -> usize {
            let mut work = 0;
            for part in &message.parts {
                for header in &part.headers {
                    let place = header.offset_start as usize..header.offset_end as usize;
                    let text = &source[place];
                    if !matches!(header.name, HeaderName::Other(_)) {
                        for at in memmem::find_iter(text, b"=?") {
                            let rest = &text[at + 2..];
                            work += memmem::find(rest, b"?=").unwrap_or(rest.len());
                        }
                    }
                    if matches!(
                        header.name,
                        HeaderName::ContentType | HeaderName::ContentDisposition
                    ) {
                        work += text.len() * memchr::memchr2_iter(b'*', b'\'', text).count();
                    }
                }
                match &part.body {
                    PartType::Message(inner) if part.encoding == Encoding::None => {
                        work += within(inner, source);
                    }
                    PartType::Message(inner) => {
                        let copy = &inner.raw_message;
                        let joined = |it: &&MessagePart<'_>| it.message().is_some();
                        work += copy.len() * (1 + inner.parts.iter().filter(joined).count());
                        work += within(inner, copy);
                    }
                    PartType::Text(_) if part.is_content_type("multipart", "mixed") => {
                        work += source.len() - part.offset_body as usize;
                    }
                    _ => {}
                }
            }
            work
        }
        let source = [given, b"\r\n\r\nx\r\n"].concat();
        let read = MessageParser::default().parse(&source[..]);
        read.map_or(0, |it| within(&it, &source))
    }

    /// Lit sans que cela dure. La borne est large : une machine chargée multiplie par dix une lecture
    /// d'une seconde. Ce sont les comptes et les comparaisons qui jugent le coût.
    fn read(raw: &str) -> Message<'_> {
        let started = mailbound::ThreadClock::start();
        let message = parse(raw.as_bytes()).unwrap();
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
        message
    }

    fn alone(raw: &str) -> Message<'_> {
        MessageParser::default().parse(raw.as_bytes()).unwrap()
    }

    fn is_untouched(raw: &str) -> bool {
        let mut budget = Budget::new(raw.len());
        let mut reading = Reading::of(raw.as_bytes(), Scope::Everything, &mut budget)
            .ok()
            .unwrap();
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
        let reading = Reading::of(raw.as_bytes(), Scope::Everything, &mut budget)
            .ok()
            .unwrap();
        assert_eq!(reading.edits.len(), 50);
        let changed = parse_within(raw.as_bytes(), &budget, None).unwrap();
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
                let reading = Reading::of(raw.as_bytes(), Scope::Everything, &mut budget)
                    .ok()
                    .unwrap();
                assert_eq!(reading.edits.len(), 20, "{before:?} {odd}");
                let changed = parse_within(
                    raw.as_bytes(),
                    &Budget {
                        rescans: 0,
                        ..Budget::new(raw.len())
                    },
                    None,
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
            let started = mailbound::ThreadClock::start();
            for message in [read(&raw), headers(raw.as_bytes()).unwrap()] {
                assert_eq!(message.subject(), Some("devis"), "{name}");
                let from = message.from().unwrap().first().unwrap();
                assert_eq!(from.address(), Some("a@exemple.invalid"), "{name}");
            }
            assert_eq!(read(&raw).body_text(0).unwrap(), "le texte\r\n", "{name}");
            assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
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
            ("text/plain;", Some("plain")),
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
                let message = parse_within(raw.as_bytes(), &budget, None).unwrap();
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
        let raw = format!("Subject: s\r\n{}\r\nx\r\n", "a:\r\n".repeat(900_000));
        let message = read(&raw);
        assert_eq!(message.subject(), Some("s"));
        assert!(message.parts[0].headers.len() < 850_000);
    }

    /// Un filet de tirets et une frontière à tirets : le parcours trouve ce que trouverait une
    /// comparaison à chaque place, ni plus ni moins.
    #[test]
    fn the_boundaries_found_are_those_a_plain_comparison_finds() {
        let mut pick = dice(0x2545_F491_4F6C_DD1D);
        let mut word = |most: usize| -> Vec<u8> {
            let dashes = [0, 0, 1, 2, 4, 6, 9][pick(7)];
            let mut out = vec![b'-'; dashes];
            out.extend((0..pick(most)).map(|_| b"--aab="[pick(6)]));
            out
        };
        let mut found = 0;
        for _ in 0..20_000 {
            let mut known = Boundaries::default();
            let mut names = Vec::new();
            for _ in 0..6 {
                let name = word(7);
                let field = Field { start: 0, end: 0 };
                known.declare(name.clone(), false, Awaiting { body: 0, field });
                names.push(name);
            }
            names.retain(|it| !it.is_empty());
            names.sort();
            names.dedup();
            let raw = [word(30), word(30), word(30)].concat();
            let mut expected = Vec::new();
            for at in 0..raw.len() {
                let rest = raw[at..].strip_prefix(b"--").unwrap_or_default();
                let here = names.iter().filter(|it| rest.starts_with(it));
                expected.extend(here.map(|it| (at, it.len())));
            }
            let (mut read, mut from) = (Vec::new(), 0);
            while let Some(next) = memmem::find(&raw[from..], b"--") {
                let start = from + next;
                from = start + leading_dashes(&raw[start..]);
                let mut budget = Budget::new(0);
                let all = known.within(&raw, start, from, &mut budget).ok().unwrap();
                read.extend(all.iter().map(|it| (it.dashes, it.len)));
            }
            read.sort_unstable();
            assert_eq!(read, expected, "{names:?} {raw:?}");
            found += read.len();
        }
        assert!(found > 10_000, "{found}");
    }

    /// Les frontières que les logiciels écrivent, de longueurs variées.
    fn usual_boundary(rank: usize) -> String {
        let n = 1_700_000_000_000 + rank * 7_919;
        match rank % 8 {
            0 => format!("----=_Part_{}_{}.{n}", rank % 1_000, rank * 104_729),
            1 => format!("----=_NextPart_000_{rank:04X}_01DB1234.5678ABCD"),
            2 => format!("------------{n:024X}"),
            3 => format!("Apple-Mail=_{n:X}-89AB-4CDE"),
            4 => format!("Apple-Mail-{rank}-{n}"),
            5 => format!("--_NmP-{n:016x}-Part_1"),
            6 => format!("_000_{n:X}exemple_"),
            _ => format!("{n:028x}"),
        }
    }

    /// Un texte où un filet de tirets revient sans cesse, de toutes les longueurs ordinaires.
    fn ruled(rank: usize, size: usize) -> String {
        let (rule, every) = (5 + rank * 13 % 96, 1 + rank * 7 % 20);
        let mut text = String::with_capacity(size + 200);
        while text.len() < size {
            text.push_str(&"-".repeat(rule));
            text.push_str(["\r\n", "+------+\r\n", " Article ---\r\n"][rank % 3]);
            for _ in 1..every {
                text.push_str("2026-09-01 10:00:00 INFO sauvegarde finie\r\n");
            }
        }
        text
    }

    /// Une lettre à deux versions, dont le texte a des filets.
    fn letter(rank: usize, size: usize) -> String {
        let line = usual_boundary(rank);
        format!(
            "From: l{rank}@exemple.invalid\r\nSubject: lettre {rank}\r\n\
             Content-Type: multipart/alternative;\r\n\tboundary=\"{line}\"\r\n\r\n\
             --{line}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n\
             --{line}\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>lettre</p>\r\n--{line}--\r\n",
            ruled(rank, size)
        )
    }

    /// Un message, ses pièces, une facture à la fin.
    fn sent(line: &str, parts: &[String]) -> String {
        let parts: String = parts
            .iter()
            .map(|it| format!("--{line}\r\n{it}\r\n"))
            .collect();
        format!(
            "From: marie@exemple.invalid\r\nSubject: envoi\r\n\
             Content-Type: multipart/mixed; boundary=\"{line}\"\r\n\r\n{parts}\
             --{line}\r\nContent-Type: application/pdf; name=\"facture.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\nJVBERg==\r\n--{line}--\r\n"
        )
    }

    fn has_its_invoice(message: &Message<'_>) {
        let invoice = message.attachments().last().unwrap();
        assert_eq!(invoice.attachment_name(), Some("facture.pdf"));
        assert_eq!(invoice.contents(), b"%PDF");
    }

    /// Des filets de tirets dans un texte honnête ne coûtent rien à la lecture : les mêmes pièces, les
    /// mêmes noms, les mêmes octets que `mail-parser` seul.
    #[test]
    fn rules_of_dashes_in_a_text_hide_no_attachment() {
        let same = |raw: &str| {
            assert!(is_untouched(raw));
            let message = read(raw);
            has_its_invoice(&message);
            assert!(message == alone(raw));
        };
        for rank in 0..24 {
            let journal = format!(
                "Content-Type: text/plain; name=\"journal.txt\"\r\n\r\n{}",
                ruled(rank, (1 + rank % 3 * 2) << 20)
            );
            same(&sent(
                &usual_boundary(rank * 3),
                &[letter(rank, 1_000), journal],
            ));
        }
        // Un gros journal à filets serrés, sous trois frontières qui se ressemblent.
        let table = format!("{}\r\n", ["-".repeat(40), "-".repeat(18)].join("+")).repeat(150_000);
        same(&sent(
            &usual_boundary(16),
            &[letter(0, 100), letter(8, 100), format!("\r\n{table}")],
        ));
        // Le même, au plus gros de ce que les serveurs acceptent.
        let journal = format!(
            "Content-Type: text/plain; name=\"journal.txt\"\r\n\r\n{}",
            ruled(4, 25 << 20)
        );
        same(&sent(&usual_boundary(2), &[letter(8, 100), journal]));
        // Des archives : des centaines de lettres, chacune sa frontière.
        for (count, size) in [(400, 4_000), (1_500, 2_000)] {
            let all: Vec<String> = (0..count)
                .map(|i| format!("Content-Type: message/rfc822\r\n\r\n{}", letter(i, size)))
                .collect();
            same(&sent(&usual_boundary(2), &all));
        }
    }

    /// Ce que le compte doit continuer de refuser : une frontière démesurée, des frontières qui se
    /// commencent toutes l'une l'autre, ou faites de tirets, devant un texte de tirets.
    #[test]
    fn boundaries_made_to_be_compared_everywhere_stay_cheap() {
        let declare = |line: &str| {
            format!("--A\r\nContent-Type: multipart/mixed; boundary=\"{line}\"\r\n\r\n")
        };
        let around = |inner: &str| {
            format!(
                "Subject: s\r\nContent-Type: multipart/mixed; boundary=A\r\n\r\n{inner}--A--\r\n"
            )
        };
        let chained: String = (1..255).map(|i| declare(&"a".repeat(i))).collect();
        let dashed: String = (1..255).map(|i| declare(&"-".repeat(i))).collect();
        let ended: String = (1..254)
            .map(|i| declare(&format!("{}x", "-".repeat(i))))
            .collect();
        let dashes = "-".repeat(4 << 20);
        for raw in [
            around(&format!("{}{dashes}\r\n", declare(&"-".repeat(800_000)))),
            around(&format!(
                "{chained}{}\r\n",
                format!("--{}\r\n", "a".repeat(253)).repeat(16_000)
            )),
            around(&format!("{dashed}{dashes}\r\n")),
            // Peu de frontières, mais chacune se compare presque en entier à chaque tiret.
            around(&format!(
                "{}{}\r\n",
                declare(&format!("{}x", "-".repeat(250))).repeat(50),
                "-".repeat(8 << 20)
            )),
            around(&format!(
                "{}{}\r\n",
                declare(&"a--".repeat(85)).repeat(50),
                "a--".repeat(3 << 20)
            )),
            around(&format!("{ended}{dashes}\r\n")),
            around(&format!(
                "{ended}{}\r\n",
                format!("{}x\r\n", "-".repeat(256)).repeat(16_000)
            )),
        ] {
            assert_eq!(read(&raw).subject(), Some("s"));
        }
        // Ce que l'analyseur comparerait se compte avant lui, relectures comprises.
        let before_dashes = |count: usize, dashes: usize| {
            let line = declare(&format!("{}x", "-".repeat(dashes)));
            around(&format!(
                "{}{}\r\n",
                line.repeat(count),
                "-".repeat(8 << 20)
            ))
        };
        for (count, dashes, scope, changed) in [
            (1, 13, Scope::Everything, false),
            (20, 13, Scope::Everything, true),
            (1, 250, Scope::FirstLevel, true),
        ] {
            let raw = before_dashes(count, dashes);
            let reading = Reading::affordable(raw.as_bytes(), &Budget::new(raw.len()));
            assert!(reading.scope == scope, "{count} {dashes}");
            assert_eq!(reading.changed, changed, "{count} {dashes}");
        }
    }

    /// Un budget épuisé referme les messages joints, puis les `multipart` les uns dans les autres. Les
    /// pièces du premier niveau restent, avec leur nom et leurs octets.
    #[test]
    fn a_spent_budget_keeps_the_parts_of_the_first_level() {
        let forward = |i| format!("Content-Type: message/rfc822\r\n\r\n{}", letter(i, 200));
        // Trop de messages joints : ils se ferment, et le reste se lit comme toujours.
        let mut parts: Vec<String> = (0..40_000)
            .map(|i| {
                format!(
                    "Content-Type: message/rfc822\r\n\r\n{}",
                    "a: b\r\n".repeat(20) + &i.to_string()
                )
            })
            .collect();
        parts.insert(0, letter(3, 100));
        let raw = sent("dehors", &parts);
        let message = read(&raw);
        has_its_invoice(&message);
        assert_eq!(message.attachments.len(), 40_001);
        let text = message.body_text(0).unwrap();
        assert!(text.contains("INFO sauvegarde finie"), "{text}");
        assert_eq!(message.body_html(0).unwrap(), "<p>lettre</p>");
        let joined = message.attachment(0).unwrap();
        assert!(joined.is_content_type("message", "rfc822"));
        assert!(joined.contents() == format!("{}0", "a: b\r\n".repeat(20)).as_bytes());

        // Un message ordinaire, sous des budgets de plus en plus larges : il s'ouvre par étapes, et sa
        // facture est là dès la première.
        let raw = sent("dehors", &[letter(3, 100), forward(0), forward(1)]);
        let opened = |budget: &Budget| {
            let message = parse_within(raw.as_bytes(), budget, None).unwrap();
            assert_eq!(message.raw_message, raw.as_bytes());
            if message.parts.len() > 1 {
                has_its_invoice(&message);
                assert_eq!(message.attachments.len(), 3, "{budget:?}");
            }
            message.parts.len()
        };
        let full = Budget::new(raw.len());
        let steps = |budgets: &dyn Fn(usize) -> Budget| {
            let mut steps: Vec<usize> = (1..1_000).map(|it| opened(&budgets(it))).collect();
            steps.dedup();
            steps
        };
        let by_pieces = steps(&|pieces| Budget {
            pieces,
            ..full.clone()
        });
        assert_eq!(by_pieces, [1, 5, 7]);
        assert_eq!(
            steps(&|work| Budget {
                work,
                ..full.clone()
            })[..2],
            [1, 5]
        );
    }

    /// Le contenu entier en un seul texte n'attend plus que trois cas : un premier niveau qui a lui-même
    /// trop de pièces, une frontière du message faite pour être comparée partout, et un type qu'on ne
    /// sait pas changer sans changer ce qu'il dit.
    #[test]
    fn only_a_first_level_out_of_reach_is_one_text() {
        let crowd = |count: usize| {
            let part = "--A\n\n".repeat(count);
            format!(
                "Subject: s\r\nContent-Type: multipart/mixed; boundary=A\r\n\r\n{part}--A--\r\n"
            )
        };
        let (raw, less) = (crowd(400_000), crowd(300_000));
        assert_eq!(read(&raw).parts.len(), 1);
        assert_eq!(read(&less).parts.len(), 300_001);
        // La frontière du message lui-même, devant un texte de tirets.
        let dashes = "-".repeat(8 << 20);
        for (line, parts) in [
            (format!("{}x", "-".repeat(250)), 1),
            ("-".repeat(9), 1),
            (format!("{}x", "-".repeat(60)), 3),
        ] {
            let raw = sent(&line, &[format!("\r\n{dashes}")]);
            assert_eq!(read(&raw).parts.len(), parts, "{line}");
        }
        let hidden = "Content-Type: (message message message message message message message message)\
                      message/rfc822\r\n\r\na: b\r\n\r\nx";
        let raw = sent("dehors", &[hidden.to_owned()]);
        let mut budget = Budget::new(raw.len());
        assert_eq!(parse(raw.as_bytes()).unwrap().attachments.len(), 2);
        budget.pieces = 60;
        let message = parse_within(raw.as_bytes(), &budget, None).unwrap();
        assert_eq!((message.parts.len(), message.subject()), (1, Some("envoi")));
    }

    /// Un champ coupé dans un texte qui le citait le reste : trois octets, et rien d'autre.
    #[test]
    fn a_cut_in_a_text_stays_and_costs_three_bytes() {
        let raw = format!(
            "Subject: s\r\nContent-Type: multipart/mixed; boundary=O\r\n\r\n\
             --O\r\nContent-Type: multipart/mixed; boundary=P\r\n\r\n--P\r\n\r\nx\r\n--P--\r\n\
             --O\r\nContent-Type: text/plain\r\n\r\nvoici : --P\r\ncle: {}\r\n--O--\r\n",
            "abc;".repeat(400_000)
        );
        let (message, expected) = (read(&raw), alone(&raw));
        assert_eq!(message.raw_message, raw.as_bytes());
        assert_eq!(message.parts.len(), expected.parts.len());
        let last = message.parts.len() - 1;
        for (rank, (part, whole)) in message.parts.iter().zip(&expected.parts).enumerate() {
            let changed = part.contents().iter().zip(whole.contents());
            let changed = changed.filter(|(a, b)| a != b).count();
            assert_eq!(part.contents().len(), whole.contents().len());
            assert_eq!(changed, if rank == last { 3 } else { 0 });
        }
    }

    /// Un texte encodé qui citait un type refermé reste **décodé** : ses octets ne sont plus à la place
    /// de ceux du message, et le type y reste changé.
    #[test]
    fn a_closed_type_quoted_in_an_encoded_text_leaves_it_decoded() {
        let joined = "Content-Type: message/rfc822\r\n\r\n";
        let raw = format!(
            "Subject: s\r\nContent-Type: multipart/mixed; boundary=O\r\n\r\n\
             --O\r\nContent-Type: multipart/mixed; boundary=P\r\n\r\n--P\r\n\r\nx\r\n--P--\r\n\
             --O\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: quoted-printable\r\n\r\n\
             caf=C3=A9 :\r\n--P\r\n{joined}la suite du texte\r\n\
             --O\r\n{}Subject: au fond\r\n\r\nx\r\n--O--\r\n",
            joined.repeat(MAX_NESTED + 10)
        );
        let message = read(&raw);
        // Les messages joints sans fin sont refermés, et celui que le texte cite avec eux.
        assert!(matches!(message.parts[4].body, PartType::Binary(_)));
        assert_eq!(
            message.parts[3].text_contents().unwrap(),
            format!("café :\r\n--P\r\n{joined}la suite du texte").replace("message", "messagx")
        );
    }

    /// Ce que l'analyseur relirait sans fin, à toutes les places d'un message, sous toutes les fins :
    /// quoi qu'il reçoive, son travail reste sous le compte. C'est un compte, pas une durée.
    #[test]
    fn the_parser_never_gets_bytes_the_reading_did_not_accept() {
        let words = format!("Keywords:{}", " =?aa?q?".repeat(1_500));
        let deep = format!(
            "Subject: x\r\nContent-Type: multipart/mixed; boundary=I\r\n\r\n--I\r\n{words}"
        );
        let encoded = |inner: &str| format!("{ENCODED}\r\n\r\n{}", quoted(inner));
        let hostile = [
            words.clone(),
            words.replace("Keywords", "Subject"),
            format!("Content-Type: text/plain; a={}", "'*b".repeat(3_000)),
            format!("Content-Disposition: attachment; a={}", "'*b".repeat(3_000)),
            "--A\r\nContent-Type: multipart/mixed; boundary=z\r\n\r\nx\r\n".repeat(300),
            "Content-Type: message/rfc822\r\n\r\n".repeat(80),
            encoded(&deep),
            encoded(&format!("{deep}\r\n \r\n")),
            encoded(&format!("Subject: x\r\n{words}\r\n\r\ny")),
        ];
        let base = "Subject: s\r\nContent-Type: multipart/mixed; boundary=A\r\n\r\n\
                    --A\r\nContent-Type: text/plain\r\n\r\nun texte, --B\r\nsuite\r\n\
                    --A\r\nContent-Type: message/rfc822\r\n\r\nSubject: joint\r\n\
                    Content-Type: message/rfc822\r\n\r\nSubject: joint dans un joint\r\n\r\ny\r\n\
                    --A\r\nContent-Type: multipart/digest; boundary=D\r\n\r\n\
                    --D\r\n\r\nSubject: lettre\r\n\r\nz\r\n--D\r\n\r\n--D--\r\n\
                    --A\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n\
                    --B\r\n\r\nt\r\n--B\r\nContent-Type: text/html\r\n\r\nh\r\n--B--\r\n\
                    --A\r\n\r\nfin\r\n--A--\r\n";
        let lines: Vec<&str> = base.split_inclusive('\n').collect();
        let ends = [
            "",
            "\r\n",
            "\r\n\r\n",
            "\r\n \r\n",
            "\r\n\t\r\n",
            "\n",
            "\r",
            "\r\n\r\nx",
            "\r\n \r\nx",
            "\r\n--A--\r\n",
            "\r\n\r\nx\r\n--A--\r\n",
            "\r\n \r\nx\r\n--A--\r\n",
        ];
        let small = Budget {
            fields: 4_096,
            rescans: 4_096,
            copies: 4_096,
            ..Budget::new(1 << 16)
        };
        let (mut read, mut refused) = (0, 0);
        let mut check = |raw: &str| {
            let given = given_during(|| {
                headers_by(
                    &MessageParser::default(),
                    raw.as_bytes(),
                    &mut small.clone(),
                );
                // De rares tirages atteignent un `debug_assert!` de `mail-parser`, sans effet dans le
                // programme livré. Ce qu'il a reçu compte quand même.
                let whole = || parse_within(raw.as_bytes(), &small, None).is_some();
                refused += usize::from(std::panic::catch_unwind(whole).is_err());
                read += 1;
            });
            assert!(!given.is_empty());
            for one in given {
                let Ok(work) = std::panic::catch_unwind(|| work_on(&one)) else {
                    continue;
                };
                // Chaque champ peut coûter quelques lectures ordinaires de lui-même.
                assert!(work < 60_000 + 40 * one.len(), "{work} pour {}", one.len());
            }
        };
        for chunk in &hostile {
            // Le compte voit ce morceau, sauf l'empilement, qui ne coûte que de la profondeur.
            let bare = format!("{}{chunk}\r\n--A--\r\n", lines[..4].concat());
            let stacked = chunk.starts_with("Content-Type: message");
            assert!(stacked || work_on(bare.as_bytes()) > 0, "{:.60}", chunk);
            for at in 0..=lines.len() {
                let before = lines[..at].concat();
                // Au bout du message, sous toutes les fins ; puis avec la suite du message.
                for end in ends {
                    check(&format!("{before}{chunk}{end}"));
                }
                check(&format!("{before}{chunk}\r\n{}", lines[at..].concat()));
            }
        }
        // Plusieurs à la fois, au hasard.
        let mut pick = dice(0x5851_F42D_4C95_7F2D);
        for _ in 0..1_500 {
            let mut raw = String::new();
            for _ in 0..3 + pick(25) {
                match pick(6) {
                    0 => raw.push_str(&hostile[pick(hostile.len())]),
                    _ => raw.push_str(lines[pick(lines.len())]),
                }
                raw.push_str(["", "", "\r\n", " "][pick(4)]);
            }
            raw.push_str(ends[pick(ends.len())]);
            check(&raw);
        }
        assert!(refused * 20 < read, "{refused} sur {read}");
        // Le témoin : les mêmes octets, sans le parcours, passent bien au-dessus.
        let worst = |it: &String| work_on(format!("Subject: s\r\n{it}").as_bytes());
        assert!(worst(&hostile[0]) > 5_000_000);
        assert!(worst(&hostile[2]) > 5_000_000);
    }

    /// Le message qui coûtait des dizaines de secondes : des en-têtes sans fin, que l'analyseur lit puis
    /// jette sans le dire.
    #[test]
    fn headers_that_never_end_are_not_read_again() {
        let words = format!("Keywords:{}", " =?aa?q?".repeat(100_000));
        let top = |kind: &str| {
            format!("Subject: s\r\nContent-Type: multipart/{kind}; boundary=A\r\n\r\n--A\r\n")
        };
        let joined = "Content-Type: message/rfc822\r\n\r\n";
        for before in [
            top("mixed"),
            top("mixed") + joined,
            top("mixed") + joined + joined,
            top("digest"),
            top("digest") + "\r\n",
            top("mixed") + "Content-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\n",
        ] {
            for end in [
                "",
                "\r\n",
                "\r\n \r\n",
                "\r\n\r\n",
                "\r\n \r\nx\r\n--A--\r\n",
            ] {
                read(&format!("{before}{words}{end}"));
            }
        }
    }

    /// Rien n'atteint `mail-parser` autrement que par les deux portes.
    #[test]
    fn only_two_doors_lead_to_the_parser() {
        let code = include_str!("mime.rs");
        let code = code.split("mod tests {").next().unwrap();
        assert_eq!(code.matches(".parse(").count(), 1);
        assert_eq!(code.matches(".parse_headers(").count(), 1);
    }

    /// Un pied de liste sans type mais encodé, juste après la fin du condensé, ne le referme pas.
    #[test]
    fn a_digest_ended_without_a_blank_line_still_opens() {
        let one = "--D\r\n\r\nSubject: un\r\n\r\nbonjour\r\n\r\n".repeat(3);
        for gap in ["\r\n", "\r\n\r\n"] {
            let raw = format!(
                "Subject: liste\r\nContent-Type: multipart/mixed; boundary=O\r\n\r\n\
                 --O\r\n\r\ntable\r\n--O\r\nContent-Type: multipart/digest; boundary=D\r\n\r\n\
                 {one}--D--{gap}--O\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n\
                 pied\r\n--O--\r\n"
            );
            assert!(read(&raw) == alone(&raw), "{gap:?}");
        }
    }

    /// Ce que le journal garde d'une lecture partielle : le numéro du message, sa taille, ce qui
    /// s'ouvre. Jamais un mot de lui.
    #[test]
    fn a_partial_reading_is_logged_with_the_number_of_the_message_alone() {
        use std::fmt::Write as _;
        use tracing::field::{Field, Visit};
        use tracing::span::{Attributes, Id, Record};

        thread_local!(static SAID: RefCell<String> = const { RefCell::new(String::new()) });
        struct Lines;
        impl Visit for Lines {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                SAID.with_borrow_mut(|it| writeln!(it, "{field}={value:?}").unwrap());
            }
        }
        impl tracing::Subscriber for Lines {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &Attributes<'_>) -> Id {
                Id::from_u64(1)
            }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                event.record(&mut Lines);
            }
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }
        // Pour tout le processus : `tracing` retient si quelqu'un écoute un endroit du code, et c'est
        // le premier fil qui y passe qui le décide. Chaque fil ne lit que ce qu'il a dit.
        tracing::subscriber::set_global_default(Lines).unwrap();
        let logged = |raw: &str| {
            SAID.take();
            parse_stored(MessageId(4_217), raw.as_bytes()).unwrap();
            SAID.take()
        };
        let said = logged(&costly());
        assert!(said.contains("id=4217\n"), "{said}");
        for word in ["devis", "exemple", "arie"] {
            assert!(!said.contains(word), "{said}");
        }
        // Une frontière qui ne vient jamais se lit comme `mail-parser` la lirait : rien ne manque.
        assert_eq!(logged(&without_boundaries(12_000)), "");
        assert_eq!(logged(&letter(0, 100)), "");
    }

    /// Le message sans ses contenus décodés : un type qu'ils citent y reste changé.
    fn without_decoded(mut message: Message<'_>) -> Message<'_> {
        for part in &mut message.parts {
            match &mut part.body {
                PartType::Text(text) | PartType::Html(text) if part.encoding != Encoding::None => {
                    *text = "".into();
                }
                PartType::Message(inner) => {
                    *inner = without_decoded(std::mem::take(inner));
                }
                _ => {}
            }
        }
        message
    }

    /// Sur des messages de toutes les formes, le parcours voit chaque message joint et chaque frontière
    /// que l'analyseur voit, et ce qu'il change ne change pas la lecture.
    #[test]
    fn nothing_the_parser_opens_escapes_the_reading() {
        const LINES: [&str; 38] = [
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
            "--",
            "---",
            "-----",
            "------------",
            "----",
            "------a",
            "------a--",
            "----a",
            "-------a",
            "texte -------- b",
            "Content-Type: multipart/mixed; boundary=\"----a\"",
            "Content-Type: multipart/mixed; boundary=\"--a\"",
            "Content-Type: multipart/mixed; boundary=\"--\"",
            "Content-Type: multipart/related; boundary=\"----\"",
        ];
        let mut pick = dice(0x9E37_79B9_7F4A_7C15);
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
            let reading = Reading::of(raw.as_bytes(), Scope::Everything, &mut budget)
                .ok()
                .unwrap();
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
                let read = parse_within(raw.as_bytes(), &budget, None).unwrap();
                assert!(
                    without_decoded(read) == without_decoded(expected.clone()),
                    "{raw:?}"
                );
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
