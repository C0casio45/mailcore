//! Ce qu'une demande veut dire : une personne, une époque, une pièce, un sens, un dossier, et les
//! mots qui restent.
//!
//! Rien n'est cherché ici. Un morceau compris garde sa place dans le texte : le client peut le
//! montrer, et l'utilisateur le retirer.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use super::period::{self, Clock, Period};
use crate::index::plan::{Analyzers, Word, is_gap};
use crate::index::tolerant::{is_function_word, tokens};
use crate::model::{Folder, FolderId, FolderKind};
use crate::store::souvenir::Known;

/// Combien de personnes une demande peut nommer.
const PEOPLE: usize = 3;
/// Combien d'adresses une personne peut avoir : au-delà, son nom suffit.
const ADDRESSES: usize = 20;

/// Le genre d'un morceau compris.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// « De Paul ».
    Person,
    /// « L'an dernier ».
    Period,
    /// « Le pdf ».
    Attachment,
    /// « Que j'ai envoyé ».
    Direction,
    /// « Dans la corbeille ».
    Folder,
}

/// Le côté où la personne est cherchée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Elle a écrit.
    From,
    /// On lui a écrit, ou elle était en copie.
    To,
    /// L'un ou l'autre.
    With,
}

/// Une pièce jointe demandée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    /// N'importe laquelle.
    Any,
    /// Un PDF. Le seul type que le store connaît.
    Pdf,
    /// Une photo, une image.
    Image,
    /// Un tableur.
    Sheet,
    /// Un texte bureautique.
    Document,
}

impl Piece {
    /// Faux quand on sait seulement qu'il y a une pièce, pas de quel type.
    #[must_use]
    pub const fn is_exact(self) -> bool {
        matches!(self, Self::Any | Self::Pdf)
    }
}

/// Quelqu'un du carnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Someone {
    /// Le nom affiché, tel que vu.
    pub name: Option<String>,
    /// L'adresse.
    pub address: String,
}

/// Ce qu'un morceau veut dire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// Une personne — toutes celles qui portent ce nom.
    Person {
        /// De quel côté.
        role: Role,
        /// Le nom tel que tapé, replié : « eloise », « banque ouest ».
        name: String,
        /// Qui le porte, au carnet. Plusieurs : ce sont des homonymes, et tous sont cherchés.
        people: Vec<Someone>,
        /// Combien d'autres le portent encore.
        more: usize,
    },
    /// Une époque.
    Period(Period),
    /// Une pièce jointe.
    Attachment(Piece),
    /// Vrai pour « envoyé par moi ».
    Direction(bool),
    /// Des dossiers, tels qu'ils s'appellent.
    Folder(Vec<(FolderId, String)>),
}

impl What {
    /// Le genre.
    #[must_use]
    pub const fn kind(&self) -> Kind {
        match self {
            Self::Person { .. } => Kind::Person,
            Self::Period(_) => Kind::Period,
            Self::Attachment(_) => Kind::Attachment,
            Self::Direction(_) => Kind::Direction,
            Self::Folder(_) => Kind::Folder,
        }
    }
}

/// Un morceau compris.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Understood {
    /// Ce qu'il veut dire.
    pub what: What,
    /// Sa place dans le texte tapé, en octets, préposition comprise. `None` pour un choix fait à la
    /// main.
    pub span: Option<Range<usize>>,
    /// Faux si le morceau peut aussi être un mot ordinaire : « mars », « 2024 », un prénom nu.
    pub clear: bool,
    /// Ses mots, pour la lecture à la lettre.
    pub(super) literal: Vec<Word>,
}

/// Une demande lue.
#[derive(Debug, Default)]
pub(super) struct Reading {
    pub(super) understood: Vec<Understood>,
    /// Les mots qui restent des mots, et leur place.
    pub(super) words: Vec<(Word, Range<usize>)>,
}

struct Token {
    span: Range<usize>,
    /// Le morceau replié, ses parties jointes par un tiret : « mi-mars », `2024-118`.
    key: String,
    /// Les parties repliées, comme l'index les range.
    parts: Vec<String>,
    /// L'adresse, si c'en est une.
    address: Option<String>,
    word: Option<Word>,
}

