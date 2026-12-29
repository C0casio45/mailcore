//! Ce qu'une saisie ordinaire demande : ses mots, et la requête tantivy qui les cherche.
//!
//! ## Trois étages, et c'est la structure qui tient la règle
//!
//! Le mot exact doit rester devant ses variantes. Un poids ne le garantit pas : un message court
//! qui répète « factures » bat, à la moitié du poids, un message long qui dit « facture » une fois.
//! La requête est donc triple, et ce qu'un étage a rendu ne repasse pas au suivant :
//!
//! 1. **tous les mots, tels quels** — classés par l'exact seul, comme avant ;
//! 2. **tous les mots, sous n'importe quelle forme** — l'exact, ou la variante à la moitié de son
//!    poids. Sans cet étage, « factures ramoneur » rendait d'abord le message qui répète « vos
//!    factures » et ne parle d'aucun ramoneur ;
//! 3. **n'importe lequel**, sous n'importe quelle forme.

use tantivy::Term;
use tantivy::query::{
    BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::tokenizer::TextAnalyzer;

use super::schema::{Fields, Tolerant};
use super::tolerant::{is_function_word, tokens};

/// Le poids d'une variante face au mot exact. Fixé avant toute mesure par l'étude du 2026-12-22.
const VARIANT: f32 = 0.5;

/// Les poids des champs : le sujet et l'expéditeur pèsent plus que le corps. Chercher « facture
/// plombier » doit remonter le mail intitulé « facture » avant celui qui contient le mot au détour
/// d'une signature. Partagés avec la grammaire (`Searcher::open`).
pub(super) const SUBJECT: f32 = 3.0;
pub(super) const FROM: f32 = 2.0;

/// Vrai si la requête emploie la grammaire du plein texte : un champ (`from:`), une phrase entre
/// guillemets, un opérateur (`AND`, `OR`, `NOT`, `-mot`, `+mot`).
///
/// Une telle requête reste **exacte**, et ne passe pas par la recherche par le sens : qui écrit
/// `from:banque "relevé de compte"` demande un filtre précis, pas un voisinage — ni de forme, ni de
/// sens. Le modèle encoderait `from:banque` mot pour mot, et la fusion diluerait le filtre. Une
/// seule règle pour les deux moteurs : `mailvec::search` la réexporte.
#[must_use]
pub fn uses_operators(query: &str) -> bool {
    query.contains('"')
        || query.split_whitespace().any(|word| {
            matches!(word, "AND" | "OR" | "NOT")
                || word.starts_with('-')
                || word.starts_with('+')
                || word
                    .split_once(':')
                    // Un nom de champ commence par une lettre : `14:30` est une heure.
                    .is_some_and(|(field, _)| {
                        field.chars().next().is_some_and(char::is_alphabetic)
                            && field.chars().all(char::is_alphanumeric)
                    })
        })
}

/// Un mot de la saisie : ce que l'analyseur des champs exacts en fait. Plusieurs morceaux pour
/// « rendez-vous », `2026-118` ou une adresse, qui se cherchent alors **à la suite**, comme le fait
/// la grammaire de tantivy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Word {
    pub(super) parts: Vec<String>,
    /// Une référence, une adresse, un domaine : un chiffre, une arobase, un point au milieu. Ils
    /// n'ont pas de variante.
    fixed: bool,
}

/// Les analyseurs d'un index, pour découper la saisie comme les documents.
#[derive(Clone)]
pub(super) struct Analyzers {
    pub(super) exact: TextAnalyzer,
    pub(super) stemmed: TextAnalyzer,
    pub(super) folded: TextAnalyzer,
}

/// Les trois étages d'une saisie.
pub(super) struct Plan {
    /// Tous les mots, tels quels.
    pub(super) exact: Box<dyn Query>,
    /// Tous les mots, sous n'importe quelle forme. C'est aussi ce que demande le tri par date : « un
    /// mot sur deux » y mettrait en tête le message du jour qui n'a rien à voir.
    pub(super) all: Box<dyn Query>,
    /// N'importe quel mot, sous n'importe quelle forme. `None` pour un mot seul : ce serait `all`.
    pub(super) broad: Option<Box<dyn Query>>,
}

