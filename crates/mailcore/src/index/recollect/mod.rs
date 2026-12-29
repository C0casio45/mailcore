//! Retrouver un ancien message avec ce dont on se souvient : une personne, une époque, une pièce
//! jointe, quelques mots. La conception, et la règle qui la juge, sont dans
//! `docs/design-recherche-souvenir.md`.
//!
//! ## Une interprétation ajoute, elle n'enlève pas
//!
//! Chaque morceau compris garde ses deux lectures, son sens et ses mots. Les messages où tout y est
//! viennent d'abord, d'une lecture et de l'autre **en alternance** : la place d'un message est au
//! plus le double de celle qu'il avait dans l'une des deux, quoi qu'on ait mal compris de l'autre.
//! Le reste de ce que les mots seuls trouvent suit. Ne filtre que ce que l'utilisateur a choisi à la
//! main ([`Filters`]).
//!
//! Une requête à opérateurs n'est jamais interprétée ([`uses_operators`]).

mod among;
pub mod period;
mod reading;

use std::collections::HashSet;
use std::ops::{Bound, Range};

use tantivy::Term;
use tantivy::collector::{Count, TopDocs};
use tantivy::fastfield::Column;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, EmptyQuery, Occur,
    PhraseQuery, Query, RangeQuery, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption};

use self::among::Among;
use self::period::{Clock, Day, Period};
pub use self::reading::{Kind, Piece, Role, Someone, Understood, What};
use super::plan::{self, Analyzers, Word, uses_operators};
use super::searcher::{Order, Searcher, refuse_costly, without_elisions};
use super::tolerant::tokens;
use crate::error::Result;
use crate::model::{FolderId, FolderKind, MessageId};
use crate::store::Store;

/// Le poids d'un morceau satisfait, dans l'ordre des messages où il en manque. Très au-dessus de ce
/// que valent les mots ([`FINE`]) : un morceau de plus passe toujours devant.
const WHOLE: f32 = 1_000.0;
/// Celui d'une date juste à côté.
const NEAR: f32 = 600.0;
/// Ce que vaut la pertinence des mots à nombre de morceaux égal.
const FINE: f32 = 0.02;

/// Quelqu'un, désigné à la main.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// L'expéditeur de ce message.
    Message(MessageId),
    /// Cette adresse.
    Address(String),
}

/// Ce que l'utilisateur a choisi **à la main**. Cela filtre, là où une demande comprise classe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    /// Une personne, et de quel côté.
    pub person: Option<(Target, Role)>,
    /// À partir de ce jour.
    pub since: Option<Day>,
    /// Avant ce jour.
    pub until: Option<Day>,
    /// Avec une pièce jointe.
    pub attachment: Option<Piece>,
    /// Dans ce dossier.
    pub folder: Option<FolderId>,
    /// Écarter ce qui n'est que dans la corbeille ou les indésirables.
    pub without_bin: bool,
}

impl Filters {
    fn period(&self) -> Option<Period> {
        (self.since.is_some() || self.until.is_some()).then_some(Period {
            since: self.since,
            until: self.until,
        })
    }

    /// Les genres choisis à la main : ils ne sont plus cherchés dans le texte.
    fn kinds(&self) -> Vec<Kind> {
        [
            (self.person.is_some(), Kind::Person),
            (self.period().is_some(), Kind::Period),
            (self.attachment.is_some(), Kind::Attachment),
            (self.folder.is_some(), Kind::Folder),
        ]
        .into_iter()
        .filter_map(|(chosen, kind)| chosen.then_some(kind))
        .collect()
    }
}

/// Une demande.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    /// Le texte tapé.
    pub query: &'a str,
    /// Les genres que l'utilisateur a rendus à la lettre.
    pub as_words: &'a [Kind],
    /// Ses choix.
    pub filters: &'a Filters,
    /// L'ordre voulu.
    pub order: Order,
    /// La longueur de la liste, au plus.
    pub limit: usize,
}

