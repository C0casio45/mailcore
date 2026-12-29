//! `search.query` quand le client demande à être **compris** : une personne, une époque, une pièce,
//! quelques mots. La conception est dans `docs/design-recherche-souvenir.md`.
//!
//! ## Facultatif, et l'écho le prouve
//!
//! Sans [`Params::interpret`], [`Params::filters`] ni [`Params::after`], la réponse est celle
//! d'avant. Un démon plus ancien ignore ces champs sans le dire : un client les envoie s'il lit
//! [`FEATURES`] dans `server.hello`, et tient pour appliqué ce que rend
//! [`Recollected::interpretation`], rien d'autre.
//!
//! ## La boîte n'est pas tenue
//!
//! Ces fonctions prennent un index et une connexion à elles.

use mailcore::MessageId;
use mailcore::index::recollect::period::{Clock, Day, civil};
use mailcore::index::recollect::{
    Ask, Filters, Found, Kind, Piece, Recollection, Role, Target, Understood, What,
};
use mailcore::index::{Order, Searcher};
use mailcore::model::FolderId;
use mailcore::{MessageFlags, Store};
use serde::{Deserialize, Serialize};

use crate::dispatch::{DEFAULT_RESULTS, Sort, opaque};
use crate::dto::{Row, Semantic};
use crate::jsonrpc::Error;

/// Ce que `server.hello` annonce dans `search_features`.
pub const FEATURES: [&str; 5] = ["interpret", "filters", "pages", "places", "excerpts"];

/// La longueur d'une liste : au-delà, le total se compte et la suite ne se lit pas.
pub const LONGEST: usize = 5_000;

/// Combien de messages trouvés par le sens une première page porte.
pub const BY_MEANING: usize = 20;

/// Le curseur désigne une liste que le démon n'a plus : redemander la première page.
pub const EXPIRED: i32 = -32_010;

/// Combien de messages un `search.excerpts` peut nommer.
pub const EXCERPTS: usize = 20;

/// Les paramètres de `search.excerpts`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcerptsParams {
    /// Les messages, [`EXCERPTS`] au plus.
    pub ids: Vec<i64>,
    /// Les mots à montrer : ceux de `interpretation.words`, ou la demande entière quand elle emploie la
    /// grammaire (`"relevé de compte" -banque`).
    pub words: Vec<String>,
}

impl std::fmt::Debug for ExcerptsParams {
    /// Des nombres : ces mots sont ceux de l'utilisateur.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExcerptsParams")
            .field("ids", &self.ids.len())
            .field("words", &self.words.len())
            .finish()
    }
}

/// La réponse de `search.excerpts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excerpts {
    /// Une ligne par message demandé et regardé, dans l'ordre demandé.
    pub excerpts: Vec<Excerpt>,
    /// Ceux que le temps imparti n'a pas laissé regarder. **Ce n'est pas « rien trouvé »** : les
    /// redemander, seuls.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<i64>,
}

/// Où les mots sont, dans un message. Ni texte ni pièce : rien à montrer, sans dire pourquoi.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excerpt {
    /// Le message.
    pub id: i64,
    /// Un passage du corps, sur une ligne : ce que l'écran montre du message, et rien de caché.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// La place des mots dans `text`, en octets UTF-8 : début, et fin exclue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<(usize, usize)>,
    /// Vrai si du texte précède ce passage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub before: bool,
    /// Vrai si du texte suit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after: bool,
    /// Vrai si un mot absent du corps est dans un PDF joint. Son texte, lui, ne sort pas.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_attachment: bool,
}

impl std::fmt::Debug for Excerpt {
    /// Sans le texte : c'est du courrier.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Excerpt")
            .field("id", &self.id)
            .field("text", &self.text.as_ref().map(String::len))
            .finish_non_exhaustive()
    }
}

impl Excerpt {
    /// Ce qu'un message montre des mots cherchés.
    #[must_use]
    pub fn new(id: i64, seen: mailcore::index::excerpt::Seen) -> Self {
        let in_attachment = seen.in_attachment;
        let Some(it) = seen.excerpt else {
            return Self {
                id,
                in_attachment,
                ..Self::default()
            };
        };
        Self {
            id,
            text: Some(it.text),
            marks: it.marks.into_iter().map(|it| (it.start, it.end)).collect(),
            before: it.before,
            after: it.after,
            in_attachment,
        }
    }
}

