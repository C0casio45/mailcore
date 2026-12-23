//! Construire l'index d'aujourd'hui à côté de celui d'avant, **sans retenir personne**.
//!
//! tantivy n'ajoute pas de champ à un index : un index écrit avant les champs tolérants se refait,
//! depuis les blobs, dans son propre répertoire ([`super::place`]). L'ancien répond et reçoit le
//! courrier pendant ce temps.
//!
//! ## Le travail long est hors de la file des tâches
//!
//! [`advance`] ne fait que **lire** SQLite et n'écrit que dans l'index neuf, que personne d'autre ne
//! lit. Il n'a donc pas à passer par la file, où une moisson attendrait derrière lui des minutes ; il
//! s'arrête au contraire entre deux messages dès qu'une tâche tourne ([`Pace::busy`]). Seule la fin,
//! [`finish`], est une tâche : elle reprend les derniers messages et met l'index en service sous le
//! verrou d'écriture de l'ancien, pour qu'aucune passe n'écrive entre les deux.
//!
//! ## Où on en est se lit dans l'index
//!
//! Chaque document porte une empreinte du message et de la révision de ses pièces
//! ([`super::schema::stamp`]). Ce qui manque est la différence avec le store : un message arrivé, un
//! PDF lu, un message effacé se voient tous de la même façon, sans second registre qui puisse
//! contredire le premier. Une coupure ne perd que ce qui n'était pas validé, [`COMMIT_EVERY`] au plus.
//!
//! La même différence sert **au retour** : un programme d'avant, relancé entre-temps, a marqué du
//! courrier « indexé » en ne l'écrivant que chez lui. [`wanted`] le voit au démarrage.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use camino::Utf8Path;
use tantivy::directory::{Directory, INDEX_WRITER_LOCK};
use tantivy::merge_policy::NoMergePolicy;
use tantivy::{Index, ReloadPolicy, TantivyError, Term};

use crate::error::Result;
use crate::index::place::{Building, Place, wipe};
use crate::index::schema::Fields;
use crate::index::writer::{IndexStats, Sink, index_one, open_or_create_in, unreadable};
use crate::model::MessageId;
use crate::progress::Progress;
use crate::store::Store;

/// Le travail perdu au plus par une coupure.
const COMMIT_EVERY: Duration = Duration::from_secs(10);

/// Ce que la passe laisse à [`finish`] : une poignée de messages, que la file fait en un instant.
const TAIL: usize = 50;

/// Au-delà, [`finish`] rend la main : la file n'attend pas un arriéré.
const LAST: usize = 200;

/// Combien de fois une même passe reprend un message.
const TRIES: u8 = 3;

/// La mémoire de l'écrivain. Un seul fil et peu de mémoire : cette passe tourne à côté du reste.
const HEAP: usize = 50 * 1024 * 1024;

/// La place exigée en plus de ce que l'index demande.
const SPARE: u64 = 100 * 1024 * 1024;

/// Ce qui règle le pas d'[`advance`].
#[allow(missing_debug_implementations)]
pub struct Pace<'a> {
    /// Une tâche tourne ou attend : la passe la laisse passer.
    pub busy: &'a dyn Fn() -> bool,
    /// Le programme s'arrête.
    pub stop: &'a dyn Fn() -> bool,
    /// La place libre du disque qui porte ce répertoire.
    pub free: &'a dyn Fn(&Utf8Path) -> std::io::Result<u64>,
}

/// La place libre du disque qui porte `dir`.
///
/// # Errors
///
/// Celle du système.
pub fn free_space(dir: &Utf8Path) -> std::io::Result<u64> {
    fs4::available_space(dir.as_std_path())
}

/// Comment [`advance`] s'est arrêté.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    /// Il ne reste que la fin, à demander à [`finish`].
    Ready,
    /// Arrêté en route ; ce qui est fait est gardé.
    Interrupted,
    /// Un autre programme le construit : revenir plus tard.
    Busy,
    /// Pas commencé : le disque n'a pas la place.
    NoRoom {
        /// Ce qu'il faudrait, en octets.
        needed: u64,
        /// Ce qui est libre.
        free: u64,
    },
}