/// Un message trouvé.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// Le message.
    pub id: MessageId,
    /// Vrai si tout y est, d'une lecture ou de l'autre.
    pub all: bool,
}

/// La réponse : une liste, et ce qui a été compris pour la faire.
pub struct Recollection {
    /// Les messages, dans l'ordre. Ceux où tout y est d'abord.
    pub found: Vec<Found>,
    /// Combien de messages répondent, liste coupée ou non.
    pub total: u64,
    /// Combien, parmi eux, ont tout.
    pub complete: u64,
    /// Ce qui a été compris du texte, dans l'ordre du texte.
    pub understood: Vec<Understood>,
    /// Ce qui a été filtré.
    pub filtered: Vec<What>,
    /// Les mots restés des mots : leur place dans le texte.
    pub words: Vec<Range<usize>>,
    /// Ce qu'un message doit satisfaire hors des mots. `None` : rien.
    bound: Option<Box<dyn Query>>,
}

impl std::fmt::Debug for Recollection {
    /// Des nombres : une demande dit ce qu'on a reçu.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recollection")
            .field("found", &self.found.len())
            .field("total", &self.total)
            .field("complete", &self.complete)
            .field("understood", &self.understood.len())
            .finish_non_exhaustive()
    }
}

/// Les deux lectures d'un morceau.
struct Part {
    meant: Box<dyn Query>,
    literal: Option<Box<dyn Query>>,
    /// Une date juste à côté.
    near: Option<Box<dyn Query>>,
    /// Ce qui départage les messages qui satisfont `meant`.
    hint: Option<Box<dyn Query>>,
    is_person: bool,
}

impl Part {
    fn either(&self) -> Box<dyn Query> {
        match &self.literal {
            Some(literal) => any([self.meant.box_clone(), literal.box_clone()]),
            None => self.meant.box_clone(),
        }
    }
}