/// Les paramètres de `search.query`, ceux d'avant compris.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Params {
    /// Le texte tapé.
    #[serde(default)]
    pub query: String,
    /// La longueur d'une page, 500 au plus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// L'ordre. Par date, la liste ne porte que les messages où tout y est.
    #[serde(default)]
    pub sort: Sort,
    /// Comprendre la demande.
    #[serde(default)]
    pub interpret: bool,
    /// Les genres que l'utilisateur a rendus à la lettre : `person`, `period`, `attachment`,
    /// `direction`, `folder`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub as_words: Vec<KindName>,
    /// Ce que l'utilisateur a choisi à la main.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filters: Option<Chosen>,
    /// Le fuseau du client, tel que « Europe/Paris ». Absent ou inconnu : `utc_offset`, puis celui
    /// du démon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// Le décalage du client, en secondes à l'est de Greenwich, quand il n'a pas de nom de fuseau.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc_offset: Option<i32>,
    /// Dire où chaque message est rangé, **sans rien demander d'autre** : la réponse d'avant, dans son
    /// ordre, plus [`FoundRow::places`]. Une demande comprise, filtrée ou poursuivie le dit toujours.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub places: bool,
    /// La page qui suit : [`Recollected::next`] de la précédente, avec les mêmes paramètres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

impl Params {
    /// Vrai si le client demande plus que la recherche d'avant.
    #[must_use]
    pub const fn is_asked(&self) -> bool {
        self.interpret || self.filters.is_some() || self.after.is_some()
    }

    /// La longueur d'une page.
    #[must_use]
    pub fn page(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_RESULTS)
            .min(mailcore::query::MAX_RESULTS)
    }

    /// Ce qui fait la liste : deux demandes qui en diffèrent n'ont pas les mêmes pages.
    #[must_use]
    pub fn same_list(&self, other: &Self) -> bool {
        self.query == other.query
            && self.sort == other.sort
            && self.interpret == other.interpret
            && self.as_words == other.as_words
            && self.filters == other.filters
    }
}

/// Le nom d'un genre, sur le fil.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KindName {
    /// Une personne.
    Person,
    /// Une époque.
    Period,
    /// Une pièce jointe.
    Attachment,
    /// Envoyé ou reçu.
    Direction,
    /// Un dossier.
    Folder,
}

impl KindName {
    const fn kind(self) -> Kind {
        match self {
            Self::Person => Kind::Person,
            Self::Period => Kind::Period,
            Self::Attachment => Kind::Attachment,
            Self::Direction => Kind::Direction,
            Self::Folder => Kind::Folder,
        }
    }

    const fn of(kind: Kind) -> Self {
        match kind {
            Kind::Person => Self::Person,
            Kind::Period => Self::Period,
            Kind::Attachment => Self::Attachment,
            Kind::Direction => Self::Direction,
            Kind::Folder => Self::Folder,
        }
    }
}

/// De quel côté.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoleName {
    /// Elle a écrit.
    From,
    /// On lui a écrit.
    To,
    /// L'un ou l'autre.
    #[default]
    With,
}

impl RoleName {
    const fn role(self) -> Role {
        match self {
            Self::From => Role::From,
            Self::To => Role::To,
            Self::With => Role::With,
        }
    }

    const fn of(role: Role) -> Self {
        match role {
            Role::From => Self::From,
            Role::To => Self::To,
            Role::With => Self::With,
        }
    }
}

/// Le type d'une pièce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PieceName {
    /// N'importe laquelle.
    Any,
    /// Un PDF.
    Pdf,
    /// Une image.
    Image,
    /// Un tableur.
    Sheet,
    /// Un texte bureautique.
    Document,
}

impl PieceName {
    const fn piece(self) -> Piece {
        match self {
            Self::Any => Piece::Any,
            Self::Pdf => Piece::Pdf,
            Self::Image => Piece::Image,
            Self::Sheet => Piece::Sheet,
            Self::Document => Piece::Document,
        }
    }