impl Token {
    fn all(text: &str, analyzers: &mut Analyzers) -> Vec<Self> {
        let mut out = Vec::new();
        let mut start = 0;
        for chunk in text.split(is_gap) {
            let span = start..start + chunk.len();
            // Les séparateurs sont une apostrophe ou un blanc, courbe ou insécable compris.
            start = span.end + text[span.end..].chars().next().map_or(0, char::len_utf8);
            let parts = tokens(&mut analyzers.folded, chunk);
            if parts.is_empty() {
                continue;
            }
            let bare = chunk.trim_matches(|c: char| !c.is_alphanumeric());
            out.push(Self {
                span,
                key: parts.join("-"),
                parts,
                address: bare
                    .split_once('@')
                    .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'))
                    .then(|| bare.to_lowercase()),
                word: Word::of(chunk, &mut analyzers.exact),
            });
        }
        out
    }

    fn is_telling(&self) -> bool {
        self.word.as_ref().is_some_and(Word::is_telling)
    }
}

/// Le carnet, réduit à ce que la demande peut nommer.
struct Names<'a> {
    known: &'a [Known],
    /// Qui porte ce mot dans son nom.
    by_part: HashMap<String, BTreeSet<usize>>,
}

impl<'a> Names<'a> {
    fn new(known: &'a [Known], asked: &[Token], analyzers: &mut Analyzers) -> Self {
        let mut by_part: HashMap<String, BTreeSet<usize>> = asked
            .iter()
            .flat_map(|token| token.parts.iter())
            .filter(|part| can_name(part))
            .map(|part| (part.clone(), BTreeSet::new()))
            .collect();
        for (at, it) in known.iter().enumerate() {
            // Sans nom affiché, ce qui précède l'arobase en tient lieu.
            let name = it
                .name
                .as_deref()
                .filter(|name| !name.contains('@'))
                .or_else(|| it.address.split('@').next())
                .unwrap_or_default();
            for part in tokens(&mut analyzers.folded, name) {
                if let Some(who) = by_part.get_mut(&part) {
                    who.insert(at);
                }
            }
        }
        Self { known, by_part }
    }

    /// Ceux qui portent toutes les parties de ce mot.
    fn of(&self, token: &Token) -> BTreeSet<usize> {
        let mut parts = token.parts.iter().map(|part| self.by_part.get(part));
        let Some(Some(first)) = parts.next() else {
            return BTreeSet::new();
        };
        let mut who = first.clone();
        for more in parts {
            match more {
                Some(more) => who.retain(|it| more.contains(it)),
                None => return BTreeSet::new(),
            }
        }
        who
    }

    fn person(&self, role: Role, name: String, who: &BTreeSet<usize>) -> What {
        let mut who: Vec<&Known> = who.iter().map(|at| &self.known[*at]).collect();
        // Ceux à qui on écrit le plus d'abord ; l'adresse départage, pour un ordre stable.
        who.sort_by(|a, b| b.written.cmp(&a.written).then(a.address.cmp(&b.address)));
        What::Person {
            role,
            name,
            more: who.len().saturating_sub(ADDRESSES),
            people: who
                .into_iter()
                .take(ADDRESSES)
                .map(|it| Someone {
                    name: it.name.clone(),
                    address: it.address.clone(),
                })
                .collect(),
        }
    }
}

/// Un mot qui peut nommer quelqu'un. Les noms d'expéditeurs automatiques sont faits des autres.
fn can_name(part: &str) -> bool {
    part.chars().count() >= 2
        && !part.chars().all(char::is_numeric)
        && !is_function_word(part)
        && !matches!(
            part,
            "service"
                | "services"
                | "client"
                | "clients"
                | "contact"
                | "contacts"
                | "info"
                | "infos"
                | "information"
                | "support"
                | "noreply"
                | "reply"
                | "equipe"
                | "team"
                | "news"
                | "newsletter"
                | "facture"
                | "factures"
                | "commande"
                | "commandes"
                | "notification"
                | "notifications"
                | "via"
                | "groupe"
                | "group"
                | "liste"
                | "list"
                | "mail"
                | "mails"
                | "message"
                | "messages"
                | "email"
                | "com"
                | "fr"
                | "net"
                | "org"
        )
}