impl Searcher {
    /// Comprend une demande, et rend les messages qui y répondent.
    ///
    /// Le store sert au carnet, aux dossiers, aux pièces et au sens : le démon passe une connexion à
    /// part, jamais la boîte.
    ///
    /// # Errors
    ///
    /// Celles de [`Searcher::search_by`].
    pub fn recollect(&self, store: &Store, clock: &Clock, ask: &Ask<'_>) -> Result<Recollection> {
        refuse_costly(ask.query)?;
        let mut analyzers = self.analyzers().clone();
        let mut maker = Maker {
            searcher: self,
            store,
            clock,
            analyzers: &mut analyzers,
        };
        let filtered = maker.chosen(ask.filters)?;
        let filter = maker.filter(ask.filters, &filtered)?;
        let mut out = Recollection {
            found: Vec::new(),
            total: 0,
            complete: 0,
            understood: Vec::new(),
            filtered,
            words: Vec::new(),
            bound: filter.as_ref().map(|it| it.box_clone()),
        };
        let kept = |query: Box<dyn Query>| within(filter.as_deref(), query);

        if ask.query.trim().is_empty() {
            // Une demande vide ne rend rien, pas tout. Un filtre seul rend ce qu'il garde.
            if out.filtered.is_empty() {
                return Ok(out);
            }
            let all = kept(Box::new(AllQuery));
            let ids = self.newest(all.as_ref(), ask.limit)?;
            out.found = flagged(ids, usize::MAX);
            out.total = self.count(all.as_ref())?;
            out.complete = out.total;
            return Ok(out);
        }

        let plain = without_elisions(ask.query);
        if uses_operators(&plain) || plain.matches('\'').count() >= 2 {
            let asked = kept(self.grammar(Some(store), &plain)?);
            if ask.limit > 0 {
                let hits = self.collect(asked.as_ref(), ask.limit, ask.order)?;
                out.found = flagged(hits.into_iter().map(|hit| hit.id).collect(), usize::MAX);
            }
            out.total = self.count(asked.as_ref())?;
            out.complete = out.total;
            return Ok(out);
        }

        let fields = self.fields();
        let Some(letter) = plan::plan(
            ask.query,
            &fields,
            fields.tolerant.as_ref(),
            maker.analyzers,
        ) else {
            return Ok(out);
        };
        let mut skip = ask.filters.kinds();
        skip.extend_from_slice(ask.as_words);
        let known = if skip.contains(&Kind::Person) {
            Vec::new()
        } else {
            store.known()?
        };
        let folders = if skip.contains(&Kind::Folder) {
            Vec::new()
        } else {
            store.folders()?
        };
        let read = reading::read(ask.query, maker.analyzers, clock, &skip, &known, &folders);
        let words: Vec<Word> = read.words.iter().map(|(word, _)| word.clone()).collect();
        out.words = read.words.into_iter().map(|(_, span)| span).collect();
        out.understood = read.understood;

        let (exact, all) = (kept(letter.exact), kept(letter.all));
        let loose = match letter.broad {
            Some(broad) => kept(broad),
            None => all.box_clone(),
        };
        if out.understood.is_empty() {
            // Rien à comprendre : la recherche d'aujourd'hui, étage par étage.
            out.complete = self.count(all.as_ref())?;
            if ask.order == Order::Date {
                out.total = out.complete;
                out.found = flagged(self.newest(all.as_ref(), ask.limit)?, usize::MAX);
                return Ok(out);
            }
            out.total = self.count(loose.as_ref())?;
            let stages = [exact.as_ref(), all.as_ref(), loose.as_ref()];
            let complete = usize::try_from(out.complete).unwrap_or(usize::MAX);
            out.found = flagged(self.stages(&stages, ask.limit)?, complete);
            return Ok(out);
        }

        let parts: Vec<Part> = out
            .understood
            .iter()
            .map(|it| maker.part(it))
            .collect::<Result<_>>()?;
        let forms: Vec<Box<dyn Query>> = words.iter().map(|it| maker.any_form(it)).collect();

        let mut bound: Vec<Box<dyn Query>> = parts.iter().map(Part::either).collect();
        out.bound = Some(kept(every(&bound)));
        bound.extend(forms.iter().map(|it| it.box_clone()));
        // Tout y est, chaque morceau d'une lecture ou de l'autre.
        let whole = kept(every(&bound));
        out.complete = self.count(whole.as_ref())?;
        if ask.order == Order::Date {
            out.total = out.complete;
            out.found = flagged(self.newest(whole.as_ref(), ask.limit)?, usize::MAX);
            return Ok(out);
        }

        let meant = self.as_meant(&parts, &words, &forms, &kept, ask.limit)?;
        let typed = self.stages(&[exact.as_ref(), all.as_ref()], ask.limit)?;
        let clear = out.understood.iter().all(|it| it.clear);
        let (first, second) = if clear {
            (meant, typed)
        } else {
            (typed, meant)
        };
        let mut found = flagged(alternate(&first, &second), usize::MAX);

        // Et le reste : ce que les mots seuls trouvent, ou qui vient de la personne nommée.
        let mut reach = vec![loose, whole.box_clone()];
        reach.extend(
            parts
                .iter()
                .filter(|it| it.is_person)
                .map(|it| kept(it.meant.box_clone())),
        );
        let rest = kept(partial(any(reach), &parts, &forms));
        out.total = self.count(rest.as_ref())?;
        let mut seen: HashSet<MessageId> = found.iter().map(|it| it.id).collect();
        let pieces = u16::try_from(parts.len() + forms.len()).unwrap_or(u16::MAX);
        // Un morceau de moins vaut au moins `WHOLE - NEAR` de moins ; les mots n'y changent rien.
        let every = f32::from(pieces) * WHOLE - 1.0;
        for (score, id) in self.scored(rest.as_ref(), ask.limit)? {
            if seen.insert(id) {
                found.push(Found {
                    id,
                    all: score >= every,
                });
            }
        }
        found.truncate(ask.limit);
        out.found = found;
        tracing::debug!(
            morceaux = out.understood.len(),
            mots = words.len(),
            complets = out.complete,
            total = out.total,
            "demande comprise"
        );
        Ok(out)
    }