    const fn of(piece: Piece) -> Self {
        match piece {
            Piece::Any => Self::Any,
            Piece::Pdf => Self::Pdf,
            Piece::Image => Self::Image,
            Piece::Sheet => Self::Sheet,
            Piece::Document => Self::Document,
        }
    }
}

/// Ce que l'utilisateur a choisi à la main. Un champ inconnu est refusé : ignoré, il laisserait
/// croire que la liste est filtrée.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chosen {
    /// Une personne.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<ChosenPerson>,
    /// Le premier jour, `2025-01-01`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Le lendemain du dernier jour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// Une pièce jointe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<PieceName>,
    /// Un dossier de `folders.list`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<i64>,
    /// Faux pour écarter ce qui n'est que dans la corbeille ou les indésirables, compris par défaut.
    #[serde(default = "yes")]
    pub bin: bool,
}

const fn yes() -> bool {
    true
}

/// Rien de choisi : la même chose que tous les champs absents, corbeille comprise.
impl Default for Chosen {
    fn default() -> Self {
        Self {
            person: None,
            since: None,
            until: None,
            attachment: None,
            folder: None,
            bin: yes(),
        }
    }
}

/// Une personne choisie : l'expéditeur d'un message, ou une adresse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChosenPerson {
    /// L'expéditeur de ce message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<i64>,
    /// Cette adresse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// De quel côté.
    #[serde(default)]
    pub role: RoleName,
}

/// La réponse. Un sur-ensemble de [`crate::dto::Results`] : tout ce qui s'y ajoute manque d'un démon
/// plus ancien.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recollected {
    /// Les messages de cette page.
    pub rows: Vec<FoundRow>,
    /// Combien de lignes porte cette page.
    pub count: usize,
    /// Vrai si la liste continue.
    pub truncated: bool,
    /// Faux quand l'index plein texte est absent.
    pub search_available: bool,
    /// L'état de la recherche par le sens pour cette demande.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<Semantic>,
    /// Ce qui a été compris **et appliqué**. Absent : le démon n'a rien compris ni filtré.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpretation: Option<Interpretation>,
    /// Combien de messages répondent, en tout ou en partie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// Faux : « au moins », des messages ne sont pas encore indexés.
    #[serde(default)]
    pub total_exact: bool,
    /// Combien ont tout ce qui est demandé. Ils sont en tête.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complete: Option<u64>,
    /// De quoi demander la suite. Absent à la fin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Sur la première page, ce que le sens a trouvé, qui satisfait ce qui a été compris. Un message
    /// peut être aussi dans `rows`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_meaning: Vec<FoundRow>,
}

/// Une ligne trouvée.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundRow {
    /// La ligne ordinaire. `unread` et `flagged` y viennent des copies du message.
    #[serde(flatten)]
    pub row: Row,
    /// Ce qui y est. Absent d'un démon plus ancien.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matched: Option<Match>,
    /// Où le message est rangé, le dossier le plus parlant d'abord.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub places: Vec<Place>,
}

/// Ce qu'un message a de ce qui est demandé.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Match {
    /// Tout.
    All,
    /// Une partie.
    Some,
    /// Le sens, pas les mots.
    Meaning,
}

/// Un dossier où le message est rangé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// Le numéro du dossier.
    pub folder: i64,
    /// Son chemin.
    pub path: String,
    /// Son rôle, comme dans `folders.list`.
    pub kind: String,
    /// Le nom du compte.
    pub account: String,
    /// Le numéro du compte.
    pub account_id: i64,
}

/// Ce qui a été compris et appliqué.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interpretation {
    /// Les morceaux, dans l'ordre du texte, puis les choix faits à la main.
    pub applied: Vec<Applied>,
    /// Les mots restés des mots.
    pub words: Vec<String>,
}

