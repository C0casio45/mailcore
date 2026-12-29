//! Où les mots cherchés se trouvent dans un message : le passage à montrer sous un résultat.
//!
//! ## Ce que l'écran montrerait, et rien d'autre
//!
//! L'index prend tous les mots d'un message, ceux qu'un HTML cache et ceux d'un PDF compris. Un extrait
//! ne les répète pas : il se tire du seul texte visible ([`crate::query::seen`]). Du texte d'un PDF, il
//! ne sort qu'un oui ou un non, calculé à part ([`Marker::look`]) — `docs/PRIVACY.md`, §8 bis.
//!
//! ## Les mots du moteur
//!
//! Les places se calculent sur les formes que le moteur accepte, par ses analyseurs : le mot tel quel,
//! et sa racine quand l'index en a une. Un client qui les chercherait lui-même soulignerait autre chose
//! que ce qui a fait sortir le message.
//!
//! ## Un message hostile ne coûte que lui
//!
//! Ce qui se lit d'un message est borné, et tout échec est « pas d'extrait », sans une ligne au journal :
//! il en viendrait une à chaque recherche qui liste ce message.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::ops::Range;

use tantivy::tokenizer::{TextAnalyzer, TokenStream as _};

use super::plan::{self, Analyzers, Word, uses_operators};
use super::searcher::refuse_costly;
use crate::error::Result;
use crate::model::MessageId;
use crate::store::Store;

/// Ce qui se lit d'un message. Au-delà, il se lit coupé — voir [`crate::query::seen`].
const MAX_RAW: u64 = 4 * 1024 * 1024;
/// Combien de mots se cherchent. Une demande ordinaire en a moins de dix.
const MAX_WORDS: usize = 32;
/// La longueur d'un extrait, en octets, à un mot près.
const LENGTH: usize = 200;
/// Ce qui se montre avant le premier mot trouvé.
const BEFORE: usize = 40;
/// L'écart au-delà duquel deux mots ne tiennent plus dans le même extrait.
const SPREAD: usize = LENGTH - BEFORE;

/// Un passage d'un message, sur une ligne.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    /// Le texte.
    pub text: String,
    /// La place des mots trouvés dans [`Self::text`], en octets UTF-8, dans l'ordre et sans
    /// recouvrement.
    pub marks: Vec<Range<usize>>,
    /// Vrai si du texte précède.
    pub before: bool,
    /// Vrai si du texte suit.
    pub after: bool,
}

/// Ce qu'on sait de la place des mots dans un message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seen {
    /// Le passage. `None` : aucun mot dans ce qui se voit du corps.
    pub excerpt: Option<Excerpt>,
    /// Vrai si un mot absent de ce texte est dans un PDF joint.
    pub in_attachment: bool,
}

struct Wanted {
    /// Ses morceaux exacts, à la suite.
    parts: Vec<String>,
    /// Ses racines, quand l'index les accepte.
    roots: Option<Vec<String>>,
}

/// Un mot trouvé : lequel, et où.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hit {
    word: usize,
    span: Range<usize>,
    exact: bool,
}

/// Les mots d'une demande, prêts à être cherchés dans des textes.
pub struct Marker {
    words: Vec<Wanted>,
    exact: TextAnalyzer,
    stemmed: TextAnalyzer,
}

impl std::fmt::Debug for Marker {
    /// Un nombre : ces mots sont ceux de l'utilisateur.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Marker")
            .field("words", &self.words.len())
            .finish_non_exhaustive()
    }
}

impl super::Searcher {
    /// Prépare les mots à montrer : ceux qu'une demande comprise a laissés, ou la demande entière.
    ///
    /// # Errors
    ///
    /// Une saisie que la recherche refuserait elle-même : trop longue.
    pub fn marker(&self, asked: &[String]) -> Result<Marker> {
        let asked = asked.join(" ");
        refuse_costly(&asked)?;
        let mut analyzers = self.analyzers().clone();
        let tolerant = self.fields().tolerant.is_some();
        Ok(Marker::new(&asked, &mut analyzers, tolerant))
    }
}