/// Où la saisie se coupe. L'apostrophe sépare : « l'achat » est « l » puis « achat », comme dans
/// l'index.
pub(super) fn is_gap(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\'' | '\u{2019}')
}

impl Word {
    /// Un morceau de la saisie, entre deux blancs. `None` s'il n'a rien à chercher.
    pub(super) fn of(chunk: &str, exact: &mut TextAnalyzer) -> Option<Self> {
        let chunk = chunk.trim_matches(|c: char| !c.is_alphanumeric() && c != '@');
        let parts = tokens(exact, chunk);
        let fixed = chunk
            .chars()
            .any(|c| c.is_numeric() || !(c.is_alphabetic() || c == '-'));
        (!parts.is_empty()).then_some(Self { parts, fixed })
    }

    /// Une phrase, ou un mot de la grammaire : tel quel, sans variante.
    pub(super) fn exactly(text: &str, exact: &mut TextAnalyzer) -> Option<Self> {
        let parts = tokens(exact, text);
        (!parts.is_empty()).then_some(Self { parts, fixed: true })
    }

    /// Faux pour « est-ce », qui n'est fait que de mots-outils ; « rendez-vous » garde les siens.
    pub(super) fn is_telling(&self) -> bool {
        !self.parts.iter().all(|part| is_function_word(part))
    }
}

/// Découpe une saisie. Les mots-outils sont retirés, sauf si elle n'est faite que d'eux.
pub(super) fn read(text: &str, exact: &mut TextAnalyzer) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for word in text.split(is_gap).filter_map(|it| Word::of(it, exact)) {
        // « devis devis » n'est pas deux fois plus « devis ».
        if !words.contains(&word) {
            words.push(word);
        }
    }
    if words.iter().any(Word::is_telling) {
        words.retain(Word::is_telling);
    }
    words
}

/// Compose la requête, ou `None` si la saisie n'a aucun mot. Sans champs tolérants — un index
/// d'avant eux —, un mot n'a que sa forme exacte.
pub(super) fn plan(
    text: &str,
    fields: &Fields,
    tolerant: Option<&Tolerant>,
    analyzers: &mut Analyzers,
) -> Option<Plan> {
    let words = read(text, &mut analyzers.exact);
    if words.is_empty() {
        return None;
    }
    let (mut exact, mut broad, mut all) = (Vec::new(), Vec::new(), Vec::new());
    for word in &words {
        let any_form = any_form(word, fields, tolerant, analyzers);
        exact.push((Occur::Must, literally(word, fields)));
        broad.push((Occur::Should, any_form.box_clone()));
        all.push((Occur::Must, any_form));
    }
    Some(Plan {
        exact: Box::new(BooleanQuery::new(exact)),
        all: Box::new(BooleanQuery::new(all)),
        broad: (words.len() > 1).then(|| -> Box<dyn Query> { Box::new(BooleanQuery::new(broad)) }),
    })
}

/// Le mot sous n'importe quelle forme : l'exact, ou la variante à la moitié de son poids.
pub(super) fn any_form(
    word: &Word,
    fields: &Fields,
    tolerant: Option<&Tolerant>,
    analyzers: &mut Analyzers,
) -> Box<dyn Query> {
    let as_typed = literally(word, fields);
    match tolerant.and_then(|it| variants(word, it, analyzers)) {
        // Le **maximum** et non la somme : un message qui porte le mot exact ne gagne rien à en
        // porter aussi la racine, qu'il porte toujours.
        Some(variants) => Box::new(DisjunctionMaxQuery::new(vec![
            as_typed,
            Box::new(BoostQuery::new(variants, VARIANT)),
        ])),
        None => as_typed,
    }
}

/// Le mot tel qu'il est tapé, dans l'un des quatre champs exacts.
pub(super) fn literally(word: &Word, fields: &Fields) -> Box<dyn Query> {
    either(fields.searched(), |field| {
        let mut terms: Vec<Term> = word
            .parts
            .iter()
            .map(|part| Term::from_field_text(field, part))
            .collect();
        match terms.len() {
            1 => Some(term(terms.remove(0))),
            _ => Some(Box::new(PhraseQuery::new(terms))),
        }
    })
}