/// Un morceau appliqué.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    /// Son genre.
    pub kind: KindName,
    /// `query` : compris dans le texte, il classe. `filter` : choisi à la main, il filtre.
    pub source: Source,
    /// Faux si ce peut être un mot ordinaire : les mots à la lettre passent alors devant.
    pub clear: bool,
    /// Le texte pris, préposition comprise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Sa place dans la demande, en octets UTF-8 : début, et fin exclue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<(usize, usize)>,
    /// Le premier jour d'une époque.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Le lendemain du dernier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// De quel côté une personne est cherchée.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RoleName>,
    /// Toutes les personnes de ce nom : à plusieurs, ce sont des homonymes, et toutes sont cherchées.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub people: Vec<Person>,
    /// Combien d'autres encore.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: usize,
    /// La pièce demandée.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub piece: Option<PieceName>,
    /// Faux si l'on sait seulement qu'il y a une pièce, pas qu'elle est de ce type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<bool>,
    /// Vrai pour « envoyé par moi », faux pour « reçu ».
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<bool>,
    /// Les dossiers, par leur chemin.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// D'où vient un morceau.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Du texte.
    Query,
    /// D'un choix.
    Filter,
}

/// Quelqu'un.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    /// Le nom affiché.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// L'adresse.
    pub address: String,
}

/// Une liste calculée une fois, que les pages se partagent.
#[derive(Debug)]
pub struct List {
    /// La demande qui l'a faite.
    params: Params,
    found: Vec<Found>,
    total: u64,
    total_exact: bool,
    complete: u64,
    interpretation: Interpretation,
}

impl List {
    /// Vrai si cette demande lit la même liste.
    #[must_use]
    pub fn answers(&self, params: &Params) -> bool {
        self.params.same_list(params)
    }

    /// Combien de messages elle porte.
    #[must_use]
    pub fn len(&self) -> usize {
        self.found.len()
    }

    /// Vrai si rien ne répond.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.found.is_empty()
    }
}

/// L'horloge du client : son fuseau s'il est connu, son décalage sinon, puis le fuseau d'ici.
///
/// # Errors
///
/// `-32602` si le décalage n'en est pas un.
pub fn clock(zone: Option<&str>, utc_offset: Option<i32>) -> Result<Clock, Error> {
    let named = zone.and_then(|name| jiff::tz::TimeZone::get(name).ok());
    let zone = match (named, utc_offset) {
        (Some(zone), _) => zone,
        (None, Some(seconds)) => jiff::tz::Offset::from_seconds(seconds)
            .map_err(|_| Error::invalid_params("décalage horaire impossible"))?
            .to_time_zone(),
        (None, None) => jiff::tz::TimeZone::system(),
    };
    Ok(clock_at(jiff::Timestamp::now(), zone))
}

/// Le nom du fuseau de cette machine, à envoyer au démon, qui est peut-être ailleurs.
#[must_use]
pub fn zone_here() -> Option<String> {
    jiff::tz::TimeZone::system().iana_name().map(str::to_owned)
}

/// L'horloge arrêtée sur un instant.
fn clock_at(now: jiff::Timestamp, zone: jiff::tz::TimeZone) -> Clock {
    let epoch = jiff::civil::Date::constant(1970, 1, 1);
    let days =
        |date: jiff::civil::Date| i64::from(epoch.until(date).map_or(0, |span| span.get_days()));
    let today = days(now.to_zoned(zone.clone()).date());
    Clock::new(today, move |day| {
        // Le décalage en vigueur quand ce jour commence, l'heure d'été comprise.
        let start = i32::try_from(day)
            .ok()
            .and_then(|day| {
                epoch
                    .checked_add(jiff::Span::new().try_days(day).ok()?)
                    .ok()
            })
            .and_then(|date| date.to_zoned(zone.clone()).ok());
        start.map_or(0, |it| i64::from(it.offset().seconds()))
    })
}

fn day_named(text: &str) -> Result<Day, Error> {
    let date: jiff::civil::Date = text
        .parse()
        .map_err(|_| Error::invalid_params("une date s'écrit 2025-01-31"))?;
    Ok(mailcal::time::days_from_civil(
        i32::from(date.year()),
        u32::from(date.month().unsigned_abs()),
        u32::from(date.day().unsigned_abs()),
    ))
}

fn day_shown(day: Day) -> String {
    let (year, month, date) = civil(day);
    format!("{year:04}-{month:02}-{date:02}")
}

