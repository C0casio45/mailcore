//! Passer un index à la forme d'aujourd'hui, **sans jamais cesser de répondre**.
//!
//! tantivy n'ajoute pas de champ à un index : un index écrit avant les champs tolérants se refait.
//! Il est refait **à côté** — `search-neuf/` —, depuis les blobs, pendant que l'ancien répond. Une
//! fois complet, ses segments sont copiés dans `search/` et son `meta.json` y prend la place de
//! l'ancien : le même remplacement atomique qu'une validation ordinaire.
//!
//! ## Pourquoi pas un échange de répertoires
//!
//! Sous Windows, un répertoire dont un fichier est projeté en mémoire ne se renomme pas, et le
//! chercheur de la coquille comme celui d'un serveur MCP en projettent. Ici rien n'est retiré de
//! sous eux : les anciens segments restent jusqu'au ramassage de tantivy, et un lecteur déjà ouvert
//! suit le nouveau `meta.json` par son veilleur — ses champs ont gardé leur numéro
//! ([`super::schema::build`]).
//!
//! ## Les drapeaux de SQLite ne bougent pas
//!
//! Le verrou d'écriture de l'ancien index est tenu du début à la fin : personne ne peut donc y
//! ajouter un message ni le marquer indexé entre-temps. Tout message marqué au début est dans le
//! nouvel index ; un message arrivé pendant n'est pas marqué, et la mise à jour suivante le prend.
//!
//! Une coupure à n'importe quel moment laisse l'ancien index en service. Les segments déjà copiés
//! sont inscrits au registre de tantivy, qui les ramasse à la validation suivante.

use std::io::Write;
use std::path::Path;

use camino::Utf8Path;
use mail_parser::MessageParser;
use tantivy::directory::{Directory, INDEX_WRITER_LOCK, TerminatingWrite};
use tantivy::{Index, IndexWriter, TantivyError};

use crate::error::Result;
use crate::index::writer::{IndexStats, WRITER_HEAP, index_one, open_or_create, open_or_create_in};
use crate::progress::Progress;
use crate::store::Store;

/// Le répertoire de construction, à côté de `search/`.
const ASIDE: &str = "search-neuf";

/// Refait l'index s'il est d'une forme ancienne. `None` si rien n'était à faire, ou si l'annulation
/// l'a arrêté : l'ancien index est alors intact.
///
/// # Errors
///
/// [`crate::Error::Tantivy`] si l'index est illisible — le réparer est le travail de
/// [`super::rebuild`] — ou si un autre processus y écrit ; [`crate::Error::Io`] si la place manque.
/// Dans tous les cas l'ancien index reste en service.
pub fn upgrade(store: &Store, progress: &Progress) -> Result<Option<IndexStats>> {
    let (index, fields) = open_or_create(store)?;
    if fields.tolerant.is_some() {
        return Ok(None);
    }
    let lock = index
        .directory()
        .acquire_lock(&INDEX_WRITER_LOCK)
        .map_err(|error| TantivyError::LockFailure(error, None))?;
    // Relu **sous le verrou** : un autre processus a pu le faire pendant qu'on l'attendait.
    let (index, fields) = open_or_create(store)?;
    if fields.tolerant.is_some() {
        return Ok(None);
    }

    let aside = store.root().join(ASIDE);
    clear(&aside)?;
    let started = std::time::Instant::now();
    let built = build(store, &aside, progress);
    let outcome = match built {
        Ok(Some(stats)) => publish(&aside, &index).map(|()| Some(stats)),
        other => other,
    };
    drop(index);
    drop(lock);
    // Raté, il sera vidé au prochain essai : ce n'est pas une raison d'échouer.
    if let Err(error) = clear(&aside) {
        tracing::warn!(%error, "répertoire de construction de l'index non retiré");
    }
    if let Ok(Some(stats)) = &outcome {
        sweep(store);
        tracing::info!(
            indexed = stats.indexed,
            ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "index passé à la forme tolérante"
        );
    }
    outcome
}

/// Écrit l'index complet dans `aside`. Une seule validation : rien ne le lit avant la fin.
fn build(store: &Store, aside: &Utf8Path, progress: &Progress) -> Result<Option<IndexStats>> {
    let (index, fields) = open_or_create_in(aside)?;
    let rows = store.all_for_indexing()?;
    progress.set_total(rows.len() as u64);
    let mut writer: IndexWriter = index.writer(WRITER_HEAP)?;
    let mut stats = IndexStats::default();
    let parser = MessageParser::default();
    let mut text = String::with_capacity(64 * 1024);
    for row in &rows {
        if progress.is_cancelled() {
            tracing::info!("passage de l'index à la nouvelle forme interrompu");
            return Ok(None);
        }
        index_one(store, &writer, fields, &parser, row, &mut text, &mut stats)?;
        progress.advance(1);
    }
    writer.commit()?;
    writer.wait_merging_threads()?;
    Ok(Some(stats))
}