    /// Ceux de `ids` qui satisfont ce qui a été compris et filtré, dans le même ordre. Pour la
    /// recherche par le sens, qui ne regarde ni la date ni la personne.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Tantivy`].
    pub fn among(&self, found: &Recollection, ids: &[MessageId]) -> Result<Vec<MessageId>> {
        let Some(bound) = &found.bound else {
            return Ok(ids.to_vec());
        };
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let query = within(Some(bound.as_ref()), self.these(ids));
        let kept: HashSet<MessageId> = self
            .scored(query.as_ref(), ids.len())?
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        Ok(ids.iter().copied().filter(|id| kept.contains(id)).collect())
    }

    /// Les messages où chaque morceau est satisfait dans son sens, et chaque mot présent.
    fn as_meant(
        &self,
        parts: &[Part],
        words: &[Word],
        forms: &[Box<dyn Query>],
        kept: &dyn Fn(Box<dyn Query>) -> Box<dyn Query>,
        limit: usize,
    ) -> Result<Vec<MessageId>> {
        let meant: Vec<Box<dyn Query>> = parts.iter().map(|it| it.meant.box_clone()).collect();
        let hints: Vec<Box<dyn Query>> = parts
            .iter()
            .filter_map(|it| it.hint.as_ref())
            .map(|it| it.box_clone())
            .collect();
        if words.is_empty() && hints.is_empty() {
            return self.newest(kept(every(&meant)).as_ref(), limit);
        }
        let stage = |words: Vec<Box<dyn Query>>| {
            let mut clauses: Vec<(Occur, Box<dyn Query>)> =
                vec![(Occur::Must, silent(every(&meant)))];
            clauses.extend(words.into_iter().map(|it| (Occur::Must, it)));
            clauses.extend(hints.iter().map(|it| (Occur::Should, it.box_clone())));
            kept(Box::new(BooleanQuery::new(clauses)))
        };
        let exact = stage(
            words
                .iter()
                .map(|it| plan::literally(it, &self.fields()))
                .collect(),
        );
        let all = stage(forms.iter().map(|it| it.box_clone()).collect());
        self.stages(&[exact.as_ref(), all.as_ref()], limit)
    }

    /// Des étages, l'un derrière l'autre, sans répétition.
    fn stages(&self, stages: &[&dyn Query], limit: usize) -> Result<Vec<MessageId>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for stage in stages {
            if out.len() >= limit {
                break;
            }
            for (_, id) in self.scored(*stage, limit)? {
                if out.len() < limit && seen.insert(id) {
                    out.push(id);
                }
            }
        }
        Ok(out)
    }

    /// Du mieux noté au moins bien. À note égale, le plus récent puis le numéro : jamais le segment
    /// où le document est tombé.
    fn scored(&self, query: &dyn Query, limit: usize) -> Result<Vec<(f32, MessageId)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let searcher = self.reader().searcher();
        let top = searcher.search(query, &TopDocs::with_limit(limit).order_by_score())?;
        let (ids, dates) = (columns(&searcher, "id")?, columns(&searcher, "date")?);
        let mut out = Vec::with_capacity(top.len());
        for (score, doc) in top {
            let segment = doc.segment_ord as usize;
            let date = dates[segment].first(doc.doc_id).unwrap_or(0);
            if let Some(id) = ids[segment].first(doc.doc_id) {
                out.push((score, date, MessageId(id)));
            }
        }
        out.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(b.2.0.cmp(&a.2.0))
        });
        Ok(out.into_iter().map(|(score, _, id)| (score, id)).collect())
    }

    /// Du plus récent au plus ancien ; sans date, à la fin.
    fn newest(&self, query: &dyn Query, limit: usize) -> Result<Vec<MessageId>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let searcher = self.reader().searcher();
        let top =
            TopDocs::with_limit(limit).order_by_fast_field::<i64>("date", tantivy::Order::Desc);
        let ids = columns(&searcher, "id")?;
        let mut out = Vec::new();
        for (date, doc) in searcher.search(query, &top)? {
            if let Some(id) = ids[doc.segment_ord as usize].first(doc.doc_id) {
                out.push((date, MessageId(id)));
            }
        }
        out.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.0.cmp(&a.1.0)));
        Ok(out.into_iter().map(|(_, id)| id).collect())
    }

    fn count(&self, query: &dyn Query) -> Result<u64> {
        Ok(self.reader().searcher().search(query, &Count)? as u64)
    }

    /// Ces messages-là.
    fn these(&self, ids: &[MessageId]) -> Box<dyn Query> {
        if ids.is_empty() {
            return Box::new(EmptyQuery);
        }
        Box::new(Among::new(ids))
    }
}

