//! Index plein texte tantivy.
//!
//! Champs indexés : `subject`, `body`, `from`, `to`, `folder`, `date`, et un double tolérant des
//! quatre premiers — sans accents, à la racine française (`tolerant`). On stocke les
//! postings, pas le contenu — le corps se relit depuis le blob. Objectif : p95 sous
//! 50 ms (critère 4 de `docs/PHASE-1.md`).
//!
//! Phase 4 : un index vectoriel à côté, un embedding par message.

pub mod coverage;
pub(crate) mod directory;
pub mod excerpt;
mod place;
mod plan;
pub mod recollect;
pub mod schema;
pub mod searcher;
pub mod tolerant;
pub mod upgrade;
pub mod writer;

pub use coverage::Coverage;
pub use place::{answering_dir, pending};
pub use plan::uses_operators;
pub use schema::Fields;
pub use searcher::{Hit, Order, Searcher, open_existing_in};
pub use upgrade::upgrade;
pub use writer::{IndexStats, open_or_create, open_or_create_in, rebuild, update};

#[cfg(test)]
mod tests;