/// Met les segments de `aside` dans l'index en service, puis son `meta.json` à la place de l'ancien.
///
/// Par le répertoire géré de tantivy des deux côtés : il retire et remet le pied de contrôle de
/// chaque fichier, et inscrit les nouveaux à son registre, sans quoi ils ne seraient jamais ramassés.
fn publish(aside: &Utf8Path, index: &Index) -> Result<()> {
    let meta = Path::new("meta.json");
    let (built, _) = open_or_create_in(aside)?;
    let (from, to) = (built.directory(), index.directory());
    for segment in built.searchable_segment_metas()? {
        for file in segment.list_files() {
            if !from.exists(&file).map_err(TantivyError::from)? {
                continue;
            }
            let bytes = from
                .open_read(&file)
                .map_err(TantivyError::from)?
                .read_bytes()
                .map_err(TantivyError::from)?;
            let mut copy = to.open_write(&file).map_err(TantivyError::from)?;
            copy.write_all(&bytes).map_err(TantivyError::from)?;
            copy.terminate().map_err(TantivyError::from)?;
        }
    }
    to.sync_directory().map_err(TantivyError::from)?;
    let written = from.atomic_read(meta).map_err(TantivyError::from)?;
    // Tout ce qui précède est invisible ; ceci est l'échange.
    to.atomic_write(meta, &written)
        .map_err(TantivyError::from)?;
    to.sync_directory().map_err(TantivyError::from)?;
    Ok(())
}

/// Retire les anciens segments. Au mieux : ceux qu'un lecteur projette encore sous Windows restent
/// au registre, et partent à une validation suivante.
fn sweep(store: &Store) {
    let swept = open_or_create(store).and_then(|(index, _)| {
        let writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000)?;
        writer.garbage_collect_files().wait()?;
        Ok(())
    });
    if let Err(error) = swept {
        tracing::debug!(%error, "anciens segments de l'index non ramassés");
    }
}

fn clear(dir: &Utf8Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(source) if source.kind() != std::io::ErrorKind::NotFound => Err(crate::Error::Io {
            path: dir.to_owned(),
            source,
        }),
        _ => Ok(()),
    }
}