/// Cette colonne, segment par segment. Ouverte une fois par passage et non par message : sur cinq mille
/// lignes, l'ouvrir coûtait plus que chercher.
fn columns(searcher: &tantivy::Searcher, name: &str) -> Result<Vec<Column<i64>>> {
    Ok(searcher
        .segment_readers()
        .iter()
        .map(|it| it.fast_fields().i64(name))
        .collect::<tantivy::Result<_>>()?)
}

/// De quoi traduire un morceau en requête.
struct Maker<'a> {
    searcher: &'a Searcher,
    store: &'a Store,
    clock: &'a Clock,
    analyzers: &'a mut Analyzers,
}

impl Maker<'_> {
    fn any_form(&mut self, word: &Word) -> Box<dyn Query> {
        let fields = self.searcher.fields();
        plan::any_form(word, &fields, fields.tolerant.as_ref(), self.analyzers)
    }

    fn part(&mut self, it: &Understood) -> Result<Part> {
        let literal: Vec<Box<dyn Query>> =
            it.literal.iter().map(|word| self.any_form(word)).collect();
        let near = match &it.what {
            What::Period(period) => Some(self.period(period.widened())),
            _ => None,
        };
        let hint = match &it.what {
            // Le type d'une photo n'est pas rangé : celles qui en parlent d'abord, et les messages
            // dont toute pièce connue est un PDF derrière.
            What::Attachment(piece) if !piece.is_exact() => {
                let pdf = self.store.with_attachment(true)?;
                let other = without(self.searcher.these(&pdf));
                let mut clauses: Vec<(Occur, Box<dyn Query>)> =
                    vec![(Occur::Should, Box::new(ConstScoreQuery::new(other, 10.0)))];
                clauses.extend(literal.iter().map(|it| (Occur::Should, it.box_clone())));
                Some(Box::new(BooleanQuery::new(clauses)) as Box<dyn Query>)
            }
            _ => None,
        };
        Ok(Part {
            meant: self.meant(&it.what)?,
            literal: (!literal.is_empty()).then(|| every(&literal)),
            near,
            hint,
            is_person: it.what.kind() == Kind::Person,
        })
    }

    fn meant(&mut self, what: &What) -> Result<Box<dyn Query>> {
        Ok(match what {
            What::Person {
                role, name, people, ..
            } => {
                let name = tokens(&mut self.analyzers.folded, name);
                let mut either = Vec::new();
                for field in self.sides(*role) {
                    either.push(self.named(field, &name));
                    for one in people {
                        either.extend(self.address(field, &one.address));
                    }
                }
                any(either)
            }
            What::Period(period) => self.period(*period),
            What::Attachment(piece) => {
                let ids = self.store.with_attachment(*piece == Piece::Pdf)?;
                self.searcher.these(&ids)
            }
            What::Direction(sent) => {
                let mine = self.searcher.these(&self.store.sent_by_me()?);
                if *sent { mine } else { without(mine) }
            }
            What::Folder(folders) => {
                let ids: Vec<FolderId> = folders.iter().map(|(id, _)| *id).collect();
                self.searcher.these(&self.store.kept_in(&ids, false)?)
            }
        })
    }

    /// Les champs exacts d'un côté.
    fn sides(&self, role: Role) -> Vec<Field> {
        let fields = self.searcher.fields();
        match role {
            Role::From => vec![fields.from],
            Role::To => vec![fields.to],
            Role::With => vec![fields.from, fields.to],
        }
    }

    /// Tous les mots du nom, sans accents si l'index en a la forme.
    fn named(&self, field: Field, name: &[String]) -> Box<dyn Query> {
        let fields = self.searcher.fields();
        let field = match fields.tolerant {
            Some(tolerant) if field == fields.from => tolerant.from,
            Some(tolerant) => tolerant.to,
            None => field,
        };
        let parts: Vec<Box<dyn Query>> = name.iter().map(|part| word(field, part)).collect();
        every(&parts)
    }

    /// Une adresse : ses morceaux, à la suite.
    fn address(&mut self, field: Field, address: &str) -> Option<Box<dyn Query>> {
        let parts = tokens(&mut self.analyzers.exact, address);
        match parts.as_slice() {
            [] => None,
            [one] => Some(word(field, one)),
            many => Some(Box::new(PhraseQuery::new(
                many.iter()
                    .map(|part| Term::from_field_text(field, part))
                    .collect(),
            ))),
        }
    }

    /// Un message sans date n'est dans aucune période : sa date vaut zéro.
    fn period(&self, period: Period) -> Box<dyn Query> {
        let field = self.searcher.fields().date;
        let at = |day: Day| Term::from_field_i64(field, self.clock.start(day).max(1));
        let since = period.since.map_or_else(
            || Bound::Included(Term::from_field_i64(field, 1)),
            |day| Bound::Included(at(day)),
        );
        let until = period
            .until
            .map_or(Bound::Unbounded, |day| Bound::Excluded(at(day)));
        Box::new(RangeQuery::new(since, until))
    }

    /// Les choix faits à la main, dits comme ce qui est compris.
    fn chosen(&self, filters: &Filters) -> Result<Vec<What>> {
        let mut out = Vec::new();
        if let Some((target, role)) = &filters.person {
            let known = match target {
                Target::Message(id) => self.store.sender(*id)?,
                Target::Address(address) => Some((address.clone(), None)),
            };
            let (address, name) = known.unwrap_or_default();
            out.push(What::Person {
                role: *role,
                name: name.clone().unwrap_or_else(|| address.clone()),
                people: (!address.is_empty())
                    .then_some(Someone { name, address })
                    .into_iter()
                    .collect(),
                more: 0,
            });
        }
        out.extend(filters.period().map(What::Period));
        out.extend(filters.attachment.map(What::Attachment));
        if let Some(wanted) = filters.folder {
            let folders = self.store.folders()?;
            let named = folders.into_iter().find(|it| it.id == wanted);
            out.push(What::Folder(
                named.map(|it| (it.id, it.path)).into_iter().collect(),
            ));
        }
        Ok(out)
    }

    fn filter(&mut self, filters: &Filters, chosen: &[What]) -> Result<Option<Box<dyn Query>>> {
        let mut must = Vec::new();
        for what in chosen {
            must.push(match what {
                // Une adresse choisie n'est pas un nom : celle-là, et aucune qui finit pareil.
                What::Person { role, people, .. } => {
                    let mut either = Vec::new();
                    for one in people {
                        if *role != Role::To {
                            let ids = self.store.written_by(std::slice::from_ref(&one.address))?;
                            either.push(self.searcher.these(&ids));
                        }
                        if *role != Role::From {
                            either.extend(self.address(self.searcher.fields().to, &one.address));
                        }
                    }
                    any(either)
                }
                other => self.meant(other)?,
            });
        }
        if filters.without_bin {
            let bins: Vec<FolderId> = self
                .store
                .folders()?
                .into_iter()
                .filter(|it| matches!(it.kind, FolderKind::Trash | FolderKind::Junk))
                .map(|it| it.id)
                .collect();
            must.push(without(
                self.searcher.these(&self.store.kept_in(&bins, true)?),
            ));
        }
        Ok((!must.is_empty()).then(|| every(&must)))
    }
}