impl Marker {
    fn new(asked: &str, analyzers: &mut Analyzers, tolerant: bool) -> Self {
        // La grammaire est exacte : une racine n'y a rien fait sortir.
        let (words, tolerant) = if uses_operators(asked) {
            (literal(asked, &mut analyzers.exact), false)
        } else {
            (plan::read(asked, &mut analyzers.exact), tolerant)
        };
        let words = words
            .into_iter()
            .take(MAX_WORDS)
            .map(|word| Wanted {
                roots: tolerant.then(|| plan::roots(&word, analyzers)).flatten(),
                parts: word.parts,
            })
            .collect();
        Self {
            words,
            exact: analyzers.exact.clone(),
            stemmed: analyzers.stemmed.clone(),
        }
    }

    /// Vrai s'il n'y a rien à montrer : la demande n'a aucun mot.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Cherche les mots dans un message rangé. Un message absent, illisible ou trop lourd ne montre
    /// rien, et ne se distingue pas d'un message où rien n'est trouvé : l'écran n'en ferait rien.
    pub fn look(&mut self, store: &Store, id: MessageId) -> Seen {
        let text = raw(store, id)
            .and_then(|(raw, whole)| crate::query::seen(&raw, whole))
            .unwrap_or_default();
        let hits = self.find(&text);
        let found: HashSet<usize> = hits.iter().map(|it| it.word).collect();
        Seen {
            excerpt: cut(&text, &hits),
            in_attachment: found.len() < self.words.len() && self.is_attached(store, id, &found),
        }
    }

    /// Vrai si un mot que le corps ne montre pas est dans un PDF joint. Le texte du PDF reste ici.
    fn is_attached(&mut self, store: &Store, id: MessageId, shown: &HashSet<usize>) -> bool {
        // Le même plafond que l'index : au-delà, un mot n'a fait sortir aucun message.
        let texts = store
            .attachment_texts(id, crate::attachtext::BUDGET)
            .map_or_else(|_| Vec::new(), |(_, texts)| texts);
        texts
            .iter()
            .any(|text| self.find(text).iter().any(|it| !shown.contains(&it.word)))
    }

    /// Où sont les mots, dans l'ordre du texte.
    fn find(&mut self, text: &str) -> Vec<Hit> {
        let mut hits = Vec::new();
        let mut plain: Vec<(usize, Range<usize>, String)> = Vec::new();
        let mut stream = self.exact.token_stream(text);
        while stream.advance() {
            let it = stream.token();
            plain.push((it.position, it.offset_from..it.offset_to, it.text.clone()));
        }
        drop(stream);
        let mut exact = HashSet::new();
        for at in 0..plain.len() {
            for (word, wanted) in self.words.iter().enumerate() {
                let Some(run) = plain.get(at..at + wanted.parts.len()) else {
                    continue;
                };
                // À la suite, comme la requête par phrase du moteur.
                let follows = run
                    .iter()
                    .zip(&wanted.parts)
                    .enumerate()
                    .all(|(step, (it, part))| it.2 == *part && it.0 == run[0].0 + step);
                if follows && let (Some(first), Some(last)) = (run.first(), run.last()) {
                    exact.insert((word, first.1.start));
                    hits.push(Hit {
                        word,
                        span: first.1.start..last.1.end,
                        exact: true,
                    });
                }
            }
        }

        let mut by_root: HashMap<&str, Vec<(usize, usize)>> = HashMap::new();
        for (word, wanted) in self.words.iter().enumerate() {
            for (part, root) in wanted.roots.iter().flatten().enumerate() {
                by_root.entry(root).or_default().push((word, part));
            }
        }
        if !by_root.is_empty() {
            let mut near = Vec::new();
            let mut met = HashSet::new();
            let mut stream = self.stemmed.token_stream(text);
            while stream.advance() {
                let it = stream.token();
                for (word, part) in by_root.get(it.text.as_str()).into_iter().flatten() {
                    met.insert((*word, *part));
                    near.push(Hit {
                        word: *word,
                        span: it.offset_from..it.offset_to,
                        exact: false,
                    });
                }
            }
            // Un mot composé n'est accepté que si tous ses morceaux y sont.
            near.retain(|it| {
                let parts = self.words[it.word].roots.as_ref().map_or(0, Vec::len);
                !exact.contains(&(it.word, it.span.start))
                    && (0..parts).all(|part| met.contains(&(it.word, part)))
            });
            hits.append(&mut near);
        }
        hits.sort_by_key(|it| (it.span.start, it.span.end));
        hits
    }
}