fn filters(chosen: Option<&Chosen>) -> Result<Filters, Error> {
    let Some(chosen) = chosen else {
        return Ok(Filters::default());
    };
    let person = match &chosen.person {
        None => None,
        Some(it) => {
            let target = match (it.message, &it.address) {
                (Some(id), None) => Target::Message(MessageId(id)),
                (None, Some(address)) if !address.trim().is_empty() => {
                    Target::Address(address.trim().to_lowercase())
                }
                _ => {
                    return Err(Error::invalid_params(
                        "une personne est un message ou une adresse, l'un des deux",
                    ));
                }
            };
            Some((target, it.role.role()))
        }
    };
    Ok(Filters {
        person,
        since: chosen.since.as_deref().map(day_named).transpose()?,
        until: chosen.until.as_deref().map(day_named).transpose()?,
        attachment: chosen.attachment.map(PieceName::piece),
        folder: chosen.folder.map(FolderId),
        without_bin: !chosen.bin,
    })
}

/// Calcule une liste. Rend aussi la recherche, pour que le sens s'y plie ([`by_meaning`]).
///
/// # Errors
///
/// `-32602` si la demande ou un filtre est mal formé.
pub fn list(
    searcher: &Searcher,
    store: &Store,
    clock: &Clock,
    params: &Params,
) -> Result<(List, Recollection), Error> {
    let filters = filters(params.filters.as_ref())?;
    // Des filtres sans interprétation : tout le texte est à la lettre.
    let as_words: Vec<Kind> = if params.interpret {
        params.as_words.iter().map(|it| it.kind()).collect()
    } else {
        vec![
            Kind::Person,
            Kind::Period,
            Kind::Attachment,
            Kind::Direction,
            Kind::Folder,
        ]
    };
    let ask = Ask {
        query: &params.query,
        as_words: &as_words,
        filters: &filters,
        order: match params.sort {
            Sort::Relevance => Order::Relevance,
            Sort::Date => Order::Date,
        },
        limit: LONGEST,
    };
    let mut found = match searcher.recollect(store, clock, &ask) {
        Ok(found) => found,
        Err(mailcore::Error::Query(source)) => return Err(Error::invalid_params(source)),
        Err(source) => return Err(opaque(source)),
    };
    let list = List {
        params: params.clone(),
        found: std::mem::take(&mut found.found),
        total: found.total,
        total_exact: store.unindexed_total().map_err(opaque)? == 0,
        complete: found.complete,
        interpretation: interpretation(&params.query, &found),
    };
    Ok((list, found))
}

fn interpretation(query: &str, found: &Recollection) -> Interpretation {
    let taken = |span: &std::ops::Range<usize>| query.get(span.clone()).unwrap_or_default();
    let mut applied: Vec<Applied> = found
        .understood
        .iter()
        .map(|it: &Understood| Applied {
            clear: it.clear,
            text: it.span.as_ref().map(|span| taken(span).to_owned()),
            span: it.span.as_ref().map(|span| (span.start, span.end)),
            ..described(&it.what, Source::Query)
        })
        .collect();
    applied.extend(
        found
            .filtered
            .iter()
            .map(|what| described(what, Source::Filter)),
    );
    Interpretation {
        applied,
        words: found
            .words
            .iter()
            .map(|span| taken(span).to_owned())
            .collect(),
    }
}

fn described(what: &What, source: Source) -> Applied {
    let mut out = Applied {
        kind: KindName::of(what.kind()),
        source,
        clear: true,
        text: None,
        span: None,
        since: None,
        until: None,
        role: None,
        people: Vec::new(),
        more: 0,
        piece: None,
        exact: None,
        sent: None,
        folders: Vec::new(),
    };
    match what {
        What::Person {
            role, people, more, ..
        } => {
            out.role = Some(RoleName::of(*role));
            out.more = *more;
            out.people = people
                .iter()
                .map(|it| Person {
                    name: it.name.clone(),
                    address: it.address.clone(),
                })
                .collect();
        }
        What::Period(period) => {
            out.since = period.since.map(day_shown);
            out.until = period.until.map(day_shown);
        }
        What::Attachment(piece) => {
            out.piece = Some(PieceName::of(*piece));
            out.exact = Some(piece.is_exact());
        }
        What::Direction(sent) => out.sent = Some(*sent),
        What::Folder(folders) => {
            out.folders = folders.iter().map(|(_, path)| path.clone()).collect();
        }
    }
    out
}