fn word(field: Field, text: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, text),
        IndexRecordOption::Basic,
    ))
}

/// L'un ou l'autre.
fn any(queries: impl IntoIterator<Item = Box<dyn Query>>) -> Box<dyn Query> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = queries
        .into_iter()
        .map(|query| (Occur::Should, query))
        .collect();
    match clauses.len() {
        0 => Box::new(EmptyQuery),
        1 => clauses.remove(0).1,
        _ => Box::new(BooleanQuery::new(clauses)),
    }
}

/// Tous. Aucun : rien ne répond.
fn every(queries: &[Box<dyn Query>]) -> Box<dyn Query> {
    match queries {
        [] => Box::new(EmptyQuery),
        [one] => one.box_clone(),
        many => Box::new(BooleanQuery::new(
            many.iter()
                .map(|it| (Occur::Must, it.box_clone()))
                .collect(),
        )),
    }
}

/// Tout sauf cela.
fn without(query: Box<dyn Query>) -> Box<dyn Query> {
    Box::new(BooleanQuery::new(vec![
        (Occur::Must, Box::new(AllQuery) as Box<dyn Query>),
        (Occur::MustNot, query),
    ]))
}

/// Une condition qui ne compte pas dans la note.
fn silent(query: Box<dyn Query>) -> Box<dyn Query> {
    Box::new(ConstScoreQuery::new(query, 0.0))
}