/// Ce qui relie deux mots d'un même nom : « banque de l'ouest ».
fn links(key: &str) -> bool {
    matches!(
        key,
        "de" | "du" | "des" | "d" | "l" | "la" | "le" | "les" | "et" | "of" | "the"
    )
}

/// Un article ou un possessif, entre la préposition et le nom : « de la banque », « à ma sœur ».
fn is_article(key: &str) -> bool {
    matches!(
        key,
        "l" | "la" | "le" | "les" | "the" | "mon" | "ma" | "mes" | "my" | "notre" | "nos"
    )
}

/// Les mots qui nomment une voie. Une rue porte le nom de quelqu'un ou une date, et n'est ni l'un ni
/// l'autre : « avenue du 8 mai 1945 ». « Place » n'y est pas, c'est aussi un billet.
fn streets(tokens: &[Token]) -> Vec<bool> {
    let key = |at: usize| tokens.get(at).map_or("", |it| it.key.as_str());
    let is_count = |at: usize| key(at).starts_with(|c: char| c.is_ascii_digit());
    let mut out = vec![false; tokens.len()];
    for at in 0..tokens.len() {
        if !matches!(
            key(at),
            "rue" | "avenue" | "boulevard" | "bd" | "allee" | "impasse" | "quai" | "faubourg"
        ) {
            continue;
        }
        let mut name = at + 1;
        while links(key(name)) {
            name += 1;
        }
        let mut end = name + 1;
        if is_count(name) {
            if period::is_calendar_word(key(end)) {
                end += 1;
                end += usize::from(is_count(end));
            }
        } else if !is_count(end)
            && !period::is_calendar_word(key(end))
            && tokens.get(end).is_some_and(Token::is_telling)
        {
            // Un prénom et un nom.
            end += 1;
        }
        if let Some(name) = out.get_mut(name..end.min(tokens.len())) {
            name.fill(true);
        }
    }
    out
}

/// Ce que dit la préposition devant un nom.
fn role_of(key: &str) -> Option<Role> {
    Some(match key {
        "de" | "du" | "des" | "d" | "par" | "chez" | "from" | "by" => Role::From,
        "a" | "au" | "aux" | "to" => Role::To,
        "avec" | "with" => Role::With,
        _ => return None,
    })
}

fn is_writing(key: &str) -> bool {
    matches!(
        key,
        "envoye"
            | "envoyee"
            | "envoyes"
            | "envoyees"
            | "ecrit"
            | "ecrite"
            | "ecrits"
            | "ecrites"
            | "transmis"
            | "transmise"
            | "transmises"
            | "transfere"
            | "transferee"
            | "transferes"
            | "adresse"
            | "adressee"
            | "adresses"
            | "repondu"
            | "sent"
    )
}

fn is_mail(key: &str) -> bool {
    matches!(
        key,
        "mail"
            | "mails"
            | "message"
            | "messages"
            | "courriel"
            | "courriels"
            | "email"
            | "emails"
            | "e-mail"
            | "e-mails"
    )
}

/// Un mot qui parle de la demande et non du message. Exigé seulement s'il est seul.
fn is_filler(tokens: &[Token], at: usize) -> bool {
    let key = tokens[at].key.as_str();
    let near = |step: isize| {
        at.checked_add_signed(step)
            .and_then(|at| tokens.get(at))
            .map(|it| it.key.as_str())
    };
    is_mail(key)
        || matches!(
            key,
            "tout" | "tous" | "toute" | "toutes" | "concernant" | "about"
        )
        || (matches!(key, "echange" | "echanges" | "conversation" | "discussion")
            && matches!(near(1), Some("avec" | "with")))
        || (key == "sujet" && near(-1) == Some("au"))
        || (key == "propos" && near(-1) == Some("a"))
}