/// Une page de la liste, à partir de `from`. `cursor` nomme la suite d'après sa place.
///
/// # Errors
///
/// `-32603` si le store ne se lit pas.
pub fn page(
    store: &Store,
    list: &List,
    from: usize,
    cursor: impl FnOnce(usize) -> String,
) -> Result<Recollected, Error> {
    let size = list.params.page();
    let rest = list.found.get(from..).unwrap_or_default();
    let mut rows = Vec::with_capacity(size.min(rest.len()));
    for it in rest.iter().take(size) {
        let matched = if it.all { Match::All } else { Match::Some };
        // Effacé du store, pas encore de l'index : la page en a une ligne de moins.
        rows.extend(row(store, it.id, matched)?);
    }
    let to = from.saturating_add(size);
    let more = size > 0 && to < list.found.len();
    Ok(Recollected {
        count: rows.len(),
        rows,
        truncated: more,
        search_available: true,
        semantic: None,
        interpretation: Some(list.interpretation.clone()),
        total: Some(list.total),
        total_exact: list.total_exact,
        complete: Some(list.complete),
        next: more.then(|| cursor(to)),
        by_meaning: Vec::new(),
    })
}

fn row(store: &Store, id: MessageId, matched: Match) -> Result<Option<FoundRow>, Error> {
    let Some(item) = store.message(id).map_err(opaque)? else {
        return Ok(None);
    };
    let places = store.places(id).map_err(opaque)?;
    let mut row = Row::new(&item, None);
    let marked = |flag| places.iter().any(|it| it.flags.contains(flag));
    row.unread = !marked(MessageFlags::SEEN);
    row.flagged = marked(MessageFlags::FLAGGED);
    row.folder = places.first().map(|it| it.folder.id.0);
    Ok(Some(FoundRow {
        row,
        matched: Some(matched),
        places: shown(places),
    }))
}

/// Où un message est rangé, le dossier le plus parlant d'abord. Vide s'il n'est nulle part.
///
/// # Errors
///
/// `-32603` si le store ne se lit pas.
pub fn places(store: &Store, id: i64) -> Result<Vec<Place>, Error> {
    store.places(MessageId(id)).map(shown).map_err(opaque)
}

fn shown(places: Vec<mailcore::store::souvenir::Place>) -> Vec<Place> {
    places
        .into_iter()
        .map(|it| Place {
            folder: it.folder.id.0,
            path: it.folder.path,
            kind: it.folder.kind.as_str().to_owned(),
            account: it.account,
            account_id: it.folder.account.0,
        })
        .collect()
}

/// Ce que le modèle doit lire : les mots, sans l'époque ni la pièce, qu'il ne sait pas vérifier.
/// `None` si le sens n'a rien à dire de cette demande.
#[must_use]
pub fn meaning_of(params: &Params, list: &List) -> Option<String> {
    let words = list.interpretation.words.join(" ");
    (params.sort == Sort::Relevance
        && !words.is_empty()
        && !mailcore::index::uses_operators(&params.query))
    .then_some(words)
}

/// Les messages proches par le sens, sans ceux qui ne satisfont pas ce qui a été compris et choisi.
///
/// # Errors
///
/// `-32603` si l'index ou le store ne se lit pas.
pub fn by_meaning(
    searcher: &Searcher,
    store: &Store,
    found: &Recollection,
    near: &[MessageId],
) -> Result<Vec<FoundRow>, Error> {
    let mut rows = Vec::new();
    for id in searcher.among(found, near).map_err(opaque)? {
        if rows.len() == BY_MEANING {
            break;
        }
        rows.extend(row(store, id, Match::Meaning)?);
    }
    Ok(rows)
}