/// Les mots d'une demande qui emploie la grammaire, tels qu'ils se cherchent dans le corps : une phrase
/// entre guillemets reste une phrase, ce qui est écarté ou vise un autre champ ne se montre pas.
fn literal(asked: &str, exact: &mut TextAnalyzer) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    let mut rest = asked;
    let mut refused = false;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '(' | ')'));
        if rest.is_empty() {
            return words;
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"'))
            .unwrap_or(rest.len());
        let (head, tail) = rest.split_at(end);
        let (field, bare) = head.split_once(':').unwrap_or(("body", head));
        let chunk = if let Some(quoted) = tail.strip_prefix('"') {
            let (phrase, after) = quoted.split_once('"').unwrap_or((quoted, ""));
            rest = after;
            phrase
        } else {
            rest = tail;
            if matches!(head, "AND" | "OR" | "NOT") {
                refused = head == "NOT";
                continue;
            }
            bare
        };
        let out = std::mem::take(&mut refused) || head.starts_with('-');
        // « 14:30 » n'est pas un champ.
        let elsewhere = field != "body" && field.chars().next().is_some_and(char::is_alphabetic);
        if !out
            && !elsewhere
            && let Some(word) = Word::exactly(chunk, exact)
            && !words.contains(&word)
        {
            words.push(word);
        }
    }
}

/// Le début d'un message, et vrai s'il y est tout entier.
fn raw(store: &Store, id: MessageId) -> Option<(Vec<u8>, bool)> {
    let item = store.message(id).ok()??;
    let mut out = Vec::new();
    let reader = store.blobs().open(item.blob).ok()?;
    reader.take(MAX_RAW + 1).read_to_end(&mut out).ok()?;
    let whole = out.len() as u64 <= MAX_RAW;
    out.truncate(usize::try_from(MAX_RAW).unwrap_or(usize::MAX));
    Some((out, whole))
}

/// Le passage qui porte le plus de mots différents, le premier à égalité.
fn cut(text: &str, hits: &[Hit]) -> Option<Excerpt> {
    let mut best: Option<((usize, usize), usize)> = None;
    for (at, first) in hits.iter().enumerate() {
        let within = hits[at..]
            .iter()
            .take_while(|it| it.span.end <= first.span.start + SPREAD);
        let mut words: Vec<(usize, bool)> = Vec::new();
        for hit in within {
            match words.iter_mut().find(|(word, _)| *word == hit.word) {
                Some((_, exact)) => *exact |= hit.exact,
                None => words.push((hit.word, hit.exact)),
            }
        }
        let score = (
            words.len(),
            words.iter().filter(|(_, exact)| *exact).count(),
        );
        if best.is_none_or(|(so_far, _)| score > so_far) {
            best = Some((score, at));
        }
    }
    let first = hits.get(best?.1)?;
    let from = start(text, first.span.start);
    // Un mot démesuré se montre coupé, pas entier.
    let to = end(text, from, first.span.end.min(first.span.start + LENGTH));
    Some(render(text, from..to, hits))
}

/// Où l'extrait commence : au début d'un mot, un peu avant celui-ci.
fn start(text: &str, hit: usize) -> usize {
    let least = text.floor_char_boundary(hit.saturating_sub(BEFORE));
    if least == 0 {
        return 0;
    }
    text[least..hit]
        .char_indices()
        .find(|(_, c)| c.is_whitespace())
        .map_or(hit, |(at, c)| least + at + c.len_utf8())
}