/// Crée dans `dir` un index de la forme d'avant — pour les tests du passage et le banc.
///
/// # Errors
///
/// [`crate::Error::Tantivy`] s'il existe déjà, [`crate::Error::Io`] si `dir` ne se crée pas.
#[doc(hidden)]
pub fn create_former_in(dir: &Utf8Path) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|source| crate::Error::Io {
        path: dir.to_owned(),
        source,
    })?;
    let (schema, _) = super::schema::build_former();
    Index::create_in_dir(dir.as_std_path(), schema)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::index::{self, Order, Searcher, open_existing_in};
    use crate::model::{FolderKind, MessageFlags, MessageId};
    use crate::store::write::NewMessage;
    use crate::{Mailbox, SearchState};

    /// Un store et son index, de la forme d'avant ou d'aujourd'hui.
    fn store(former: bool) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        if former {
            create_former_in(&store.search_dir()).unwrap();
        }
        (dir, store)
    }

    fn add(store: &Store, from: &str, subject: &str, body: &str) -> MessageId {
        let date = i64::try_from(store.message_count().unwrap()).unwrap();
        let raw = format!(
            "From: x@exemple.invalid\r\nTo: moi@exemple.invalid\r\nMessage-ID: <{date}@x>\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n"
        );
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("import", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: None,
                date,
                from_addr: "x@exemple.invalid",
                from_name: Some(from),
                subject,
                size: raw.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(id, folder, date, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        id
    }

    fn found(store: &Store, query: &str) -> Vec<MessageId> {
        let (index, _) = open_or_create(store).unwrap();
        let hits = Searcher::open(&index).unwrap().search(query, 50).unwrap();
        hits.into_iter().map(|hit| hit.id).collect()
    }

    fn files(dir: &Utf8Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| {
                let name = entry.file_name().into_string().unwrap();
                (name, std::fs::read(entry.path()).unwrap_or_default())
            })
            .collect()
    }

    #[test]
    fn a_former_index_answers_as_before_then_tolerates() {
        let (_dir, store) = store(true);
        let bill = add(&store, "Éloïse", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();
        assert_eq!(found(&store, "facture"), [bill]);
        assert!(
            found(&store, "eloise").is_empty(),
            "l'index d'avant est exact"
        );

        // Ouverts avant : un lecteur d'un autre processus, qui suivra par son veilleur.
        let (former, _) = open_existing_in(&store.search_dir()).unwrap();
        let reader = former.reader().unwrap();

        // Un message arrivé et pas encore indexé : le passage ne le marque pas, et la mise à jour
        // qui suit n'en fait pas un doublon.
        let late = add(&store, "Karim", "Autre facture", "à venir");
        let stats = upgrade(&store, &Progress::new()).unwrap().unwrap();
        assert_eq!(stats.indexed, 2);
        assert_eq!(store.unindexed_total().unwrap(), 1);
        index::update(&store, &Progress::new()).unwrap();
        assert_eq!(found(&store, "eloise"), [bill]);
        let mut both = found(&store, "factures");
        both.sort();
        assert_eq!(both, [bill, late]);

        reader.reload().unwrap();
        assert_eq!(reader.searcher().num_docs(), 2);
        let old = Searcher::open(&former).unwrap();
        assert_eq!(old.search("facture", 10).unwrap().len(), 2);
        assert!(old.search("eloise", 10).unwrap().is_empty());

        assert!(!store.root().join(ASIDE).exists());
        assert_eq!(upgrade(&store, &Progress::new()).unwrap(), None);
    }

    #[test]
    fn the_segments_put_in_place_are_swept_like_any_other() {
        // Copiés à côté du registre de tantivy, ils resteraient sur le disque pour toujours.
        let (_dir, store) = store(true);
        for number in 0..4 {
            add(&store, "Luc", &format!("Courrier {number}"), "bonjour");
            index::update(&store, &Progress::new()).unwrap();
        }
        upgrade(&store, &Progress::new()).unwrap().unwrap();
        index::rebuild(&store, &Progress::new()).unwrap();
        let (index, _) = open_or_create(&store).unwrap();
        let living = index.searchable_segment_metas().unwrap().len();
        let written = files(&store.search_dir());
        let terms = written.keys().filter(|name| name.ends_with(".term"));
        assert_eq!(terms.count(), living);
    }

    #[test]
    fn an_interrupted_or_refused_upgrade_leaves_the_former_index() {
        let (_dir, store) = store(true);
        let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();

        let progress = Progress::new();
        progress.cancel();
        assert_eq!(upgrade(&store, &progress).unwrap(), None);
        assert_eq!(found(&store, "facture"), [bill]);

        // Un autre processus écrit dans l'index.
        let (index, _) = open_or_create(&store).unwrap();
        let held = index.directory().acquire_lock(&INDEX_WRITER_LOCK).unwrap();
        assert!(upgrade(&store, &Progress::new()).is_err());
        drop(held);
        assert_eq!(found(&store, "facture"), [bill]);
        assert_eq!(store.unindexed_total().unwrap(), 0);

        // Le contrôle : le verrou rendu, il passe.
        assert!(upgrade(&store, &Progress::new()).unwrap().is_some());
        assert_eq!(found(&store, "factures"), [bill]);
    }

    #[test]
    fn a_rebuild_brings_a_former_index_up_to_date() {
        let (_dir, store) = store(true);
        let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
        index::rebuild(&store, &Progress::new()).unwrap();
        assert_eq!(found(&store, "factures"), [bill]);
        assert_eq!(store.unindexed_total().unwrap(), 0);
    }

    #[test]
    fn an_index_nobody_can_read_is_neither_erased_nor_fatal() {
        let garbage = |dir: &Utf8Path| std::fs::write(dir.join("meta.json"), "{").unwrap();
        let foreign = |dir: &Utf8Path| {
            std::fs::remove_dir_all(dir).unwrap();
            std::fs::create_dir_all(dir).unwrap();
            let mut builder = tantivy::schema::Schema::builder();
            builder.add_text_field("autre", tantivy::schema::TEXT);
            Index::create_in_dir(dir.as_std_path(), builder.build()).unwrap();
        };
        for spoil in [&garbage as &dyn Fn(&Utf8Path), &foreign] {
            let (_dir, store) = store(true);
            let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
            index::update(&store, &Progress::new()).unwrap();
            let dir = store.search_dir();
            spoil(&dir);
            let before = files(&dir);

            assert!(upgrade(&store, &Progress::new()).is_err());
            let mailbox = Mailbox::open(store.root()).unwrap();
            assert_eq!(mailbox.search_state(), SearchState::Absent);
            assert!(!mailbox.search_upgrading());
            assert!(mailbox.item(bill).unwrap().is_some());
            assert_eq!(files(&dir), before, "rien n'est effacé sans le demander");

            index::rebuild(&store, &Progress::new()).unwrap();
            assert_eq!(found(&store, "factures"), [bill]);
        }
    }

    #[test]
    fn an_index_with_other_roots_refuses_new_mail_then_is_rebuilt() {
        let (_dir, store) = store(false);
        let dir = store.search_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let ours = serde_json::to_string(&index::schema::build().0).unwrap();
        let theirs = ours.replace(index::tolerant::STEMMED, "mailcore-racine-99");
        assert_ne!(ours, theirs);
        let schema: tantivy::schema::Schema = serde_json::from_str(&theirs).unwrap();
        Index::create_in_dir(dir.as_std_path(), schema).unwrap();

        let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
        // Qui ne connaît pas l'analyseur d'un index ne sait pas y écrire — c'est aussi le sort d'un
        // binaire d'avant devant un index d'aujourd'hui. Le message n'est pas marqué pour autant.
        assert!(index::update(&store, &Progress::new()).is_err());
        assert_eq!(store.unindexed_total().unwrap(), 1);
        assert!(found(&store, "facture").is_empty());
        upgrade(&store, &Progress::new()).unwrap().unwrap();
        assert_eq!(found(&store, "factures"), [bill]);
    }

    #[test]
    fn every_word_in_any_form_comes_before_one_of_them_repeated() {
        let (_dir, store) = store(false);
        let loud = add(
            &store,
            "Luc",
            "Vos factures sont disponibles",
            "Vos factures du mois, toutes vos factures.",
        );
        let both = add(
            &store,
            "Luc",
            "Ci-joint",
            "La facture du ramoneur est jointe.",
        );
        let typed = add(
            &store,
            "Luc",
            "Archives",
            "Les factures de l'ancien ramoneur, rangées au grenier avec le reste des papiers.",
        );
        index::update(&store, &Progress::new()).unwrap();
        let (index, _) = open_or_create(&store).unwrap();
        let searcher = Searcher::open(&index).unwrap();
        let hits = searcher.search("factures ramoneur", 10).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [typed, both, loud]
        );
        assert!(hits.is_sorted_by(|a, b| a.score >= b.score), "{hits:?}");
        // Une limite qui tombe au milieu d'un étage ne change pas l'ordre.
        let two = searcher.search("factures ramoneur", 2).unwrap();
        assert_eq!(
            two.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [typed, both]
        );
    }

    #[test]
    fn the_typed_word_comes_first_however_loud_its_variants_are() {
        let (_dir, store) = store(false);
        let long = "Après un hiver long, nous avons compté les cadres, nourri les plus faibles, et \
                    une seule ruche n'a pas passé la saison, ce qui est peu.";
        let typed = add(&store, "Luc", "Nouvelles", long);
        let loud = add(
            &store,
            "Luc",
            "Ruches ruches ruches",
            "ruches ruches ruches",
        );
        index::update(&store, &Progress::new()).unwrap();
        let (index, _) = open_or_create(&store).unwrap();
        let searcher = Searcher::open(&index).unwrap();
        let hits = searcher.search("ruche", 10).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
            [typed, loud]
        );
        assert!(hits[0].score >= hits[1].score, "le score dit l'ordre");
        assert_eq!(searcher.search("ruche", 1).unwrap().len(), 1);
        assert!(searcher.search("ruche", 0).unwrap().is_empty());

        // Et ce qui se veut exact le reste.
        for exact in ["\"ruche\"", "subject:ruche OR body:ruche"] {
            let hits = searcher.search(exact, 10).unwrap();
            assert_eq!(
                hits.iter().map(|hit| hit.id).collect::<Vec<_>>(),
                [typed],
                "{exact}"
            );
        }
    }

    #[test]
    fn by_date_every_word_is_wanted_and_the_newest_comes_first() {
        let (_dir, store) = store(false);
        let old = add(&store, "Luc", "Facture", "du plombier");
        let variant = add(&store, "Luc", "Les factures", "des plombiers");
        let half = add(&store, "Luc", "Facture", "du gaz");
        index::update(&store, &Progress::new()).unwrap();
        let (index, _) = open_or_create(&store).unwrap();
        let searcher = Searcher::open(&index).unwrap();
        let ids = |query: &str, limit: usize, order: Order| -> Vec<MessageId> {
            let hits = searcher.search_by(query, limit, order).unwrap();
            hits.into_iter().map(|hit| hit.id).collect()
        };
        assert_eq!(ids("facture plombier", 10, Order::Date), [variant, old]);
        assert_eq!(ids("facture plombier", 1, Order::Date), [variant]);
        assert_eq!(ids("subject:facture", 10, Order::Date), [half, old]);
        // Le contrôle : par pertinence, l'exact d'abord, et le mot isolé sort aussi.
        assert_eq!(ids("facture plombier", 10, Order::Relevance)[0], old);
        assert_eq!(ids("facture plombier", 10, Order::Relevance).len(), 3);
    }
}
