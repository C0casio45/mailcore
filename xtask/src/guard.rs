//! Les gardes des bancs : ce qu'un banc refuse avant d'ouvrir un store ou de mesurer.
//!
//! ## Ouvrir n'est pas lire
//!
//! `Store::open` applique les migrations : ouvrir un store avec un binaire plus récent l'écrit
//! **en place**, et aucun binaire plus ancien ne le rouvre ensuite. Les bancs qui travaillent sur
//! une réplique sous `target/` n'ont rien à craindre ; les autres passent par [`open_store`] et
//! [`open_mailbox`], qui refusent un store qu'ils migreraient hors de `target/`.
//!
//! Ces gardes ne couvrent que les bancs. Le corpus `measurements/store` a été migré du schéma 15
//! au 17 le 2026-10-30 par un autre chemin — le serveur MCP qu'un client lance de lui-même, qui
//! montait alors tout le démon. Ce chemin ouvre désormais en lecture (`Store::open_reader`), qui
//! refuse un schéma ancien au lieu de le migrer ; voir `docs/PHASE-4.md`, journal de ce jour.
//!
//! ## Un relevé sur un état à moitié fait ment sans le dire
//!
//! Depuis le texte des PDF (`SCHEMA_V17`), lire un PDF remet son message à indexer et à vectoriser,
//! mais l'ancien document et l'ancien vecteur restent en place jusqu'à la passe suivante : un banc
//! qui mesure entre les deux mesure un mélange, et rien ne le signale. [`settled`] le refuse.

use anyhow::{Context, Result};
use camino::Utf8Path;
use mailcore::{Mailbox, Store};

/// La version de schéma d'une base, lue dans son en-tête — sans ouvrir SQLite, qui créerait un
/// journal à côté. `None` s'il n'y a pas de base.
pub(crate) fn schema_of(index: &Utf8Path) -> Result<Option<u32>> {
    use std::io::Read;
    if !index.is_file() {
        return Ok(None);
    }
    let mut header = [0u8; 64];
    std::fs::File::open(index.as_std_path())
        .and_then(|mut file| file.read_exact(&mut header))
        .with_context(|| format!("lecture de l'en-tête de {index}"))?;
    Ok(Some(u32::from_be_bytes([
        header[60], header[61], header[62], header[63],
    ])))
}

/// Refuse d'ouvrir `root` si l'ouverture le migrerait **hors de `target/`**.
///
/// # Errors
///
/// Si le store est à un schéma plus ancien que celui du binaire et qu'il n'est pas sous le
/// répertoire de travail de Cargo.
pub(crate) fn unmigrated(root: &Utf8Path) -> Result<()> {
    let Some(found) = schema_of(&root.join("index.sqlite"))? else {
        return Ok(());
    };
    let current = mailcore::store::migrations::SCHEMA_VERSION;
    if found >= current || under_target(root) {
        return Ok(());
    }
    anyhow::bail!(
        "ouvrir {root} le migrerait en place, du schéma {found} au schéma {current} — et aucun \
         binaire plus ancien ne le rouvrirait. Travaillez sur une réplique sous target/, ou \
         migrez-le exprès avec `mail doctor --store {root}`"
    )
}

pub(crate) fn under_target(root: &Utf8Path) -> bool {
    let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|workspace| workspace.join("target"));
    match (
        target.and_then(|t| std::fs::canonicalize(t).ok()),
        std::fs::canonicalize(root.as_std_path()).ok(),
    ) {
        (Some(target), Some(root)) => root.starts_with(target),
        _ => false,
    }
}

/// [`Store::open`], après [`unmigrated`].
///
/// # Errors
///
/// Comme [`unmigrated`], ou si le store ne s'ouvre pas.
pub(crate) fn open_store(root: impl AsRef<Utf8Path>) -> Result<Store> {
    let root = root.as_ref();
    unmigrated(root)?;
    Ok(Store::open(root)?)
}

/// [`Mailbox::open`], après [`unmigrated`].
///
/// # Errors
///
/// Comme [`unmigrated`], ou si la boîte ne s'ouvre pas.
pub(crate) fn open_mailbox(root: impl AsRef<Utf8Path>) -> Result<Mailbox> {
    let root = root.as_ref();
    unmigrated(root)?;
    Ok(Mailbox::open(root)?)
}