/// Les racines du mot, telles que le sujet et le corps les rangent. `None` s'il n'a pas de variante.
pub(super) fn roots(word: &Word, analyzers: &mut Analyzers) -> Option<Vec<String>> {
    if word.fixed {
        return None;
    }
    let stemmed = tokens(&mut analyzers.stemmed, &word.parts.join(" "));
    // Rien à chercher ; ou un mot composé dont un morceau est un mot-outil — « rendez-vous » —, et
    // ce qui en resterait trouverait n'importe quoi.
    (stemmed.len() >= word.parts.len()).then_some(stemmed)
}

/// Les variantes du mot, ou `None` s'il n'en a pas.
fn variants(word: &Word, tolerant: &Tolerant, analyzers: &mut Analyzers) -> Option<Box<dyn Query>> {
    let stemmed = roots(word, analyzers)?;
    let folded = tokens(&mut analyzers.folded, &word.parts.join(" "));
    let [subject, body, from, to] = tolerant.searched();
    Some(either([subject, body, from, to], |field| {
        let parts = if field == subject || field == body {
            &stemmed
        } else {
            &folded
        };
        // Un mot composé : tous ses morceaux dans le même champ, sans exiger qu'ils se suivent —
        // les champs tolérants ne gardent pas les positions.
        let mut clauses: Vec<(Occur, Box<dyn Query>)> = parts
            .iter()
            .map(|part| (Occur::Must, term(Term::from_field_text(field, part))))
            .collect();
        match clauses.len() {
            0 => None,
            1 => Some(clauses.remove(0).1),
            _ => Some(Box::new(BooleanQuery::new(clauses))),
        }
    }))
}

fn term(term: Term) -> Box<dyn Query> {
    Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
}

/// La même question à quatre champs — sujet, corps, expéditeur, destinataires —, avec leurs poids.
fn either(
    [subject, body, from, to]: [Field; 4],
    mut ask: impl FnMut(Field) -> Option<Box<dyn Query>>,
) -> Box<dyn Query> {
    let clauses = [(subject, SUBJECT), (body, 1.0), (from, FROM), (to, 1.0)]
        .into_iter()
        .filter_map(|(field, weight)| {
            let query: Box<dyn Query> = Box::new(BoostQuery::new(ask(field)?, weight));
            Some((Occur::Should, query))
        })
        .collect();
    Box::new(BooleanQuery::new(clauses))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<(String, bool)> {
        let index = tantivy::Index::create_in_ram(tantivy::schema::Schema::builder().build());
        let mut exact = index.tokenizers().get("default").unwrap();
        read(text, &mut exact)
            .into_iter()
            .map(|word| (word.parts.join("·"), word.fixed))
            .collect()
    }

    fn plain(text: &str) -> Vec<String> {
        words(text).into_iter().map(|(word, _)| word).collect()
    }

    #[test]
    fn function_words_are_dropped_unless_they_are_all_there_is() {
        assert_eq!(plain("l'achat qui m'attend"), ["achat", "attend"]);
        assert_eq!(plain("aujourd\u{2019}hui"), ["aujourd", "hui"]);
        assert_eq!(plain("être ou ne pas être"), ["être"]);
        assert_eq!(plain("où est la"), ["où", "est", "la"]);
        assert_eq!(plain("quand est-ce qu'il passe"), ["passe"]);
        assert!(plain("  … !").is_empty());
    }

    #[test]
    fn a_reference_and_an_address_have_no_variant() {
        assert_eq!(words("2026-118"), [("2026·118".to_owned(), true)]);
        assert_eq!(
            words("jean.petit@exemple.fr,"),
            [("jean·petit·exemple·fr".to_owned(), true)]
        );
        assert_eq!(words("DEV/2025/077"), [("dev·2025·077".to_owned(), true)]);
        // Le contrôle inverse : une ponctuation autour, un trait d'union dedans, n'y font rien.
        assert_eq!(words("(factures),"), [("factures".to_owned(), false)]);
        assert_eq!(words("rendez-vous"), [("rendez·vous".to_owned(), false)]);
    }
}
