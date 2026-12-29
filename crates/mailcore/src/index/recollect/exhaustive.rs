//! Une demande composée rend tous ses messages, et aucun autre.
//!
//! tantivy 0.26.1 se trompait, selon la façon dont l'index était découpé (son défaut n° 3086, corrigé en
//! 0.26.2). La même boîte de 75 000 messages, indexée deux fois, ne donnait pas le même total. Il faut
//! une clause rare, à plus de 4 096 documents d'un message au suivant, à côté d'un « l'un ou l'autre »
//! fait de « tous » : une branche trouve, l'autre reste au milieu d'un saut et compte ensuite un message
//! qui n'a qu'un de ses mots. Les places ci-dessous sont celles du rapport de défaut.
#![allow(clippy::unwrap_used)]

use tantivy::collector::{Count, DocSetCollector, TopDocs};
use tantivy::query::{BooleanQuery, Query, TermQuery};
use tantivy::schema::{IndexRecordOption, Schema, TEXT};
use tantivy::{DocId, Index, IndexWriter, TantivyDocument, Term};

#[test]
fn a_composed_question_finds_what_it_asks_and_nothing_else() {
    let mut schema = Schema::builder();
    let body = schema.add_text_field("body", TEXT);
    let index = Index::create_in_ram(schema.build());
    let mut writer: IndexWriter = index.writer_with_num_threads(1, 50_000_000).unwrap();
    for doc in 0..11_200_u32 {
        let text = match doc {
            0 | 10_200 => "paul lemoine",
            6_000 | 11_000 => "claire fontaine devis",
            11_010 => "paul devis",
            11_101 => "paul lemoine devis",
            _ if doc.is_multiple_of(2) => "lemoine",
            _ => "rien",
        };
        let mut out = TantivyDocument::new();
        out.add_text(body, text);
        writer.add_document(out).unwrap();
    }
    writer.commit().unwrap();
    let searcher = index.reader().unwrap().searcher();
    assert_eq!(searcher.segment_readers().len(), 1);

    let word = |text: &str| -> Box<dyn Query> {
        let term = Term::from_field_text(body, text);
        Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
    };
    let both = |one: &str, other: &str| -> Box<dyn Query> {
        Box::new(BooleanQuery::intersection(vec![word(one), word(other)]))
    };
    let someone = BooleanQuery::union(vec![both("paul", "lemoine"), both("claire", "fontaine")]);
    let query = BooleanQuery::intersection(vec![word("devis"), Box::new(someone)]);

    let mut found: Vec<DocId> = searcher
        .search(&query, &DocSetCollector)
        .unwrap()
        .into_iter()
        .map(|it| it.doc_id)
        .collect();
    found.sort_unstable();
    assert_eq!(found, [6_000, 11_000, 11_101]);
    assert_eq!(searcher.search(&query, &Count).unwrap(), 3);
    let top = TopDocs::with_limit(10).order_by_score();
    assert_eq!(searcher.search(&query, &top).unwrap().len(), 3);
}