/// Où il finit : à la fin d'un mot, jamais avant celui qu'il montre.
fn end(text: &str, from: usize, least: usize) -> usize {
    let most = text.floor_char_boundary(from + LENGTH);
    let least = text.ceil_char_boundary(least).max(from);
    if most >= text.len() {
        return text.len();
    }
    if most <= least {
        return least;
    }
    text[least..most]
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .map_or(most, |(at, _)| least + at)
}

/// Le passage sur une ligne : les blancs réunis, les chevrons de citation retirés, et aucun signe qui
/// retournerait la ligne où il s'affiche ou commanderait un terminal.
fn render(text: &str, passage: Range<usize>, hits: &[Hit]) -> Excerpt {
    let mut out = String::new();
    let mut marks: Vec<Range<usize>> = Vec::new();
    let mut hits = hits.iter().peekable();
    let mut reach = 0;
    let mut gap = false;
    let mut line_start = passage.start == 0 || text[..passage.start].ends_with('\n');
    for (offset, c) in text[passage.clone()].char_indices() {
        let offset = passage.start + offset;
        if c == '\n' {
            line_start = true;
        }
        if c.is_whitespace() || c.is_control() || (line_start && c == '>') {
            gap = true;
            continue;
        }
        line_start = false;
        if mailhtml::visible::hides_in_a_link(c) {
            continue;
        }
        if gap && !out.is_empty() {
            out.push(' ');
        }
        gap = false;
        let at = out.len();
        out.push(c);
        // Vrai si ce signe commence un mot trouvé, ou en est la suite.
        let mut opens = false;
        while let Some(hit) = hits.next_if(|it| it.span.start <= offset) {
            opens |= hit.span.end > offset && offset >= reach;
            reach = reach.max(hit.span.end);
        }
        if offset < reach {
            match marks.last_mut() {
                Some(last) if !opens => last.end = out.len(),
                _ => marks.push(at..out.len()),
            }
        }
    }
    Excerpt {
        text: out,
        marks,
        before: !text[..passage.start].trim().is_empty(),
        after: !text[passage.end..].trim().is_empty(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::index::tolerant::{FOLDED, STEMMED, register};

    fn marker_over(asked: &str, tolerant: bool) -> Marker {
        let index = tantivy::Index::create_in_ram(tantivy::schema::Schema::builder().build());
        register(&index);
        let get = |name| index.tokenizers().get(name).unwrap();
        let mut analyzers = Analyzers {
            exact: get("default"),
            stemmed: get(STEMMED),
            folded: get(FOLDED),
        };
        Marker::new(asked, &mut analyzers, tolerant)
    }

    /// Les mots soulignés d'un texte.
    fn marked(asked: &str, text: &str) -> Vec<String> {
        let mut marker = marker_over(asked, true);
        let hits = marker.find(text);
        cut(text, &hits).map_or_else(Vec::new, |it| {
            it.marks
                .iter()
                .map(|at| it.text[at.clone()].to_owned())
                .collect()
        })
    }

    #[test]
    fn a_word_is_marked_under_the_forms_the_engine_accepts() {
        let text = "Bonjour, vos Factures payées de l'été sont là. Refacturer est autre chose.";
        assert_eq!(marked("facture payee", text), ["Factures", "payées"]);
        assert_eq!(marked("ETE", text), ["été"]);
        assert!(marked("xylophage", text).is_empty());
        // Un index d'avant les racines n'a pas trouvé « factures » pour « facture ».
        let mut marker = marker_over("facture", false);
        assert!(marker.find(text).is_empty());
        // Une référence n'a pas de variante, et se cherche à la suite.
        assert_eq!(marked("2026-118", "le 118, puis 2026-118."), ["2026-118"]);
        assert!(marked("2026-118", "le 118 de 2026").is_empty());
        // Un mot composé dont un seul morceau est là n'a rien fait sortir.
        assert!(marked("porte-monnaie", "la porte est ouverte").is_empty());
        assert_eq!(
            marked("porte-monnaie", "mon porte-monnaie noir"),
            ["porte-monnaie"]
        );
    }

    #[test]
    fn a_quoted_phrase_stays_one_and_what_is_refused_is_not_marked() {
        let text = "Un compte, un relevé, puis le relevé de compte de la banque Volta.";
        assert_eq!(
            marked("\"relevé de compte\" -banque", text),
            ["relevé de compte"]
        );
        assert_eq!(marked("relevé NOT banque", text), ["relevé", "relevé"]);
        assert_eq!(marked("from:volta relevé", text), ["relevé", "relevé"]);
        assert_eq!(marked("body:volta", text), ["Volta"]);
        // La grammaire est exacte.
        assert!(marked("+relevés", text).is_empty());
        for broken in ["\"", "-\"", "from:\"", "NOT", "((\"a", "\"\" -"] {
            let _ = marked(broken, text);
        }
    }

    #[test]
    fn the_passage_with_the_most_words_is_shown_between_whole_words() {
        let far = "rien ".repeat(80);
        let text = format!("Le devis seul. {far}Voici le devis du contrat signé hier. {far}");
        let mut marker = marker_over("devis contrat", true);
        let hits = marker.find(&text);
        let it = cut(&text, &hits).unwrap();
        assert!(it.text.contains("Voici le devis du contrat"), "{}", it.text);
        assert!(it.before && it.after);
        assert!(it.text.len() <= LENGTH + 4);
        assert!(
            it.text.starts_with("rien ") && it.text.ends_with(" rien"),
            "{}",
            it.text
        );
        let whole = marker.find("Devis");
        let it = cut("Devis", &whole).unwrap();
        assert_eq!(
            (it.text.as_str(), it.before, it.after),
            ("Devis", false, false)
        );
    }

    #[test]
    fn marks_count_bytes_of_the_text_that_is_returned() {
        // Accents, un émoji, des blancs réunis, une citation, un signe qui retourne la ligne.
        let text = "Éloïse 🎉 a\u{202e}dit\r\n> > hé,\t\tle   devis\u{1b}[2J est prêt";
        let mut marker = marker_over("devis prêt", true);
        let hits = marker.find(text);
        let it = cut(text, &hits).unwrap();
        assert_eq!(it.text, "Éloïse 🎉 adit hé, le devis [2J est prêt");
        let marked: Vec<&str> = it.marks.iter().map(|at| &it.text[at.clone()]).collect();
        assert_eq!(marked, ["devis", "prêt"]);
        // Un chevron au milieu d'une ligne n'est pas une citation.
        let hits = marker.find("5 > 3, devis");
        assert_eq!(cut("5 > 3, devis", &hits).unwrap().text, "5 > 3, devis");
    }

    #[test]
    fn a_hostile_text_is_cut_and_never_breaks_a_character() {
        let long = format!("{}devis{}", "é".repeat(5_000), "é".repeat(5_000));
        let texts = [
            String::new(),
            "\0\u{1}\u{feff}".to_owned(),
            long.clone(),
            format!("{long} devis {long}"),
            "devis\u{301}\u{301} 🎉🎉🎉devis🎉".repeat(300),
            format!("devis {}", "\n> ".repeat(5_000)),
            "devis ".repeat(40_000),
        ];
        let mut marker = marker_over("devis contrat devis-contrat", true);
        for text in &texts {
            let hits = marker.find(text);
            if let Some(it) = cut(text, &hits) {
                assert!(it.text.len() <= LENGTH + 8, "{}", it.text.len());
                let mut reach = 0;
                for mark in &it.marks {
                    assert!(mark.start >= reach && !it.text[mark.clone()].is_empty());
                    reach = mark.end;
                }
            }
        }
    }

    #[test]
    fn neither_the_words_nor_the_text_are_in_a_debug_print() {
        let marker = marker_over("diagnostic", true);
        assert!(!format!("{marker:?}").contains("diagnostic"));
    }
}