/// Lit une demande. `skip` : les genres que l'utilisateur a rendus à la lettre, ou choisis à la main.
pub(super) fn read(
    text: &str,
    analyzers: &mut Analyzers,
    clock: &Clock,
    skip: &[Kind],
    known: &[Known],
    folders: &[Folder],
) -> Reading {
    let tokens = Token::all(text, analyzers);
    let mut reader = Reader {
        used: vec![false; tokens.len()],
        street: streets(&tokens),
        found: Vec::new(),
        tokens: &tokens,
    };
    // Les noms en deux mots d'abord — « Paul Avril » —, puis les dates, puis un nom seul.
    let names = if skip.contains(&Kind::Person) {
        None
    } else {
        Some(Names::new(known, &tokens, analyzers))
    };
    if let Some(names) = &names {
        reader.addresses(names);
        reader.full_names(names);
    }
    if !skip.contains(&Kind::Folder) {
        reader.folder(folders, analyzers);
    }
    if !skip.contains(&Kind::Attachment) {
        reader.attachment();
    }
    if !skip.contains(&Kind::Period) {
        reader.period(clock);
    }
    if let Some(names) = &names {
        reader.single_names(names);
    }
    // Après les personnes : « envoyée à Volta » n'est un sens que si Volta est quelqu'un.
    if !skip.contains(&Kind::Direction) {
        reader.direction();
    }
    reader.finish()
}

struct Reader<'a> {
    tokens: &'a [Token],
    used: Vec<bool>,
    /// Les mots qui nomment une voie : ils restent des mots.
    street: Vec<bool>,
    /// Ce qui a été compris, et les mots que ça prend.
    found: Vec<(Range<usize>, What, bool)>,
}

