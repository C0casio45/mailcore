//! « L'un de ces messages-là », pour des dizaines de milliers de numéros venus de SQLite.
//!
//! `TermSetQuery` fait un automate de tous les numéros et parcourt avec lui le dictionnaire du champ, à
//! **chaque** passage dans l'index ; une demande comprise en fait jusqu'à sept. Ici, chaque segment n'est
//! lu qu'une fois par demande, et les copies de la requête partagent ce qu'il a donné. Le jeu de
//! documents est le même, un test les compare.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use tantivy::index::SegmentId;
use tantivy::query::{ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};

use crate::model::MessageId;

/// Les documents de ces messages, segment par segment, au fur et à mesure.
struct Set {
    ids: HashSet<i64>,
    /// Sans égard aux documents effacés : c'est le parcours qui les écarte, comme pour tout champ.
    docs: Mutex<HashMap<SegmentId, Arc<[DocId]>>>,
}

/// La requête.
#[derive(Clone)]
pub(super) struct Among(Arc<Set>);

impl Among {
    pub(super) fn new(ids: &[MessageId]) -> Self {
        Self(Arc::new(Set {
            ids: ids.iter().map(|id| id.0).collect(),
            docs: Mutex::default(),
        }))
    }
}

impl std::fmt::Debug for Among {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Among").field(&self.0.ids.len()).finish()
    }
}

impl Set {
    fn within(&self, segment: &SegmentReader) -> tantivy::Result<Arc<[DocId]>> {
        let mut docs = self.docs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(known) = docs.get(&segment.segment_id()) {
            return Ok(Arc::clone(known));
        }
        let ids = segment.fast_fields().i64("id")?;
        let found: Arc<[DocId]> = (0..segment.max_doc())
            .filter(|doc| ids.first(*doc).is_some_and(|id| self.ids.contains(&id)))
            .collect();
        docs.insert(segment.segment_id(), Arc::clone(&found));
        Ok(found)
    }
}

impl Query for Among {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(Among(Arc::clone(&self.0))))
    }
}

impl Weight for Among {
    fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let docs = Docs {
            docs: self.0.within(segment)?,
            at: 0,
        };
        Ok(Box::new(ConstScorer::new(docs, boost)))
    }

    fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let found = self.0.within(segment)?.binary_search(&doc).is_ok();
        Ok(Explanation::new("Among", f32::from(u8::from(found))))
    }
}

/// Des documents en ordre croissant.
struct Docs {
    docs: Arc<[DocId]>,
    at: usize,
}

impl DocSet for Docs {
    fn advance(&mut self) -> DocId {
        self.at = (self.at + 1).min(self.docs.len());
        self.doc()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        // Par bonds doublés : les sauts sont courts, le plus souvent.
        let rest = &self.docs[self.at..];
        let mut bound = 1;
        while rest.get(bound).is_some_and(|doc| *doc < target) {
            bound *= 2;
        }
        let near = &rest[..rest.len().min(bound + 1)];
        self.at += near.partition_point(|doc| *doc < target);
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.docs.get(self.at).copied().unwrap_or(TERMINATED)
    }

    fn size_hint(&self) -> u32 {
        u32::try_from(self.docs.len()).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use tantivy::collector::{Count, DocSetCollector};
    use tantivy::query::{AllQuery, BooleanQuery, Occur, TermQuery, TermSetQuery};
    use tantivy::schema::{FAST, INDEXED, IndexRecordOption, Schema, TEXT};
    use tantivy::{Index, IndexWriter, TantivyDocument, Term};

    use super::*;

    /// Trois segments, des numéros dans le désordre, des documents effacés : les mêmes réponses que
    /// `TermSetQuery`, seul, sous un mot, et retiré.
    #[test]
    fn it_answers_as_the_term_set_does() {
        let mut schema = Schema::builder();
        let id = schema.add_i64_field("id", INDEXED | FAST);
        let body = schema.add_text_field("body", TEXT);
        let index = Index::create_in_ram(schema.build());
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        for number in 0..3_000_i64 {
            let mixed = number * 1_237 % 3_000 + 1;
            let mut doc = TantivyDocument::new();
            doc.add_i64(id, mixed);
            doc.add_text(body, if number % 7 == 0 { "rare" } else { "commun" });
            writer.add_document(doc).unwrap();
            if number % 1_000 == 999 {
                writer.commit().unwrap();
            }
        }
        for gone in (0..3_000).step_by(11) {
            writer.delete_term(Term::from_field_i64(id, gone));
        }
        writer.commit().unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert!(searcher.segment_readers().len() >= 3);

        let word = |text: &str| -> Box<dyn Query> {
            let term = Term::from_field_text(body, text);
            Box::new(TermQuery::new(term, IndexRecordOption::Basic))
        };
        let sets: [Vec<i64>; 6] = [
            vec![],
            vec![1],
            vec![-5, 2_999, 3_000, i64::MAX, 2_999],
            (0..4_000).step_by(3).collect(),
            (1..=3_000).rev().collect(),
            (1_500..1_540).collect(),
        ];
        for ids in sets {
            let messages: Vec<MessageId> = ids.iter().copied().map(MessageId).collect();
            let ours: Box<dyn Query> = Box::new(Among::new(&messages));
            let theirs: Box<dyn Query> = Box::new(TermSetQuery::new(
                ids.iter().map(|it| Term::from_field_i64(id, *it)),
            ));
            let shapes = |set: &dyn Query| -> Vec<Box<dyn Query>> {
                let with = |occur, other: Box<dyn Query>| -> Box<dyn Query> {
                    Box::new(BooleanQuery::new(vec![
                        (Occur::Must, other),
                        (occur, set.box_clone()),
                    ]))
                };
                vec![
                    set.box_clone(),
                    with(Occur::Must, word("rare")),
                    with(Occur::Must, word("commun")),
                    with(Occur::MustNot, Box::new(AllQuery)),
                ]
            };
            for (ours, theirs) in shapes(ours.as_ref()).iter().zip(shapes(theirs.as_ref())) {
                let mine = searcher.search(ours, &DocSetCollector).unwrap();
                assert_eq!(mine, searcher.search(&theirs, &DocSetCollector).unwrap());
                assert_eq!(searcher.search(ours, &Count).unwrap(), mine.len());
            }
        }
    }

    #[test]
    fn seeking_lands_where_walking_does() {
        let docs: Arc<[DocId]> = (0..500).map(|it| it * 3 + it % 2).collect();
        for step in [1, 2, 7, 64, 700, 5_000] {
            let mut jumping = Docs {
                docs: Arc::clone(&docs),
                at: 0,
            };
            let mut target = 0;
            while jumping.doc() != TERMINATED {
                target += step;
                let expected = docs.iter().copied().find(|it| *it >= target);
                // `seek` ne recule jamais, et ne se demande pas sous le document courant.
                if target >= jumping.doc() {
                    assert_eq!(jumping.seek(target), expected.unwrap_or(TERMINATED));
                }
            }
            assert_eq!(jumping.advance(), TERMINATED);
        }
    }
}