/// Vrai si l'index d'aujourd'hui est à construire, à finir, ou **à rattraper** après qu'un programme
/// d'avant a servi ce store. Dans ce dernier cas le témoin est reposé, et l'ancien index répond.
///
/// Relit les identifiants de tout le store : à demander une fois par démarrage, hors du chemin de la
/// première image.
///
/// # Errors
///
/// [`crate::Error::Tantivy`] ou [`crate::Error::Sqlite`] si l'un des deux est illisible.
pub fn wanted(store: &Store) -> Result<bool> {
    // Un lecteur n'écrit rien, même à côté.
    if store.is_reader() {
        return Ok(false);
    }
    let place = Place::of(store);
    if !place.ready() {
        return Ok(true);
    }
    // Sans index d'avant, aucun programme d'avant n'est passé.
    if place.former.is_none() {
        return Ok(false);
    }
    let (index, fields) = open_or_create_in(&place.current)?;
    let behind = Gap::read(store, &index, fields)?
        .missing
        .into_iter()
        // Pas encore marqué : la mise à jour ordinaire le prendra, dans les deux.
        .filter(|it| it.marked);
    for it in behind {
        // Un message sans contenu n'a de document nulle part.
        if let Some(row) = store.index_row(it.id)?
            && store.blobs().contains(row.blob)?
        {
            // Tenu, le verrou dit qu'un autre programme s'en occupe déjà.
            if let Some(building) = Building::take(store)? {
                building.mark()?;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// Un message que l'index n'a pas, ou plus tel qu'il est.
struct Missing {
    id: MessageId,
    marked: bool,
}

/// Ce qui sépare un index du store.
struct Gap {
    missing: Vec<Missing>,
    /// Les documents dont le message n'existe plus.
    extra: Vec<i64>,
}

impl Gap {
    fn read(store: &Store, index: &Index, fields: Fields) -> Result<Self> {
        let mut held: HashMap<i64, i64> = HashMap::new();
        if fields.stamp.is_some() {
            // Sans veilleur : voir `writer::document_count`.
            let reader: tantivy::IndexReader = index
                .reader_builder()
                .reload_policy(ReloadPolicy::Manual)
                .try_into()?;
            for segment in reader.searcher().segment_readers() {
                let ids = segment.fast_fields().i64("id")?;
                let stamps = segment.fast_fields().i64(super::schema::STAMP)?;
                for doc in segment.doc_ids_alive() {
                    if let (Some(id), Some(stamp)) = (ids.first(doc), stamps.first(doc)) {
                        held.insert(id, stamp);
                    }
                }
            }
        }
        let mut missing = Vec::new();
        for (id, stamp, marked) in store.index_stamps()? {
            if held.remove(&id.0) != Some(stamp) {
                missing.push(Missing { id, marked });
            }
        }
        Ok(Self {
            missing,
            extra: held.into_keys().collect(),
        })
    }
}

/// Ce que la passe demande au disque : l'index neuf pèse au plus une fois et demie l'ancien, et une
/// fusion l'écrit deux fois.
fn needed(former: u64, built: u64) -> u64 {
    (former * 3 + SPARE).saturating_sub(built)
}

fn size_of(dir: &Utf8Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .filter_map(|entry| entry.ok()?.metadata().ok())
            .map(|meta| meta.len())
            .sum()
    })
}

/// Avance l'index d'aujourd'hui, message par message, en laissant passer tout le reste.
///
/// Reprend où la fois précédente s'est arrêtée. N'écrit ni dans SQLite, ni dans l'index d'avant.
///
/// # Errors
///
/// [`crate::Error::Tantivy`] si l'index neuf ne s'écrit pas, ou si un autre processus l'écrit. Ce qui
/// était validé est gardé, et l'ancien index n'est pas touché.
pub fn advance(store: &Store, progress: &Progress, pace: &Pace<'_>) -> Result<Pass> {
    let Some(building) = Building::take(store)? else {
        return Ok(Pass::Busy);
    };
    let place = &building.place;
    if place.ready() {
        return Ok(Pass::Ready);
    }
    let needed = needed(
        place.former.as_deref().map_or(0, size_of),
        size_of(&place.current),
    );
    match (pace.free)(store.root()) {
        Ok(free) if free < needed => return Ok(Pass::NoRoom { needed, free }),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "place libre inconnue : la passe est tentée"),
    }

    let (index, fields) = building.open()?;
    let mut sink = Sink::new(index.writer_with_num_threads(1, HEAP)?, fields);
    let mut stats = IndexStats::default();
    let mut text = String::with_capacity(64 * 1024);
    // **Ce qui borne la passe** : un message sans contenu n'aura jamais de document, et un message
    // qui paraîtrait toujours en retard ne la ferait pas tourner pour toujours.
    let mut tried: HashMap<MessageId, u8> = HashMap::new();
    let mut last = Instant::now();
    loop {
        let mut gap = Gap::read(store, &index, fields)?;
        gap.missing
            .retain(|it| tried.get(&it.id).is_none_or(|&times| times < TRIES));
        if gap.missing.len() <= TAIL {
            break;
        }
        progress.set_total(progress.done() + gap.missing.len() as u64);
        for it in &gap.missing {
            while (pace.busy)() && !(pace.stop)() {
                std::thread::sleep(Duration::from_millis(50));
            }
            if (pace.stop)() {
                sink.writer.set_merge_policy(Box::new(NoMergePolicy));
                sink.writer.commit()?;
                sink.writer.wait_merging_threads()?;
                tracing::info!(faits = stats.indexed, "construction de l'index interrompue");
                return Ok(Pass::Interrupted);
            }
            // Effacé depuis la lecture de l'écart.
            if let Some(row) = store.index_row(it.id)? {
                index_one(
                    store,
                    std::slice::from_mut(&mut sink),
                    &row,
                    &mut text,
                    &mut stats,
                )?;
            }
            *tried.entry(it.id).or_default() += 1;
            progress.advance(1);
            if last.elapsed() >= COMMIT_EVERY {
                sink.writer.commit()?;
                last = Instant::now();
            }
        }
        sink.writer.commit()?;
        last = Instant::now();
    }
    // Ici, et pas dans la file : fusionner peut prendre plusieurs secondes.
    sink.writer.wait_merging_threads()?;
    Ok(Pass::Ready)
}

/// Reprend les derniers messages et met l'index en service. Rend faux s'il en reste trop, ou si on
/// l'annule : [`advance`] est à relancer.
///
/// À appeler **depuis la file des tâches**. Le verrou d'écriture de l'ancien index est tenu jusqu'au
/// bout : une passe d'un autre processus, qui marquerait un message sans l'écrire dans l'index neuf,
/// attend ou échoue.
///
/// # Errors
///
/// Celles d'[`advance`]. L'ancien index reste alors en service.
pub fn finish(store: &Store, progress: &Progress) -> Result<bool> {
    let Some(building) = Building::take(store)? else {
        return Ok(false);
    };
    let place = &building.place;
    if place.ready() {
        return Ok(true);
    }
    let _held = match &place.former {
        Some(dir) => match open_or_create_in(dir) {
            Ok((former, _)) => Some(
                former
                    .directory()
                    .acquire_lock(&INDEX_WRITER_LOCK)
                    .map_err(|error| TantivyError::LockFailure(error, None))?,
            ),
            // Illisible, personne n'y écrit.
            Err(error) if unreadable(&error) => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let (index, fields) = building.open()?;
    let mut sink = Sink::new(index.writer_with_num_threads(1, HEAP)?, fields);
    sink.writer.set_merge_policy(Box::new(NoMergePolicy));
    let gap = Gap::read(store, &index, fields)?;
    let mut stats = IndexStats::default();
    let mut text = String::new();
    for it in &gap.missing {
        if progress.is_cancelled() || stats.indexed as usize > LAST {
            sink.writer.commit()?;
            sink.writer.wait_merging_threads()?;
            return Ok(false);
        }
        if let Some(row) = store.index_row(it.id)? {
            index_one(
                store,
                std::slice::from_mut(&mut sink),
                &row,
                &mut text,
                &mut stats,
            )?;
        }
    }
    for id in &gap.extra {
        sink.writer
            .delete_term(Term::from_field_i64(fields.id, *id));
    }
    sink.writer.commit()?;
    sink.writer.wait_merging_threads()?;
    building.unmark()?;
    tracing::info!(derniers = stats.indexed, "index tolérant en service");
    Ok(true)
}

/// Construit l'index d'aujourd'hui d'une traite — pour qui n'a personne à laisser passer : un essai,
/// un banc. Rend faux s'il n'y avait rien à faire, ou si on l'a annulé.
///
/// # Errors
///
/// Celles d'[`advance`], et [`crate::Error::Io`] si la place manque. Rend faux aussi si un autre
/// programme le construit.
pub fn upgrade(store: &Store, progress: &Progress) -> Result<bool> {
    if !wanted(store)? {
        return Ok(false);
    }
    let stop = || progress.is_cancelled();
    let pace = Pace {
        busy: &|| false,
        stop: &stop,
        free: &free_space,
    };
    loop {
        match advance(store, progress, &pace)? {
            Pass::Ready if finish(store, progress)? => return Ok(true),
            Pass::Ready if !progress.is_cancelled() => {}
            Pass::Ready | Pass::Interrupted | Pass::Busy => return Ok(false),
            Pass::NoRoom { .. } => {
                return Err(crate::Error::Io {
                    path: store.search_dir(),
                    source: std::io::ErrorKind::StorageFull.into(),
                });
            }
        }
    }
}

/// Crée dans `dir` un index de la forme d'avant : pour réparer celui d'un store, pour les tests et
/// pour le banc.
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

/// Ouvre l'index d'avant pour une reconstruction ; illisible, il est recréé **de la même forme**,
/// celle que son programme sait écrire.
pub(super) fn open_former_or_reset(dir: &Utf8Path) -> Result<(Index, Fields)> {
    match open_or_create_in(dir) {
        Err(error) if unreadable(&error) => {
            tracing::warn!(?error, "index d'avant illisible : refait à neuf");
            wipe(dir)?;
            create_former_in(dir)?;
            open_or_create_in(dir)
        }
        opened => opened,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use super::*;
    use crate::attachtext::PdfState;
    use crate::index::{self, Order, Searcher, open_existing_in, open_or_create};
    use crate::model::{FolderKind, MessageFlags, MessageId};
    use crate::store::pdfs::PdfRecord;
    use crate::store::write::NewMessage;
    use crate::{Mailbox, SearchState};

    /// Un store et son index, de la forme d'avant ou d'aujourd'hui.
    fn store(former: bool) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        if former {
            create_former_in(&store.former_search_dir()).unwrap();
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

    /// Ce que l'index d'un programme d'avant répond, quel que soit celui qui sert.
    fn found_by_former(store: &Store, query: &str) -> Vec<MessageId> {
        let (index, _) = open_existing_in(&store.former_search_dir()).unwrap();
        let hits = Searcher::open(&index).unwrap().search(query, 50).unwrap();
        hits.into_iter().map(|hit| hit.id).collect()
    }

    /// Range un texte de PDF sur un message, comme le fait l'extracteur.
    fn read_pdf(store: &Store, id: MessageId, words: &str) {
        let blob = store.index_row(id).unwrap().unwrap().blob;
        let record = PdfRecord::Read {
            rank: 0,
            hash: [7; 32],
            state: PdfState::Text,
            revision: 1,
            size: 1_000,
            text: Some(words.to_owned()),
        };
        store.record_scan(id, blob, &[record]).unwrap();
    }

    fn forget(store: &Store, id: MessageId) {
        let conn = store.connection();
        conn.execute("DELETE FROM refs WHERE message_id = ?1", [id.0])
            .unwrap();
        conn.execute("DELETE FROM messages WHERE id = ?1", [id.0])
            .unwrap();
    }

    fn gap(store: &Store) -> Gap {
        let (index, fields) = open_or_create_in(&store.search_dir()).unwrap();
        Gap::read(store, &index, fields).unwrap()
    }

    /// Une passe que rien ne gêne.
    fn go(store: &Store) -> Pass {
        let pace = Pace {
            busy: &|| false,
            stop: &|| false,
            free: &|_| Ok(u64::MAX),
        };
        advance(store, &Progress::new(), &pace).unwrap()
    }

    #[test]
    fn a_former_index_answers_as_before_then_tolerates_and_keeps_receiving() {
        let (_dir, store) = store(true);
        let bill = add(&store, "Éloïse", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();
        assert_eq!(found(&store, "facture"), [bill]);
        assert!(found(&store, "eloise").is_empty(), "il est exact");

        // Arrivé et pas encore indexé : le passage ne le marque pas.
        let late = add(&store, "Karim", "Autre facture", "à venir");
        assert!(upgrade(&store, &Progress::new()).unwrap());
        assert_eq!(store.unindexed_total().unwrap(), 1);
        index::update(&store, &Progress::new()).unwrap();
        assert_eq!(found(&store, "eloise"), [bill]);
        let mut both = found(&store, "factures");
        both.sort();
        assert_eq!(both, [bill, late]);

        // Un programme d'avant retrouve le sien, à jour, et exact.
        assert_eq!(found_by_former(&store, "facture").len(), 2);
        assert!(found_by_former(&store, "eloise").is_empty());
        assert!(
            !upgrade(&store, &Progress::new()).unwrap(),
            "rien à refaire"
        );
    }

    #[test]
    fn what_comes_goes_and_changes_during_the_pass_is_right_at_the_switch() {
        let (dir, store) = store(true);
        let ids: Vec<_> = (0..80)
            .map(|n| {
                add(
                    &store,
                    "Luc",
                    &format!("Courrier {n}"),
                    &format!("repere{n}"),
                )
            })
            .collect();
        index::update(&store, &Progress::new()).unwrap();

        // Un autre fil, donc une autre connexion, au milieu de la passe — les messages touchés
        // sont **déjà écrits** dans l'index neuf.
        let other = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let seen = Cell::new(0);
        let late = Cell::new(MessageId(0));
        let busy = || {
            seen.set(seen.get() + 1);
            if seen.get() == 60 {
                late.set(add(&other, "Nadia", "Tardif", "Les livraisons du soir"));
                read_pdf(&other, ids[0], "un palimpseste");
                forget(&other, ids[1]);
                index::update(&other, &Progress::new()).unwrap();
                // Pendant : l'ancien index a tout pris.
                assert_eq!(found(&other, "livraisons"), [late.get()]);
                assert_eq!(found(&other, "palimpseste"), [ids[0]]);
            }
            false
        };
        let pace = Pace {
            busy: &busy,
            stop: &|| false,
            free: &|_| Ok(u64::MAX),
        };
        assert_eq!(
            advance(&store, &Progress::new(), &pace).unwrap(),
            Pass::Ready
        );
        assert!(super::super::place::pending(&store));

        // Entre la passe et la bascule, le dernier message s'en va et SQLite redonne son
        // identifiant à un autre.
        forget(&other, late.get());
        let heir = add(&other, "Omar", "Héritier", "Les commandes du matin");
        assert_eq!(heir, late.get(), "le cas éprouvé");
        index::update(&other, &Progress::new()).unwrap();

        assert!(finish(&store, &Progress::new()).unwrap());
        assert!(!super::super::place::pending(&store));
        assert_eq!(found(&store, "commande"), [heir], "au singulier : le neuf");
        assert!(found(&store, "livraisons").is_empty(), "l'ancien contenu");
        assert_eq!(found(&store, "palimpsestes"), [ids[0]], "le PDF");
        assert!(found(&store, "repere1").is_empty(), "le message effacé");
        assert_eq!(found(&store, "repere2"), [ids[2]]);
        let left = gap(&store);
        assert!(left.missing.is_empty() && left.extra.is_empty());
        assert_eq!(store.unindexed_total().unwrap(), 0);
    }

    #[test]
    fn a_pass_stopped_every_evening_ends_all_the_same() {
        let (_dir, store) = store(true);
        for n in 0..230 {
            add(&store, "Luc", &format!("Courrier {n}"), "bonjour");
        }
        index::update(&store, &Progress::new()).unwrap();
        let (mut evenings, mut written) = (0, 0);
        loop {
            let seen = Cell::new(0);
            let busy = || {
                seen.set(seen.get() + 1);
                false
            };
            let pace = Pace {
                busy: &busy,
                stop: &|| seen.get() > 40,
                free: &|_| Ok(u64::MAX),
            };
            let pass = advance(&store, &Progress::new(), &pace).unwrap();
            assert_eq!(found(&store, "bonjour").len(), 50, "l'ancien répond");
            if pass == Pass::Ready {
                break;
            }
            assert_eq!(pass, Pass::Interrupted);
            evenings += 1;
            // Rien n'est refait : chaque soirée ajoute les siens.
            written += 40;
            assert_eq!(gap(&store).missing.len(), 230 - written);
        }
        assert_eq!(evenings, 5, "le reste, 30 messages, est à `finish`");
        assert!(finish(&store, &Progress::new()).unwrap());
        assert!(gap(&store).missing.is_empty());
        assert_eq!(found(&store, "bonjours").len(), 50);
    }

    #[test]
    fn a_running_task_goes_first() {
        let (_dir, store) = store(true);
        for n in 0..60 {
            add(&store, "Luc", &format!("Courrier {n}"), "bonjour");
        }
        let asked = Cell::new(0);
        // Occupé pour trois questions, puis libre ; la passe ne lit rien entre-temps.
        let progress = Progress::new();
        let busy = || {
            asked.set(asked.get() + 1);
            if asked.get() <= 3 {
                assert_eq!(progress.done(), 0, "elle a pris la place d'une tâche");
            }
            asked.get() <= 3
        };
        let pace = Pace {
            busy: &busy,
            stop: &|| false,
            free: &|_| Ok(u64::MAX),
        };
        assert_eq!(advance(&store, &progress, &pace).unwrap(), Pass::Ready);
        assert_eq!(progress.done(), 60);
    }

    #[test]
    fn a_pass_that_does_not_fit_on_the_disk_does_not_start() {
        let (_dir, store) = store(true);
        let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();
        let with = |free: u64| {
            let free = move |_: &Utf8Path| Ok(free);
            let pace = Pace {
                busy: &|| false,
                stop: &|| false,
                free: &free,
            };
            advance(&store, &Progress::new(), &pace).unwrap()
        };
        let Pass::NoRoom { needed, .. } = with(0) else {
            panic!("partie sans place");
        };
        assert!(needed > 3 * size_of(&store.former_search_dir()));
        assert!(matches!(with(needed - 1), Pass::NoRoom { .. }));
        assert!(!store.search_dir().exists(), "rien n'a été commencé");
        assert_eq!(found(&store, "facture"), [bill]);
        // Le contrôle, et la mesure réelle.
        assert_eq!(with(needed), Pass::Ready);
        assert!(free_space(store.root()).unwrap() > 0);
    }

    #[test]
    fn messages_without_a_readable_content_do_not_keep_the_pass_going() {
        let (_dir, store) = store(true);
        let ids: Vec<_> = (0..70)
            .map(|n| {
                add(
                    &store,
                    "Luc",
                    &format!("Courrier {n}"),
                    &format!("repere{n}"),
                )
            })
            .collect();
        index::update(&store, &Progress::new()).unwrap();
        for id in &ids[..60] {
            let blob = store.index_row(*id).unwrap().unwrap().blob;
            assert!(store.blobs().delete(blob).unwrap());
        }
        // Présent et illisible : il a son document, par son sujet.
        let blob = store.index_row(ids[60]).unwrap().unwrap().blob;
        let path = crate::store::blobs::FsBlobStore::open(store.root())
            .unwrap()
            .path_of(blob);
        std::fs::write(&path, b"abime").unwrap();

        let progress = Progress::new();
        let pace = Pace {
            busy: &|| {
                assert!(progress.done() < 1_000, "elle tourne en rond");
                false
            },
            stop: &|| false,
            free: &|_| Ok(u64::MAX),
        };
        assert_eq!(advance(&store, &progress, &pace).unwrap(), Pass::Ready);
        assert!(finish(&store, &Progress::new()).unwrap());
        assert_eq!(gap(&store).missing.len(), 60);
        assert!(!wanted(&store).unwrap(), "et elle ne se redemande pas");
        assert_eq!(found(&store, "courrier").len(), 10);
    }

    #[test]
    fn mail_a_former_program_took_is_caught_up_on_return() {
        let (_dir, store) = store(true);
        add(&store, "Luc", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();
        assert!(upgrade(&store, &Progress::new()).unwrap());
        assert!(!wanted(&store).unwrap(), "le contrôle");

        // Un programme d'avant : il écrit chez lui, et marque.
        let taken = add(&store, "Karim", "Deux devis", "les ramoneurs");
        let (index, fields) = open_or_create_in(&store.former_search_dir()).unwrap();
        let mut sink = Sink::new(index.writer_with_num_threads(1, HEAP).unwrap(), fields);
        let row = store.index_row(taken).unwrap().unwrap();
        let sinks = std::slice::from_mut(&mut sink);
        let (mut text, mut stats) = (String::new(), IndexStats::default());
        let revision = index_one(&store, sinks, &row, &mut text, &mut stats).unwrap();
        sink.writer.commit().unwrap();
        drop(sink);
        store.mark_indexed(&[(taken, revision)]).unwrap();
        assert!(found(&store, "ramoneurs").is_empty(), "le défaut éprouvé");

        assert!(wanted(&store).unwrap());
        assert_eq!(found(&store, "ramoneurs"), [taken], "l'ancien répond");
        assert!(upgrade(&store, &Progress::new()).unwrap());
        assert_eq!(found(&store, "ramoneur"), [taken]);
    }

    #[test]
    fn an_empty_former_index_is_left_to_the_program_that_made_it() {
        let (_dir, store) = store(false);
        for n in 0..5 {
            add(&store, "Luc", &format!("Courrier {n}"), "bonjour");
        }
        index::update(&store, &Progress::new()).unwrap();
        create_former_in(&store.former_search_dir()).unwrap();
        add(&store, "Luc", "Le sixième", "bonjour");
        let stats = index::update(&store, &Progress::new()).unwrap();
        assert_eq!(stats.indexed, 1, "tout le store a été refait");
        assert_eq!(found(&store, "bonjours").len(), 6);
        assert!(found_by_former(&store, "bonjour").is_empty());
        // Une reconstruction demandée, elle, le remplit.
        index::rebuild(&store, &Progress::new()).unwrap();
        assert_eq!(found_by_former(&store, "bonjour").len(), 6);
    }

    #[test]
    fn only_one_program_builds_or_erases_the_new_index() {
        let (_dir, store) = store(true);
        let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();
        let held = Building::take(&store).unwrap().unwrap();
        held.mark().unwrap();
        // Ce qu'un second constructeur prendrait pour un index illisible.
        std::fs::write(store.search_dir().join("meta.json"), "{").unwrap();
        let before = files(&store.search_dir());

        assert_eq!(go(&store), Pass::Busy);
        assert!(!finish(&store, &Progress::new()).unwrap());
        assert_eq!(index::rebuild(&store, &Progress::new()).unwrap().indexed, 1);
        assert_eq!(files(&store.search_dir()), before);
        assert_eq!(found(&store, "facture"), [bill], "l'ancien a été refait");

        // Le contrôle : le verrou rendu, il se construit.
        drop(held);
        assert!(upgrade(&store, &Progress::new()).unwrap());
        assert_eq!(found(&store, "factures"), [bill]);
    }

    #[test]
    fn a_reader_builds_nothing() {
        let (dir, store) = store(true);
        let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();
        drop(store);
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let reader = Store::open_reader(root).unwrap();
        assert!(!wanted(&reader).unwrap());
        assert!(!upgrade(&reader, &Progress::new()).unwrap());
        assert!(finish(&reader, &Progress::new()).is_err());
        assert!(!reader.search_dir().exists());
        assert!(!root.join("search-2.lock").exists());
        let mailbox = Mailbox::open_reader(root).unwrap();
        assert_eq!(mailbox.search("facture", 10).unwrap()[0].item.id, bill);
    }

    #[test]
    fn an_update_held_elsewhere_stops_the_switch_and_nothing_is_lost() {
        let (_dir, store) = store(true);
        let bill = add(&store, "Luc", "Votre facture", "ci-jointe");
        index::update(&store, &Progress::new()).unwrap();
        assert_eq!(go(&store), Pass::Ready);
        let (index, _) = open_existing_in(&store.former_search_dir()).unwrap();
        drop(index);
        let (index, _) = open_or_create_in(&store.former_search_dir()).unwrap();
        let held = index.directory().acquire_lock(&INDEX_WRITER_LOCK).unwrap();
        assert!(finish(&store, &Progress::new()).is_err());
        assert_eq!(found(&store, "facture"), [bill]);
        drop(held);
        assert!(finish(&store, &Progress::new()).unwrap());
        assert_eq!(found(&store, "factures"), [bill]);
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
            // Celui d'aujourd'hui, seul.
            let (_dir, alone) = store(false);
            let bill = add(&alone, "Luc", "Votre facture", "ci-jointe");
            index::update(&alone, &Progress::new()).unwrap();
            let dir = alone.search_dir();
            spoil(&dir);
            let before = files(&dir);
            assert!(!upgrade(&alone, &Progress::new()).unwrap());
            let mailbox = Mailbox::open(alone.root()).unwrap();
            assert_eq!(mailbox.search_state(), SearchState::Absent);
            assert!(!mailbox.search_upgrading());
            assert!(mailbox.item(bill).unwrap().is_some());
            drop(mailbox);
            assert_eq!(files(&dir), before, "rien n'est effacé sans le demander");
            index::rebuild(&alone, &Progress::new()).unwrap();
            assert_eq!(found(&alone, "factures"), [bill]);

            // Celui d'avant : il n'empêche ni le neuf de se faire, ni le courrier d'entrer.
            let (_dir, both) = store(true);
            let bill = add(&both, "Luc", "Votre facture", "ci-jointe");
            index::update(&both, &Progress::new()).unwrap();
            let dir = both.former_search_dir();
            spoil(&dir);
            let before = files(&dir);
            assert!(upgrade(&both, &Progress::new()).unwrap());
            assert_eq!(found(&both, "factures"), [bill]);
            let next = add(&both, "Luc", "Vos livraisons", "demain");
            index::update(&both, &Progress::new()).unwrap();
            assert_eq!(found(&both, "livraison"), [next]);
            assert_eq!(files(&dir), before);
            index::rebuild(&both, &Progress::new()).unwrap();
            assert_eq!(found_by_former(&both, "facture"), [bill]);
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
        // Qui ne connaît pas l'analyseur d'un index ne sait pas y écrire. Le message n'est pas
        // marqué pour autant.
        assert!(index::update(&store, &Progress::new()).is_err());
        assert_eq!(store.unindexed_total().unwrap(), 1);
        assert!(found(&store, "facture").is_empty());
        index::rebuild(&store, &Progress::new()).unwrap();
        assert_eq!(found(&store, "factures"), [bill]);
    }

    #[test]
    fn a_rebuild_leaves_no_segment_behind() {
        let (_dir, store) = store(true);
        for number in 0..4 {
            add(&store, "Luc", &format!("Courrier {number}"), "bonjour");
            index::update(&store, &Progress::new()).unwrap();
        }
        assert!(upgrade(&store, &Progress::new()).unwrap());
        index::rebuild(&store, &Progress::new()).unwrap();
        for dir in [store.search_dir(), store.former_search_dir()] {
            let (index, _) = open_or_create_in(&dir).unwrap();
            let living = index.searchable_segment_metas().unwrap().len();
            let written = files(&dir);
            let terms = written.keys().filter(|name| name.ends_with(".term"));
            assert_eq!(terms.count(), living, "{dir}");
        }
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
            let hits = searcher.search_by(None, query, limit, order).unwrap();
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