/// Refuse un store depuis lequel un vrai démon parlerait à un serveur.
///
/// ## Lancer l'application n'est pas lire
///
/// Une coquille ou un `maild` lancés par un banc sont **complets** : ils veillent et moissonnent
/// chaque compte actif, poussent les messages ouverts comme lus, et leur facteur remet la file dès
/// son premier passage. Les secrets viennent du trousseau, commun à toutes les copies du store. Sur
/// une copie qui porte un message en file, le banc l'envoie, et l'application l'envoie une seconde
/// fois depuis l'original : deux stores, donc deux verrous de remise.
///
/// Le garde est donc à l'entrée de tout banc qui lance un service sur un store **donné**. Ceux qui
/// fabriquent leur store jetable n'en ont pas besoin.
///
/// # Errors
///
/// Comme [`unmigrated`], si un compte à serveur est actif, ou si un message partirait.
pub(crate) fn silent(root: &Utf8Path) -> Result<()> {
    // Ouvert d'abord : une réplique sous `target/` y prend son schéma, et ses tables.
    drop(open_store(root)?);
    let db = rusqlite::Connection::open(root.join("index.sqlite").as_std_path())
        .with_context(|| format!("ouverture de la base de {root}"))?;
    let count = |sql: &str| -> Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
            .with_context(|| format!("lecture de {root}"))
    };
    // **En SQL, et pas par `Store::full_accounts`**, qui refuse tout dès qu'un compte est
    // incohérent — le corpus en a un.
    let accounts = count("SELECT COUNT(*) FROM accounts WHERE kind <> 'mbox' AND enabled <> 0")?;
    anyhow::ensure!(
        accounts == 0,
        "{accounts} compte(s) à serveur actif(s) dans {root} : l'application lancée par ce banc \
         s'y connecterait. Travaillez sur une réplique sous target/, comptes désactivés \
         (`UPDATE accounts SET enabled = 0 WHERE kind <> 'mbox'`)"
    );
    // Les états douteux n'y sont pas : aucun facteur ne les remet.
    let waiting = count("SELECT COUNT(*) FROM outbox WHERE state IN ('queued', 'sending')")?;
    anyhow::ensure!(
        waiting == 0,
        "{waiting} message(s) en file dans {root} : l'application lancée par ce banc les \
         enverrait. Travaillez sur une réplique sous target/ dont la file est vide"
    );
    Ok(())
}

/// Refuse un store où des messages attendent l'index (`index`) ou leurs vecteurs (`vectors`), et
/// dit où en est la lecture des PDF — un état d'avant, d'après, ou à moitié lu.
///
/// # Errors
///
/// Si une passe manque.
pub(crate) fn settled(store: &Store, index: bool, vectors: bool) -> Result<()> {
    let unindexed = store.unindexed_total()?;
    let unvectorised = store.unvectorised_total()?;
    anyhow::ensure!(
        !index || unindexed == 0,
        "{unindexed} messages attendent l'index plein texte — un texte de PDF lu, un import — : le \
         relevé mesurerait d'anciens documents. Lancez la mise à jour de l'index d'abord"
    );
    anyhow::ensure!(
        !vectors || unvectorised == 0,
        "{unvectorised} messages attendent leur vecteur : le relevé mesurerait d'anciens vecteurs. \
         Lancez `mail vectors` d'abord"
    );
    let unscanned = store.unscanned_total()?;
    let messages = store.message_count()?;
    let read: u64 = store.pdf_counts()?.iter().map(|(_, count)| count).sum();
    println!(
        "État des PDF      {}",
        if unscanned == messages && read == 0 {
            "aucun lu — un état d'avant".to_owned()
        } else if unscanned == 0 {
            format!("tous lus — {read} pièces rangées")
        } else {
            format!("à moitié : {unscanned} messages sur {messages} restent à lire")
        }
    );
    Ok(())
}

