//! Les sous-commandes.
//!
//! Seul endroit du projet où écrire sur la sortie standard est légitime : c'est une sortie
//! destinée à l'utilisateur. Partout ailleurs, `tracing`.

pub mod account;
pub mod attach;
pub mod contacts;
pub mod doctor;
pub mod import;
pub mod index;
pub mod model;
pub mod moves;
pub mod probe;
pub mod remote;
pub mod search;
pub mod secret;
pub mod send;
pub mod source;
pub mod stats;
pub mod sync;
pub mod thread;
pub mod vectors;

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use mailcore::Store;

/// Ouvre le store pour une commande qui ne fait que **lire** : rien n'y est créé, migré ni écrit.
///
/// Un chemin mal tapé doit être une erreur, pas un store vide sur lequel tout va bien. Et un store
/// d'un schéma plus ancien est refusé, avec **quoi faire** : une migration est sans retour, et une
/// coquille compilée avant elle refuse ensuite le store — la phrase le dit avant que la commande
/// qui migre ne soit lancée.
///
/// # Errors
///
/// Un store absent, d'un autre schéma, ou illisible.
pub fn open_reader(root: Option<&Utf8PathBuf>) -> Result<Store> {
    let root = crate::store_root(root)?;
    Store::open_reader(&root).map_err(|source| explain_reader(source, &root))
}

/// La phrase d'une ouverture en lecture refusée.
pub(crate) fn explain_reader(source: mailcore::Error, root: &camino::Utf8Path) -> anyhow::Error {
    match source {
        mailcore::Error::SchemaBehind { .. } => anyhow::anyhow!(
            "{source}\n\nCette commande n'écrit rien, donc ne migre pas. `mail doctor` ouvre le \
             store en écriture et le migre — sans retour : une application compilée avant cette \
             version refusera ensuite ce store, recompilez-la d'abord."
        ),
        absent @ mailcore::Error::NoStore { .. } => anyhow::Error::new(absent),
        other => anyhow::Error::new(other).context(format!("ouverture du store {root}")),
    }
}

/// Ouvre en écriture un store **qui existe déjà**. Seules les commandes qui en créent un —
/// `mail import`, `mail account add` — passent par `Store::open`.
///
/// # Errors
///
/// Un store absent ou illisible.
pub fn open_existing(root: Option<&Utf8PathBuf>) -> Result<Store> {
    let root = crate::store_root(root)?;
    refuse_absent(&root)?;
    Store::open(&root).with_context(|| format!("ouverture du store {root}"))
}

/// Une erreur si `root` ne porte pas de store.
fn refuse_absent(root: &camino::Utf8Path) -> Result<()> {
    if root.join("index.sqlite").is_file() {
        return Ok(());
    }
    Err(mailcore::Error::NoStore {
        root: root.to_owned(),
    }
    .into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    type Command = (&'static str, fn(Option<&Utf8PathBuf>) -> Result<()>);

    /// Ce qui ne fait que lire.
    const READERS: &[Command] = &[
        ("search", |root| {
            let args = search::SearchArgs {
                query: vec!["facture".to_owned()],
                limit: 5,
                page: 1,
                sort: search::By::Pertinence,
                as_words: Vec::new(),
            };
            search::run(root, &args)
        }),
        ("stats", stats::run),
        ("attach", |root| attach::run(root, 1, None, None)),
        ("source", |root| {
            source::run(root, source::Target::Message(1), false)
        }),
        ("contacts stats", contacts::stats),
        ("contacts complete", |root| contacts::complete(root, "a", 5)),
        ("account list", account::list),
        ("probe", |root| probe::run(root, None, false).map(drop)),
        ("move --pending", moves::pending),
    ];

    /// Ce qui écrit, sans avoir à créer un store.
    const WRITERS: &[Command] = &[
        ("doctor", |root| doctor::run(root, false)),
        ("index", index::run),
        ("thread", thread::run),
        ("vectors", |root| {
            vectors::run(root, None, false, None, true)
        }),
        ("contacts rebuild", contacts::rebuild),
        ("sync", |root| sync::run(root, None).map(drop)),
        ("move --retry", |root| moves::retry(root, 1).map(drop)),
        ("move --cancel", |root| moves::cancel(root, 1)),
        ("account forget", |root| account::forget(root, 1, true)),
    ];

    #[test]
    fn a_mistyped_path_is_an_error_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().join("faute")).unwrap();
        for (name, run) in READERS.iter().chain(WRITERS) {
            let error = run(Some(&root)).map(drop).unwrap_err();
            assert!(
                format!("{error:#}").contains("aucun store"),
                "{name} : {error:#}"
            );
            assert!(!root.exists(), "{name} a créé {root}");
        }
    }

    #[test]
    fn a_command_that_reads_does_not_migrate() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let older = mailcore::store::migrations::SCHEMA_VERSION - 1;
        let version = || -> u32 {
            rusqlite::Connection::open(root.join("index.sqlite"))
                .unwrap()
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap()
        };
        {
            let conn = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
            mailcore::store::db::apply_pragmas(&conn).unwrap();
            mailcore::store::migrations::apply_up_to(&conn, older).unwrap();
        }
        for (name, run) in READERS {
            let error = format!("{:#}", run(Some(&root)).unwrap_err());
            assert!(error.contains("mail doctor"), "{name} : {error}");
            assert_eq!(version(), older, "{name} a migré le store");
        }
        // Le geste nommé, lui, migre.
        doctor::run(Some(&root), false).unwrap();
        assert_eq!(version(), mailcore::store::migrations::SCHEMA_VERSION);
    }
}