fn within(filter: Option<&dyn Query>, query: Box<dyn Query>) -> Box<dyn Query> {
    match filter {
        None => query,
        Some(filter) => Box::new(BooleanQuery::new(vec![
            (Occur::Must, silent(filter.box_clone())),
            (Occur::Must, query),
        ])),
    }
}

/// Ce que `reach` atteint, rangé par nombre de morceaux satisfaits, puis par pertinence.
fn partial(reach: Box<dyn Query>, parts: &[Part], forms: &[Box<dyn Query>]) -> Box<dyn Query> {
    let worth = |query: Box<dyn Query>, score: f32| -> Box<dyn Query> {
        Box::new(ConstScoreQuery::new(query, score))
    };
    let fine = |query: &dyn Query| -> (Occur, Box<dyn Query>) {
        (
            Occur::Should,
            Box::new(BoostQuery::new(query.box_clone(), FINE)),
        )
    };
    let mut clauses = vec![(Occur::Must, silent(reach))];
    for part in parts {
        let mut either = vec![worth(part.either(), WHOLE)];
        either.extend(part.near.as_ref().map(|it| worth(it.box_clone(), NEAR)));
        clauses.push((Occur::Should, Box::new(DisjunctionMaxQuery::new(either))));
        clauses.extend(part.literal.as_deref().map(fine));
    }
    for form in forms {
        clauses.push((Occur::Should, worth(form.box_clone(), WHOLE)));
        clauses.push(fine(form.as_ref()));
    }
    Box::new(BooleanQuery::new(clauses))
}

/// Une ligne sur deux, sans répétition.
fn alternate(first: &[MessageId], second: &[MessageId]) -> Vec<MessageId> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(first.len() + second.len());
    for at in 0..first.len().max(second.len()) {
        for list in [first, second] {
            if let Some(id) = list.get(at)
                && seen.insert(*id)
            {
                out.push(*id);
            }
        }
    }
    out
}

/// Les `complete` premiers ont tout.
fn flagged(ids: Vec<MessageId>, complete: usize) -> Vec<Found> {
    ids.into_iter()
        .enumerate()
        .map(|(at, id)| Found {
            id,
            all: at < complete,
        })
        .collect()
}

#[cfg(test)]
mod exhaustive;
#[cfg(test)]
mod tests;