/// Une durée assez longue pour qu'un démon lancé par un banc ne démarre jamais sa passe de fond —
/// ni les vecteurs, ni la lecture des PDF — pendant la mesure : un jour, en millisecondes.
pub(crate) const NO_BACKGROUND_MS: &str = "86400000";

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;

    fn store_at(dir: &std::path::Path, version: u32) -> Utf8PathBuf {
        let root = Utf8PathBuf::from_path_buf(dir.to_path_buf()).unwrap();
        let connection =
            rusqlite::Connection::open(root.join("index.sqlite").as_std_path()).unwrap();
        connection.execute_batch("CREATE TABLE t(x)").unwrap();
        connection
            .pragma_update(None, "user_version", version)
            .unwrap();
        root
    }

    /// Un store ancien hors de `target/` est refusé — le corpus, dans son état du 2026-10-20 —, et
    /// la lecture de son en-tête ne crée aucun fichier à côté.
    #[test]
    fn an_old_store_outside_target_is_refused_without_touching_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = store_at(dir.path(), 15);
        let before: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
        let refused = unmigrated(&root).unwrap_err().to_string();
        assert!(refused.contains("du schéma 15"), "{refused}");
        assert!(open_store(&root).is_err());
        let after: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(before.len(), after.len(), "le refus a écrit quelque chose");
    }

    /// Un store à jour, avec un compte IMAP actif ou non, et un message en file ou non.
    fn store_with(dir: &std::path::Path, live: bool, waiting: bool) -> Utf8PathBuf {
        let root = Utf8PathBuf::from_path_buf(dir.to_path_buf()).unwrap();
        let store = Store::open(&root).unwrap();
        let account = {
            let writer = store.writer().unwrap();
            let account = writer
                .upsert_imap_account(
                    "essai",
                    &mailcore::Server {
                        host: "imap.exemple.invalid".to_owned(),
                        port: 993,
                        username: "marie@exemple.fr".to_owned(),
                        auth: mailcore::AuthKind::Password,
                        security: mailcore::Security::Tls,
                    },
                )
                .unwrap();
            writer.commit().unwrap();
            account
        };
        if waiting {
            let address = |it| mailsmtp::compose::Address::parse(it, None).unwrap();
            let draft = mailsmtp::compose::Draft::new(
                address("marie@exemple.fr"),
                vec![address("jean@exemple.invalid")],
                "essai",
                "corps",
            );
            mailsmtp::queue::stage(&store, account, &draft, 0, 0).unwrap();
        }
        if !live {
            rusqlite::Connection::open(root.join("index.sqlite").as_std_path())
                .unwrap()
                .execute("UPDATE accounts SET enabled = 0", [])
                .unwrap();
        }
        root
    }

    /// Chaque banc qui lance un service sur un store donné refuse avant de lancer quoi que ce soit.
    ///
    /// `--no-build` est posé pour l'essai lui-même : sans le garde, un banc s'arrête sur
    /// l'exécutable absent au lieu d'ouvrir une fenêtre.
    #[test]
    fn no_bench_launches_a_service_on_a_store_that_could_talk() {
        crate::ui::set_skip_build(true);
        for (live, waiting, why) in [
            (true, false, "compte(s) à serveur"),
            (false, true, "message(s) en file"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = store_with(dir.path(), live, waiting);
            for bench in ["startup", "scroll", "open", "startup-remote", "offline"] {
                let refused = crate::ui::measure(&root, crate::ui::Shell::Egui, bench, 1, None)
                    .unwrap_err()
                    .to_string();
                assert!(refused.contains(why), "{bench} : {refused}");
            }
            let refused = crate::api::spawn(&root).err().unwrap().to_string();
            assert!(refused.contains(why), "maild : {refused}");
        }
    }

    /// Le contrôle inverse : un store muet passe — comptes désactivés, file vide.
    #[test]
    fn a_silent_store_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        silent(&store_with(dir.path(), false, false)).unwrap();
    }

    /// Les contrôles inverses : un store à jour, un store neuf, une réplique sous `target/`
    /// s'ouvrent.
    #[test]
    fn a_current_store_a_new_store_and_a_replica_are_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let current = store_at(dir.path(), mailcore::store::migrations::SCHEMA_VERSION);
        unmigrated(&current).unwrap();
        let empty = tempfile::tempdir().unwrap();
        unmigrated(Utf8Path::from_path(empty.path()).unwrap()).unwrap();
        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("target")
            .join("guard-test");
        std::fs::create_dir_all(&target).unwrap();
        let replica = tempfile::tempdir_in(&target).unwrap();
        let old = store_at(replica.path(), 15);
        unmigrated(&old).unwrap();
    }
}