impl Applied {
    /// Une phrase pour dire ce qui a été compris : « de Paul Durand, Paul Lemoine ».
    #[must_use]
    pub fn sentence(&self) -> String {
        let bound = |date: &Option<String>| date.clone().unwrap_or_default();
        match self.kind {
            KindName::Person => {
                let side = match self.role {
                    Some(RoleName::From) => "de",
                    Some(RoleName::To) => "à",
                    _ => "avec",
                };
                let mut names: Vec<&str> = self
                    .people
                    .iter()
                    .take(5)
                    .map(|it| it.name.as_deref().unwrap_or(&it.address))
                    .collect();
                names.dedup();
                let others = self.people.len().saturating_sub(5) + self.more;
                let more = match others {
                    0 => String::new(),
                    n => format!(" et {n} autres"),
                };
                format!("{side} {}{more}", names.join(" ou "))
            }
            KindName::Period => match (&self.since, &self.until) {
                (Some(_), None) => format!("depuis le {}", bound(&self.since)),
                (None, _) => format!("avant le {}", bound(&self.until)),
                _ => format!("du {} au {} exclu", bound(&self.since), bound(&self.until)),
            },
            KindName::Attachment => match self.piece {
                Some(PieceName::Pdf) => "avec un PDF".to_owned(),
                Some(PieceName::Any) | None => "avec une pièce jointe".to_owned(),
                Some(_) => "avec une pièce jointe, de type non vérifié".to_owned(),
            },
            KindName::Direction if self.sent == Some(true) => "envoyé".to_owned(),
            KindName::Direction => "reçu".to_owned(),
            KindName::Folder => format!("dans {}", self.folders.join(" ou ")),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// La forme d'avant se lit, et ne demande rien de neuf ; un client d'avant lit la forme neuve.
    #[test]
    fn the_old_shapes_still_read() {
        let old: Params = serde_json::from_value(json!({"query": "facture", "limit": 5})).unwrap();
        assert!(!old.is_asked());
        let nothing: Chosen = serde_json::from_value(json!({})).unwrap();
        assert_eq!(nothing, Chosen::default());
        let answer = json!({"rows": [{"id": 1, "date": 2, "from": "a@b.invalid", "from_name": null,
            "subject": "S", "has_attachments": false, "unread": true, "flagged": false}],
            "count": 1, "truncated": false, "search_available": true});
        let read: Recollected = serde_json::from_value(answer).unwrap();
        assert!(read.interpretation.is_none() && read.total.is_none() && read.next.is_none());
        assert!(read.rows[0].matched.is_none());

        let new = Recollected {
            total: Some(1),
            interpretation: Some(Interpretation::default()),
            ..read
        };
        let seen: crate::dto::Results =
            serde_json::from_value(serde_json::to_value(new).unwrap()).unwrap();
        assert_eq!(seen.rows[0].id, 1);
    }

    /// Un filtre mal écrit est refusé : ignoré, la liste mentirait.
    #[test]
    fn a_filter_that_would_be_ignored_is_refused() {
        for bad in [
            json!({"query": "a", "filters": {"annee": 2024}}),
            json!({"query": "a", "filters": {"attachment": "zip"}}),
            json!({"query": "a", "as_words": ["mois"]}),
        ] {
            assert!(
                serde_json::from_value::<Params>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        let chosen = |value| serde_json::from_value::<Chosen>(value).unwrap();
        for bad in [
            json!({"since": "l'an dernier"}),
            json!({"person": {}}),
            json!({"person": {"message": 1, "address": "a@b.invalid"}}),
        ] {
            assert!(filters(Some(&chosen(bad.clone()))).is_err(), "{bad}");
        }
        let kept = filters(Some(&chosen(json!({"since": "2024-02-29"})))).unwrap();
        assert_eq!(day_shown(kept.since.unwrap()), "2024-02-29");
        assert!(!kept.without_bin, "la corbeille est comprise par défaut");
    }

    /// Le jour change avec le fuseau, et le décalage avec la saison.
    #[test]
    fn the_day_is_the_one_of_the_client() {
        let now: jiff::Timestamp = "2026-12-29T23:30:00Z".parse().unwrap();
        let at = |zone: &str| {
            let clock = clock_at(now, jiff::tz::TimeZone::get(zone).unwrap());
            (day_shown(clock.today()), clock.start(0))
        };
        assert_eq!(at("UTC"), ("2026-12-29".to_owned(), 0));
        assert_eq!(at("Europe/Paris"), ("2026-12-30".to_owned(), -3_600));
        let paris = clock_at(now, jiff::tz::TimeZone::get("Europe/Paris").unwrap());
        let june = day_named("2026-06-01").unwrap();
        assert_eq!(paris.start(june), june * 86_400 - 7_200);
        assert!(clock(None, Some(i32::MAX)).is_err());
        assert!(clock(Some("Nulle/Part"), Some(3_600)).is_ok());
    }
}