impl Reader<'_> {
    fn key(&self, at: usize) -> &str {
        self.tokens.get(at).map_or("", |it| it.key.as_str())
    }

    /// Vrai si le mot existe et n'est pris par rien.
    fn free(&self, at: usize) -> bool {
        self.used.get(at) == Some(&false) && !self.street[at]
    }

    fn take(&mut self, range: Range<usize>, what: What, clear: bool) {
        self.used[range.clone()].fill(true);
        self.found.push((range, what, clear));
    }

    fn people(&self) -> usize {
        self.found
            .iter()
            .filter(|(_, what, _)| what.kind() == Kind::Person)
            .count()
    }

    /// La préposition devant `at`, et le mot où elle commence.
    fn cue(&self, at: usize) -> (usize, Option<Role>) {
        let mut before = at;
        while before > 0 && self.free(before - 1) {
            let key = self.key(before - 1);
            if let Some(role) = role_of(key) {
                return (before - 1, Some(role));
            }
            if !is_article(key) {
                break;
            }
            before -= 1;
        }
        (at, None)
    }

    /// Le côté d'une personne nommée par `range`, d'après ce qui l'entoure.
    fn take_person(
        &mut self,
        range: Range<usize>,
        names: &Names<'_>,
        who: &BTreeSet<usize>,
        name: String,
    ) {
        let (start, cue) = self.cue(range.start);
        // « Ce que Thomas m'a envoyé ».
        let writes = cue.is_none()
            && matches!(self.key(range.end), "m" | "nous")
            && matches!(self.key(range.end + 1), "a" | "ont")
            && is_writing(self.key(range.end + 2));
        let role = match cue {
            Some(role) => role,
            None if writes => Role::From,
            None => Role::With,
        };
        let clear = cue.is_some() || writes || range.len() > 1;
        let what = names.person(role, name, who);
        self.take(start..range.end, what, clear);
    }

    /// Une adresse tapée en entier, connue ou non.
    fn addresses(&mut self, names: &Names<'_>) {
        for at in 0..self.tokens.len() {
            let Some(address) = self.tokens[at].address.clone() else {
                continue;
            };
            if self.people() == PEOPLE {
                return;
            }
            let (start, cue) = self.cue(at);
            let name = names
                .known
                .iter()
                .find(|it| it.address == address)
                .and_then(|it| it.name.clone());
            let what = What::Person {
                role: cue.unwrap_or(Role::With),
                name: address.clone(),
                people: vec![Someone { name, address }],
                more: 0,
            };
            self.take(start..at + 1, what, true);
        }
    }

    /// Deux mots ou plus du même nom.
    fn full_names(&mut self, names: &Names<'_>) {
        let mut at = 0;
        while at < self.tokens.len() && self.people() < PEOPLE {
            let mut who = names.of(&self.tokens[at]);
            if !self.free(at) || who.is_empty() {
                at += 1;
                continue;
            }
            let mut parts: Vec<&str> = self.tokens[at].parts.iter().map(String::as_str).collect();
            let mut end = at + 1;
            loop {
                let mut next = end;
                while next < self.tokens.len() && links(self.key(next)) {
                    next += 1;
                }
                let Some(token) = self.tokens.get(next).filter(|_| self.free(next)) else {
                    break;
                };
                let mut both = names.of(token);
                both.retain(|it| who.contains(it));
                if both.is_empty() || parts.contains(&token.key.as_str()) {
                    break;
                }
                who = both;
                parts.extend(token.parts.iter().map(String::as_str));
                end = next + 1;
            }
            if parts.len() < 2 {
                at += 1;
                continue;
            }
            let name = parts.join(" ");
            self.take_person(at..end, names, &who, name);
            at = end;
        }
    }

    /// Un seul mot : il faut une préposition, ou quelqu'un à qui on a déjà écrit.
    fn single_names(&mut self, names: &Names<'_>) {
        for at in 0..self.tokens.len() {
            if self.people() == PEOPLE {
                return;
            }
            let token = &self.tokens[at];
            if !self.free(at)
                || token.key.chars().count() < 3
                || token.parts.len() != 1
                || period::is_calendar_word(&token.key)
            {
                continue;
            }
            let mut who = names.of(token);
            if self.cue(at).1.is_none() {
                who.retain(|it| names.known[*it].written > 0);
            }
            if !who.is_empty() {
                let name = token.key.clone();
                self.take_person(at..at + 1, names, &who, name);
            }
        }
    }

    fn folder(&mut self, folders: &[Folder], analyzers: &mut Analyzers) {
        let names: Vec<Vec<String>> = folders
            .iter()
            .map(|it| {
                let last = it.path.rsplit(['/', '.']).next().unwrap_or(&it.path);
                tokens(&mut analyzers.folded, last)
            })
            .collect();
        for start in 0..self.tokens.len() {
            if !matches!(self.key(start), "dans" | "in") || !self.free(start) {
                continue;
            }
            let mut at = start + 1;
            while is_article(self.key(at)) {
                at += 1;
            }
            let said = matches!(self.key(at), "dossier" | "folder");
            if said {
                at += 1;
            }
            let kind = match self.key(at) {
                "corbeille" | "poubelle" | "trash" | "bin" => Some(FolderKind::Trash),
                "indesirables" | "indesirable" | "spam" | "spams" | "junk" => {
                    Some(FolderKind::Junk)
                }
                "envoyes" => Some(FolderKind::Sent),
                "brouillons" | "drafts" => Some(FolderKind::Drafts),
                "archives" | "archive" => Some(FolderKind::Archive),
                _ => None,
            };
            let chosen = |keep: &dyn Fn(usize) -> bool| -> Vec<(FolderId, String)> {
                folders
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| keep(*at))
                    .map(|(_, it)| (it.id, it.path.clone()))
                    .collect()
            };
            let (len, found) = match kind {
                Some(kind) => (1, chosen(&|at| folders[at].kind == kind)),
                None => {
                    // Le nom le plus long qui suit.
                    let follows = |name: &[String]| {
                        !name.is_empty()
                            && name
                                .iter()
                                .enumerate()
                                .all(|(step, part)| self.key(at + step) == part.as_str())
                    };
                    let len = names.iter().filter(|it| follows(it)).map(Vec::len).max();
                    let len = len.unwrap_or(0);
                    (
                        len,
                        chosen(&|at| names[at].len() == len && follows(&names[at])),
                    )
                }
            };
            if len > 0 && !found.is_empty() && self.used[start..at + len].iter().all(|it| !it) {
                self.take(start..at + len, What::Folder(found), said || kind.is_some());
                return;
            }
        }
    }

    fn attachment(&mut self) {
        for at in 0..self.tokens.len() {
            if !self.free(at) {
                continue;
            }
            let before = |step: usize| at.checked_sub(step).map_or("", |it| self.key(it));
            let next = self.key(at + 1);
            let (len, piece, clear) = match self.key(at) {
                "piece" | "pieces" | "fichier" | "fichiers" | "document" | "documents"
                    if matches!(next, "joint" | "jointe" | "joints" | "jointes") =>
                {
                    (2, Piece::Any, true)
                }
                "pj" | "pjs" | "attachment" | "attachments" => (1, Piece::Any, true),
                "pdf" | "pdfs" => (1, Piece::Pdf, true),
                "photo" | "photos" | "image" | "images" | "picture" | "pictures" => {
                    (1, Piece::Image, before(1) == "en")
                }
                "jpg" | "jpeg" | "png" => (1, Piece::Image, true),
                "excel" | "xls" | "xlsx" | "csv" | "tableur" | "spreadsheet" => {
                    (1, Piece::Sheet, true)
                }
                "docx" => (1, Piece::Document, true),
                "word" if matches!(before(1), "en" | "fichier" | "document") => {
                    (1, Piece::Document, true)
                }
                _ => continue,
            };
            // « En pdf », « avec une pj », « au format pdf » ; mais « sans pièce jointe » n'en veut pas.
            let mut start = at;
            while start > 0
                && self.free(start - 1)
                && matches!(
                    self.key(start - 1),
                    "en" | "avec"
                        | "une"
                        | "un"
                        | "la"
                        | "le"
                        | "les"
                        | "l"
                        | "au"
                        | "format"
                        | "with"
                        | "an"
                        | "in"
                        | "as"
                )
            {
                start -= 1;
            }
            if start > 0 && matches!(self.key(start - 1), "sans" | "without" | "no") {
                continue;
            }
            self.take(start..at + len, What::Attachment(piece), clear);
            return;
        }
    }

    fn direction(&mut self) {
        for at in 0..self.tokens.len() {
            if let Some((len, sent)) = self.direction_at(at)
                && self.used[at..at + len].iter().all(|it| !it)
            {
                self.take(at..at + len, What::Direction(sent), true);
                return;
            }
        }
    }

    /// Le sens dit à partir de ce mot, et combien de mots le disent.
    fn direction_at(&self, at: usize) -> Option<(usize, bool)> {
        let keys: Vec<&str> = (at..self.tokens.len().min(at + 6))
            .map(|it| self.key(it))
            .collect();
        match keys.as_slice() {
            [
                "que" | "qu",
                "j" | "je",
                "ai",
                "lui" | "leur" | "t" | "vous",
                verb,
                ..,
            ] if is_writing(verb) => Some((5, true)),
            ["que" | "qu", "j" | "je", "ai", verb, ..] if is_writing(verb) => Some((4, true)),
            [
                "que" | "qu",
                "je",
                "lui" | "leur" | "t" | "vous",
                "ai",
                verb,
                ..,
            ] if is_writing(verb) => Some((5, true)),
            ["j" | "je", "ai", verb, ..] if is_writing(verb) => Some((3, true)),
            ["i", "sent" | "wrote", ..] => Some((2, true)),
            ["mes" | "mon", "envoi" | "envois", ..]
            | ["ma" | "mes", "reponse" | "reponses", ..]
            | ["my", "reply" | "answer" | "replies", ..] => Some((2, true)),
            ["mes" | "mon" | "my", mail, ..]
                if is_mail(mail) && self.person_from(at + 2, Role::To) =>
            {
                Some((2, true))
            }
            ["m" | "nous", "a" | "ont", verb, ..] if is_writing(verb) => Some((3, false)),
            ["sent", "me", ..] => Some((2, false)),
            ["received", ..] if self.person_from(at + 1, Role::From) => Some((1, false)),
            [mail, "recu" | "recus", ..] if is_mail(mail) => Some((2, false)),
            [mail, "envoye" | "envoyes", ..] if is_mail(mail) => {
                Some((2, !self.person_from(at + 2, Role::From)))
            }
            // « Reçu de Claire » ; « un reçu de paiement » est un papier.
            ["recu" | "recue" | "recus" | "recues", ..] if self.person_from(at + 1, Role::From) => {
                Some((1, false))
            }
            [verb, ..] if is_writing(verb) && *verb != "adresse" && *verb != "adresses" => {
                if self.person_from(at + 1, Role::To) {
                    Some((1, true))
                } else if matches!(self.key(at + 1), "par" | "by")
                    && self.person_from(at + 1, Role::From)
                {
                    Some((1, false))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Vrai si une personne a été lue à partir de ce mot, préposition comprise, de ce côté.
    fn person_from(&self, at: usize, wanted: Role) -> bool {
        self.found.iter().any(|(range, what, _)| {
            range.start == at && matches!(what, What::Person { role, .. } if *role == wanted)
        })
    }

    fn period(&mut self, clock: &Clock) {
        let mut best: Option<(Range<usize>, period::Read)> = None;
        let mut at = 0;
        while at < self.tokens.len() {
            if !self.free(at) {
                at += 1;
                continue;
            }
            // Jusqu'au prochain mot déjà pris.
            let end = (at..self.tokens.len())
                .find(|it| !self.free(*it))
                .unwrap_or(self.tokens.len());
            let keys: Vec<&str> = (at..end).map(|it| self.key(it)).collect();
            let before = at.checked_sub(1).map(|it| self.key(it));
            match period::read(&keys, before, clock.today()) {
                Some(read) => {
                    let range = at..at + read.len;
                    at = range.end;
                    // La première claire, sinon la première.
                    if best
                        .as_ref()
                        .is_none_or(|(_, kept)| !kept.clear && read.clear)
                    {
                        best = Some((range, read));
                    }
                }
                None => at += 1,
            }
        }
        if let Some((range, read)) = best {
            self.take(range, What::Period(read.period), read.clear);
        }
    }

    fn finish(self) -> Reading {
        let mut found = self.found;
        found.sort_by_key(|(range, _, _)| range.start);
        let understood: Vec<Understood> = found
            .into_iter()
            .map(|(range, what, clear)| Understood {
                span: Some(
                    self.tokens[range.start].span.start..self.tokens[range.end - 1].span.end,
                ),
                clear,
                literal: distinct(
                    self.tokens[range]
                        .iter()
                        .filter(|it| it.is_telling())
                        .filter_map(|it| it.word.clone()),
                ),
                what,
            })
            .collect();
        let left: Vec<usize> = (0..self.tokens.len())
            .filter(|at| !self.used[*at])
            .collect();
        let pick = |keep: &dyn Fn(usize) -> bool| -> Vec<(Word, Range<usize>)> {
            let mut out: Vec<(Word, Range<usize>)> = Vec::new();
            for at in left.iter().copied().filter(|at| keep(*at)) {
                if let Some(word) = &self.tokens[at].word
                    && !out.iter().any(|(kept, _)| kept == word)
                {
                    out.push((word.clone(), self.tokens[at].span.clone()));
                }
            }
            out
        };
        let mut words = pick(&|at| self.tokens[at].is_telling() && !is_filler(self.tokens, at));
        // « Mail » tout seul se cherche ; « où est la » aussi.
        if words.is_empty() && understood.is_empty() {
            words = pick(&|at| self.tokens[at].is_telling());
        }
        if words.is_empty() && understood.is_empty() {
            words = pick(&|_| true);
        }
        Reading { understood, words }
    }
}

fn distinct(words: impl Iterator<Item = Word>) -> Vec<Word> {
    let mut out = Vec::new();
    for word in words {
        if !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn known(name: &str, address: &str, written: i64) -> Known {
        Known {
            address: address.to_owned(),
            name: Some(name.to_owned()),
            written,
        }
    }

    /// Ce qui est compris, avec le texte pris, puis les mots qui restent.
    fn told(text: &str) -> (Vec<String>, String) {
        let index = tantivy::Index::create_in_ram(tantivy::schema::Schema::builder().build());
        crate::index::tolerant::register(&index);
        let get = |name: &str| index.tokenizers().get(name).unwrap();
        let mut analyzers = Analyzers {
            exact: get("default"),
            stemmed: get(crate::index::tolerant::STEMMED),
            folded: get(crate::index::tolerant::FOLDED),
        };
        let people = [
            known("Paul Durand", "paul.durand@exemple.invalid", 3),
            known("Paul Avril", "p.avril@notaires.invalid", 0),
            known("Éloïse Garnier", "e.garnier@exemple.invalid", 2),
            known("Banque de l'Ouest", "conseiller@banque-ouest.invalid", 0),
            known("Service Client Carte", "ne-pas-repondre@carte.invalid", 0),
            known("Volta Énergie", "factures@volta.invalid", 1),
        ];
        let folder = |id: i64, path: &str, kind| Folder {
            id: FolderId(id),
            account: crate::model::AccountId(1),
            path: path.to_owned(),
            kind,
        };
        let folders = [
            folder(1, "INBOX/Travaux", FolderKind::Other),
            folder(2, "Corbeille", FolderKind::Trash),
        ];
        let clock = Clock::utc(mailcal::time::days_from_civil(2026, 12, 29));
        let read = read(text, &mut analyzers, &clock, &[], &people, &folders);
        let understood = read
            .understood
            .iter()
            .map(|it| {
                let what = match &it.what {
                    What::Person { role, name, .. } => format!("{role:?} {name}"),
                    What::Period(_) => "Period".to_owned(),
                    What::Attachment(piece) => format!("{piece:?}"),
                    What::Direction(sent) => if *sent { "Sent" } else { "Received" }.to_owned(),
                    What::Folder(folders) => format!("Folder {}", folders[0].1),
                };
                let sure = if it.clear { "" } else { " ?" };
                format!("{what} « {} »{sure}", &text[it.span.clone().unwrap()])
            })
            .collect();
        let words = read.words.iter().map(|(_, span)| &text[span.clone()]);
        (understood, words.collect::<Vec<_>>().join(" "))
    }

    #[test]
    fn what_is_understood_and_what_stays_a_word() {
        let check = |text: &str, understood: &[&str], words: &str| {
            let (found, left) = told(text);
            assert_eq!(
                (found.as_slice(), left.as_str()),
                (understood.map_str().as_slice(), words),
                "{text}"
            );
        };
        check(
            "facture de Paul l'an dernier",
            &["From paul « de Paul »", "Period « l'an dernier »"],
            "facture",
        );
        check(
            "photos d'eloise",
            &["Image « photos » ?", "From eloise « d'eloise »"],
            "",
        );
        check(
            "mail de la banque en mars",
            &["From banque « de la banque »", "Period « en mars »"],
            "",
        );
        check(
            "prêt banque de l'ouest",
            &["With banque ouest « banque de l'ouest »"],
            "prêt",
        );
        check(
            "compromis Paul Avril",
            &["With paul avril « Paul Avril »"],
            "compromis",
        );
        check(
            "ce que j'ai envoyé à Paul cet été",
            &[
                "Sent « que j'ai envoyé »",
                "To paul « à Paul »",
                "Period « cet été »",
            ],
            "",
        );
        check(
            "ce que Paul m'a envoyé en 2019",
            &[
                "From paul « Paul »",
                "Received « m'a envoyé »",
                "Period « en 2019 »",
            ],
            "",
        );
        check(
            "résiliation envoyée à volta",
            &["Sent « envoyée »", "To volta « à volta »"],
            "résiliation",
        );
        check(
            "devis en pdf dans le dossier travaux",
            &[
                "Pdf « en pdf »",
                "Folder INBOX/Travaux « dans le dossier travaux »",
            ],
            "devis",
        );
        check(
            "facture rue Volta en mars 2024 avec Paul",
            &["Period « en mars 2024 »", "With paul « avec Paul »"],
            "facture rue Volta",
        );
        check(
            "contrat dans la corbeille",
            &["Folder Corbeille « dans la corbeille »"],
            "contrat",
        );
    }

    /// Ce qui ressemble à un morceau et n'en est pas un.
    #[test]
    fn ordinary_words_stay_words() {
        for (text, words) in [
            ("billet de train", "billet train"),
            ("carte de visite", "carte visite"),
            ("sans pièce jointe", "sans pièce jointe"),
            ("il a envoyé sa fille", "envoyé fille"),
            ("reçu de paiement", "reçu paiement"),
            ("le chèque a été encaissé", "chèque été encaissé"),
            ("promis mais pas livré", "promis mais livré"),
            ("dossier 2024-118", "dossier 2024-118"),
            ("payment received", "payment received"),
            ("mail", "mail"),
            ("travaux rue Paul Durand", "travaux rue Paul Durand"),
            ("avenue du 8 mai 1945", "avenue 8 mai 1945"),
            ("boulevard de la Volta", "boulevard Volta"),
            ("rue", "rue"),
        ] {
            assert_eq!(told(text), (Vec::new(), words.to_owned()), "{text}");
        }
    }

    trait MapStr {
        fn map_str(&self) -> Vec<String>;
    }
    impl MapStr for &[&str] {
        fn map_str(&self) -> Vec<String> {
            self.iter().map(|it| (*it).to_owned()).collect()
        }
    }
}
