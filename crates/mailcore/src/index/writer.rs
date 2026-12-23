//! Écriture dans l'index plein texte.
//!
//! Toujours appelé depuis un job de fond : indexer 73 000 messages prend des minutes, et
//! l'UI ne doit pas attendre (règle 3 du `CLAUDE.md`). L'index est **reconstructible** —
//! il se refait entièrement depuis les blobs, qui sont la source de vérité. Le perdre coûte
//! du temps, jamais une donnée.
//!
//! ## Pourquoi l'indexation lit les blobs et pas le profil
//!
//! L'import a déjà tout copié. Relire le profil ferait dépendre l'indexation d'une source
//! externe que l'utilisateur modifie en parallèle, et rendrait impossible de réindexer une
//! machine où le profil n'existe pas — le démon distant, par exemple.

use crate::progress::Progress;

use tantivy::directory::error::LockError;
use tantivy::directory::error::OpenReadError;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::{Index, IndexSettings, IndexWriter, ReloadPolicy, TantivyError, doc};

use crate::blobread::{self, Content};
use crate::error::Result;
use crate::index::directory::Patient;
use crate::index::place::{Building, Place, answering_dir, pending};
use crate::index::schema::{self, Fields};
use crate::index::upgrade::open_former_or_reset;
use crate::model::MessageId;
use crate::store::Store;

/// Mémoire allouée à l'écrivain tantivy.
///
/// 128 Mio : tantivy accumule en mémoire puis écrit un segment quand le budget est plein.
/// Trop petit multiplie les segments et allonge la fusion ; trop grand pèse sur le RSS, que
/// le critère 3 plafonne. 128 Mio laisse de la marge sous les 500 Mo tout en produisant des
/// segments d'une taille raisonnable.
const WRITER_HEAP: usize = 128 * 1024 * 1024;

/// La même mémoire, partagée entre l'index d'avant et celui d'aujourd'hui.
const SHARED_HEAP: usize = WRITER_HEAP / 2;

/// Messages indexés avant de rendre la main au compteur de progression.
const PROGRESS_EVERY: u64 = 5_000;

/// Ce qu'une indexation a fait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexStats {
    /// Messages ajoutés à l'index.
    pub indexed: u64,
    /// Messages dont le blob était introuvable. Signalés, jamais fatals.
    pub missing_blobs: u64,
    /// Messages dont le blob est là et ne se lit pas : indexés sur leurs seules métadonnées.
    pub unreadable: u64,
    /// Messages dont le MIME n'a pas pu être analysé : indexés sur leurs seules métadonnées.
    pub degraded: u64,
    /// Octets de texte envoyés à l'index.
    pub text_bytes: u64,
}

/// Reconstruit l'index plein texte depuis le store.
///
/// Efface l'index existant : c'est une reconstruction, pas une mise à jour incrémentale.
/// L'incrémental viendra avec la sync, quand il y aura des messages à ajouter un par un ;
/// pour un import en masse, tout refaire est plus simple et plus rapide.
///
/// ## L'ancien index sert jusqu'à ce que le nouveau soit complet
///
/// Tout est validé d'un coup, à la fin. Une reconstruction qui échoue ou qu'on annule laisse donc
/// l'index et les drapeaux **tels qu'ils étaient** : la première version validait l'effacement
/// d'abord, et une panne en route remplaçait une recherche qui marchait par une recherche presque
/// vide. Un index qui n'a encore aucun document n'a rien à protéger : il se remplit paquet par
/// paquet, comme une mise à jour, et une interruption y garde le travail fait.
///
/// # Errors
///
/// [`crate::Error::Tantivy`] si l'index ne peut pas être écrit, [`crate::Error::Sqlite`] si
/// le store est illisible. Un message qui échoue individuellement est compté, pas propagé.
pub fn rebuild(store: &Store, progress: &Progress) -> Result<IndexStats> {
    let place = Place::of(store);
    let mut sinks = Vec::with_capacity(2);
    let mut documents = 0;
    if let Some(dir) = &place.former {
        let (index, fields) = open_former_or_reset(dir)?;
        documents += document_count(&index)?;
        sinks.push(Sink::new(index.writer(SHARED_HEAP)?, fields));
    }
    let Some(claim) = Building::take(store)? else {
        // Un fil est en train de le construire ([`super::upgrade`]) : il le finira, et l'ancien,
        // qui répond, est refait ici.
        if sinks.is_empty() {
            return Err(TantivyError::LockFailure(LockError::LockBusy, None).into());
        }
        tracing::info!("index tolérant en construction ailleurs : seul l'ancien est refait");
        return replace(store, sinks, progress);
    };
    let (index, fields) = claim.open()?;
    documents += document_count(&index)?;
    let heap = if sinks.is_empty() {
        WRITER_HEAP
    } else {
        SHARED_HEAP
    };
    sinks.push(Sink::new(index.writer(heap)?, fields));
    // Relu : un index illisible vient d'être vidé, et l'ancien répond à sa place.
    let building = pending(store);
    if documents == 0 && !building {
        store.reset_indexed()?;
        return fill(store, sinks, progress);
    }
    let stats = replace(store, sinks, progress)?;
    if building && !progress.is_cancelled() {
        claim.unmark()?;
    }
    Ok(stats)
}

/// Un index en service, et son écrivain. Chaque message est écrit dans tous.
pub(super) struct Sink {
    pub(super) writer: IndexWriter,
    fields: Fields,
}

impl Sink {
    pub(super) const fn new(writer: IndexWriter, fields: Fields) -> Self {
        Self { writer, fields }
    }
}

/// Ouvre les index que le courrier alimente : celui d'avant s'il existe, celui d'aujourd'hui s'il
/// est en service. Le second nombre est le plus petit compte de documents des deux.
fn open_sinks(store: &Store) -> Result<(Vec<Sink>, u64)> {
    let place = Place::of(store);
    let mut sinks = Vec::with_capacity(2);
    let mut fewest = u64::MAX;
    if let Some(dir) = &place.former {
        match open_or_create_in(dir) {
            Ok((index, fields)) => {
                fewest = document_count(&index)?;
                sinks.push(Sink::new(index.writer(SHARED_HEAP)?, fields));
            }
            // Le programme d'avant le dira illisible, et saura le reconstruire. Le courrier, lui,
            // n'attend pas.
            Err(error) if place.ready() && unreadable(&error) => {
                tracing::warn!(
                    ?error,
                    "index d'avant illisible : il n'est plus tenu à jour"
                );
            }
            Err(error) => return Err(error),
        }
    }
    // **Relu sous le verrou de l'ancien**, que la mise en service tient jusqu'au bout : sans ça, un
    // message pouvait être marqué sans être dans l'index qui venait de prendre la place.
    let place = Place::of(store);
    if place.ready() {
        let (index, fields) = open_or_create_in(&place.current)?;
        let held = document_count(&index)?;
        // Un index d'avant **vide** à côté d'un index plein : un programme d'avant vient de le créer.
        // Le remplir referait tout le store dans la file ; il sait le faire lui-même, il compare lui
        // aussi son index vide aux drapeaux.
        if fewest == 0 && held > 0 {
            sinks.clear();
            fewest = held;
        }
        fewest = fewest.min(held);
        let heap = if sinks.is_empty() {
            WRITER_HEAP
        } else {
            SHARED_HEAP
        };
        sinks.push(Sink::new(index.writer(heap)?, fields));
    }
    Ok((sinks, fewest))
}

/// Remplace tout le contenu des index en **une** validation chacun — voir [`rebuild`].
///
/// L'effacement et les documents neufs restent invisibles jusqu'au `commit` : une sortie par `?`
/// lâche l'écrivain, et `meta.json` désigne toujours les anciens segments. Les drapeaux ne sont
/// touchés qu'ensuite, et sous la révision lue avec chaque texte : un message arrivé ou un PDF lu
/// pendant la passe reste à indexer.
fn replace(store: &Store, mut sinks: Vec<Sink>, progress: &Progress) -> Result<IndexStats> {
    let mut stats = IndexStats::default();
    let mut text = String::with_capacity(64 * 1024);
    let rows = store.all_for_indexing()?;
    progress.set_total(rows.len() as u64);

    for sink in &mut sinks {
        sink.writer.delete_all_documents()?;
    }
    let mut done: Vec<(MessageId, i64)> = Vec::with_capacity(rows.len());
    for row in &rows {
        if progress.is_cancelled() {
            tracing::info!("reconstruction interrompue : l'ancien index est gardé");
            for sink in sinks {
                sink.writer.set_merge_policy(Box::new(NoMergePolicy));
                // Rien n'est validé : on attend seulement les fils de l'écrivain.
                if let Err(error) = sink.writer.wait_merging_threads() {
                    tracing::warn!(%error, "écrivain de l'index mal arrêté");
                }
            }
            return Ok(IndexStats::default());
        }
        let revision = index_one(store, &mut sinks, row, &mut text, &mut stats)?;
        done.push((row.id, revision));
        progress.advance(1);
    }
    for sink in &mut sinks {
        sink.writer.commit()?;
    }
    for marked in done.chunks(ROWS) {
        store.mark_indexed(marked)?;
    }
    finish(sinks, &stats);
    Ok(stats)
}

/// Combien de documents porte l'index.
///
/// Un lecteur **sans veilleur**. Celui par défaut lance un fil qui rouvre `meta.json` toutes les
/// 500 ms tant que l'index vit — toute la passe, donc — et sous Windows, un `meta.json` ouvert,
/// même par nous, fait refuser son remplacement au `commit` : voir `directory`. Ce compte se lit
/// une fois ; il n'a rien à suivre.
fn document_count(index: &Index) -> Result<u64> {
    let reader: tantivy::IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()?;
    Ok(reader.searcher().num_docs())
}

/// Attend les fusions des écrivains, et dit ce que la passe a fait.
fn finish(sinks: Vec<Sink>, stats: &IndexStats) {
    for sink in sinks {
        if let Err(error) = sink.writer.wait_merging_threads() {
            // Les documents sont validés et marqués : une fusion ratée coûte de la vitesse, pas un
            // message, et la suivante la retentera.
            tracing::warn!(%error, "fusion des segments de l'index interrompue");
        }
    }
    tracing::info!(
        indexed = stats.indexed,
        degraded = stats.degraded,
        missing = stats.missing_blobs,
        unreadable = stats.unreadable,
        "index avancé"
    );
}

/// Indexe ce que l'index n'a pas encore vu, et s'arrête là.
///
/// ## Pourquoi elle existe
///
/// L'index ne suivait aucune moisson : le courrier arrivait, et la recherche l'ignorait jusqu'à
/// une réindexation complète lancée à la main. Enchaîner une reconstruction après chaque
/// moisson était exclu — `IDLE` met un `Kind::Sync` en file à chaque arrivée de courrier.
///
/// ## Le contrôle de cohérence, qui n'a pas d'équivalent côté carnet
///
/// Le drapeau vit dans SQLite, les documents dans tantivy : **deux magasins, donc deux vérités
/// possibles**. Elles divergent quand l'index est recréé sans que le store le sache — répertoire
/// supprimé, disque remplacé. `open_or_create` rend alors un index vide, et des drapeaux qui
/// disent « indexé » feraient sauter tous les messages : la recherche resterait vide **pour
/// toujours**, sans que rien ne le signale.
///
/// Un index présent mais **illisible** — `meta.json` abîmé, autre version de tantivy, schéma qui
/// ne se résout plus — n'est pas recréé ici : `open_or_create` rend l'erreur, la passe échoue, la
/// recherche se coupe et le dit. C'est [`rebuild`] qui répare.
///
/// Un index vide alors que des messages se disent indexés est donc traité comme le symptôme
/// qu'il est, et les drapeaux sont remis. Le contrôle est ici, au point d'usage, et non dans
/// `open_or_create` : cette fonction-là est appelée sur des chemins de **lecture** —
/// `Mailbox::open`, `mail search` — qui ne doivent pas écrire.
///
/// # Errors
///
/// Les mêmes que [`rebuild`].
pub fn update(store: &Store, progress: &Progress) -> Result<IndexStats> {
    // **La question la moins chère en premier.** Mesuré le 2026-09-11 : ouvrir l'index et son
    // lecteur coûte 11 à 15 ms, et c'était payé à **chaque** moisson — y compris les moissons
    // qui n'apportent rien, qui sont la grande majorité. Un `COUNT` sur une colonne indexée coûte
    // des microsecondes.
    //
    // Ce que ce raccourci retarde : le contrôle de divergence ci-dessous, qui a besoin de
    // l'index. Un index effacé n'est donc plus détecté tant qu'aucun message n'arrive — et à ce
    // moment-là il l'est. Entre-temps la recherche ne rend rien, ce que `mail doctor` signale et
    // qu'une réindexation corrige. Payer 15 ms à chaque moisson pour avancer ce diagnostic
    // d'un message n'en vaut pas le prix.
    if store.unindexed_total()? == 0 {
        return Ok(IndexStats::default());
    }

    let (sinks, fewest) = open_sinks(store)?;
    if sinks.is_empty() {
        // Le seul index du store est en construction : c'est elle qui prendra ces messages.
        return Ok(IndexStats::default());
    }

    if fewest == 0 && store.indexed_count()? > 0 {
        tracing::warn!(
            "index vide alors que des messages se disent indexés : réindexation complète"
        );
        store.reset_indexed()?;
    }

    fill(store, sinks, progress)
}

/// La boucle partagée : indexe les messages non indexés, les marque, et rend le bilan.
///
/// ## Réindexer un message est sans effet, et c'est ce qui rend l'ordre sûr
///
/// Chaque écriture retire d'abord le document de même identifiant. Un message indexé deux fois
/// ne produit donc pas deux résultats de recherche — ce qui serait le défaut visible, et le plus
/// difficile à diagnostiquer. C'est cette idempotence qui permet de **valider l'index avant** de
/// marquer : une coupure entre les deux fait réindexer, sans conséquence.
///
/// L'ordre inverse — marquer puis indexer — rendrait un message introuvable pour toujours.
///
/// ## Un écrivain pour toute la passe, qu'on laisse finir ses fusions
///
/// Chaque `commit` écrit un segment **par fil d'indexation** qui a reçu un document — tantivy en
/// lance huit pour ce budget, donc jusqu'à huit segments par paquet —, et une recherche les
/// parcourt **tous**. Tantivy les fusionne dans des fils de fond que le `commit` déclenche, et
/// **seul un écrivain vivant en garde le résultat** : `Drop` marque l'écrivain mort, la fusion en
/// cours va pourtant au bout — elle écrit son segment — puis tantivy la jette, faute de qui
/// l'enregistre. La première version ouvrait un écrivain par paquet et le lâchait sitôt validé ;
/// aucune fusion n'était donc jamais gardée, et les segments s'accumulaient pour toujours.
/// Trouvé le 2026-10-18 : **149 segments** dans le store du quotidien, tous écrits par une seule
/// réindexation — 141 d'une médiane de 250 documents, le huitième d'un paquet —, et 115 dans le
/// corpus de mesure, sur lequel les latences de la recherche ont toutes été relevées. Mesuré au
/// repos (`cargo xtask measure-merge`) : 37 ms pour monter un `Searcher` contre 1,3 après la
/// fusion, et une recherche par phrase **quatre fois plus lente** — un mot seul, à peine.
///
/// L'écrivain vit donc le temps de la passe — les fusions avancent pendant qu'on indexe — et on
/// attend la fin des siennes avant de le rendre, **annulation comprise** : une fusion qu'on
/// n'attend pas n'est pas arrêtée, elle tourne hors du job, hors du compte de `Activity`, pour un
/// résultat jeté. Sur une annulation, le dernier `commit` se fait sans règle de fusion, pour ne
/// rien lancer de neuf — sur un store de 149 segments, il aurait lancé la fusion de tout
/// l'arriéré ; ne restent à attendre que les fusions des paquets précédents, déjà en route. Seul
/// un échec en chemin, par `?`, laisse encore une fusion se perdre : rare, et sans perte de
/// document. La première version de cette correction croyait que `Drop` arrêtait la fusion, et
/// n'attendait pas sur une annulation — lu dans tantivy 0.26.1 par une relecture le même jour.
fn fill(store: &Store, mut sinks: Vec<Sink>, progress: &Progress) -> Result<IndexStats> {
    let mut stats = IndexStats::default();
    let mut text = String::with_capacity(64 * 1024);

    // Bornée par ce qui était en attente au départ, pour la même raison que le carnet : sans
    // borne, la boucle ne s'arrête que parce que le marquage retire les lignes de la requête,
    // et un marquage défaillant ferait tourner un job de fond pour toujours.
    let pending = store.unindexed_total()?;
    progress.set_total(pending);
    let mut remaining = pending;
    let mut cancelled = false;

    while remaining > 0 {
        let rows = store.unindexed(ROWS.min(remaining as usize))?;
        if rows.is_empty() {
            break;
        }
        remaining = remaining.saturating_sub(rows.len() as u64);

        let mut done: Vec<(crate::MessageId, i64)> = Vec::with_capacity(rows.len());

        for row in &rows {
            if progress.is_cancelled() {
                tracing::info!(indexed = stats.indexed, "indexation interrompue");
                cancelled = true;
                break;
            }
            let revision = index_one(store, &mut sinks, row, &mut text, &mut stats)?;
            done.push((row.id, revision));
            progress.advance(1);

            if stats.indexed % PROGRESS_EVERY == 0 && stats.indexed > 0 {
                tracing::debug!(indexed = stats.indexed, "indexation en cours");
            }
        }

        // Ce qui a été écrit est validé même sur une annulation : une interruption arrête le
        // travail, elle ne le jette pas. Mais ce `commit`-là ne lance aucune fusion.
        for sink in &mut sinks {
            if cancelled {
                sink.writer.set_merge_policy(Box::new(NoMergePolicy));
            }
            sink.writer.commit()?;
        }
        store.mark_indexed(&done)?;
        if cancelled {
            break;
        }
    }

    finish(sinks, &stats);
    Ok(stats)
}

/// Combien de lignes relire à la fois.
///
/// Le même arbitrage que pour le carnet : assez pour qu'une reconstruction complète ne paie pas
/// le coût par requête, assez peu pour qu'une moisson de trois messages ne charge pas le corpus.
/// Chaque paquet est un `commit` de tantivy, ce qui borne aussi la mémoire du writer.
const ROWS: usize = 2_000;

/// Ouvre l'index **qui répond** ([`answering_dir`]), ou le crée si le store n'en a aucun.
///
/// # Errors
///
/// [`crate::Error::Io`] si le répertoire ne peut pas être créé, [`crate::Error::Tantivy`]
/// si l'index existant est illisible ou son schéma incompatible.
pub fn open_or_create(store: &Store) -> Result<(Index, Fields)> {
    open_or_create_in(&answering_dir(store))
}

/// [`open_or_create`] sur un répertoire d'index donné — pour qu'un fil l'ouvre sans tenir de
/// [`Store`] : une connexion SQLite ne traverse pas les fils, un chemin si.
///
/// # Errors
///
/// Comme [`open_or_create`].
pub fn open_or_create_in(dir: &camino::Utf8Path) -> Result<(Index, Fields)> {
    let dir = dir.to_owned();
    std::fs::create_dir_all(&dir).map_err(|source| crate::Error::Io {
        path: dir.clone(),
        source,
    })?;

    // Le répertoire mappé de tantivy, qui attend qu'un fichier tenu ailleurs se libère au lieu
    // de faire échouer le `commit` : voir `directory`.
    let directory = Patient::open(dir.as_std_path()).map_err(TantivyError::from)?;
    match Index::open(directory.clone()) {
        Ok(index) => {
            super::tolerant::register(&index);
            let fields = schema::resolve(&index.schema())?;
            Ok((index, fields))
        }
        Err(error) => {
            // Index absent : on le crée. Index présent mais qu'on n'a pas su ouvrir : **jamais
            // écrasé ici** — `Index::create` effacerait un index qu'on n'a peut-être simplement
            // pas pu lire cette fois-ci, et cette fonction sert des chemins de lecture. C'est le
            // refus que faisait `Index::create_in_dir` ; l'erreur rendue est maintenant celle de
            // l'ouverture, qui dit pourquoi. Réparer un index illisible est le travail de
            // `rebuild`, qui efface de toute façon.
            if Index::exists(&directory).map_err(TantivyError::from)? {
                return Err(error.into());
            }
            let (schema, fields) = schema::build();
            let index = Index::create(directory, schema, IndexSettings::default())?;
            super::tolerant::register(&index);
            Ok((index, fields))
        }
    }
}

/// Un index que tantivy ne sait **plus** lire, par opposition à un index qu'on n'a pas pu lire
/// cette fois-ci : `meta.json` abîmé ou écrit par une autre version, un schéma qui ne se résout
/// plus. Une erreur d'entrée-sortie ou de verrou n'en est pas une — elle passe, et l'index était
/// peut-être sain : [`rebuild`] ne l'efface pas pour elle.
pub(super) fn unreadable(error: &crate::Error) -> bool {
    matches!(
        error,
        crate::Error::Tantivy(
            TantivyError::DataCorruption(_)
                | TantivyError::IncompatibleIndex(_)
                | TantivyError::OpenReadError(OpenReadError::IncompatibleIndex(_))
                | TantivyError::FieldNotFound(_)
                | TantivyError::SchemaError(_)
        )
    )
}

/// Indexe un message. Une défaillance individuelle est comptée, jamais propagée.
pub(super) fn index_one(
    store: &Store,
    sinks: &mut [Sink],
    row: &crate::store::read::IndexRow,
    text: &mut String,
    stats: &mut IndexStats,
) -> Result<i64> {
    let raw = match blobread::message(store.blobs(), row.id, row.blob) {
        Content::Bytes(bytes) => Some(bytes),
        Content::Missing => {
            // L'index référence un blob absent : diagnostiquable par `mail doctor`, pas de
            // quoi interrompre une indexation de 73 000 messages.
            stats.missing_blobs += 1;
            return Ok(row.attach_rev);
        }
        // Un document quand même, avec ce que SQLite sait : `Coverage` compte ce blob comme
        // présent, et sans document l'index se dirait incomplet pour toujours.
        Content::Unreadable => {
            stats.unreadable += 1;
            None
        }
    };

    // Le texte des PDF que l'enfant extracteur a rangé, et la révision qui va avec, **lus
    // ensemble** : c'est cette révision que le marquage redonne, donc celle du texte réellement
    // écrit dans le document — `SCHEMA_V17`.
    let (revision, stored) = store.attachment_texts(row.id, crate::attachtext::BUDGET)?;

    text.clear();
    let mut recipients = String::new();

    let read = contained(|| {
        // Un blob illisible est déjà compté : il n'a rien à lire.
        let Some(raw) = raw.as_deref() else {
            return true;
        };
        let Some(parsed) = crate::mime::parse(raw) else {
            return false;
        };
        body_text(&parsed, &stored, text);
        addresses(parsed.to(), &mut recipients);
        addresses(parsed.cc(), &mut recipients);
        true
    });
    if read != Some(true) {
        // En-têtes illisibles : on indexe quand même sur ce que SQLite sait déjà. Un
        // message introuvable serait pire qu'un message mal indexé.
        stats.degraded += 1;
    }
    if read.is_none() {
        // Le crochet de panique a déjà dit où. Rien de ce qui a été lu à moitié n'est gardé.
        tracing::error!(
            id = row.id.0,
            "contenu illisible, message indexé sans son texte"
        );
        text.clear();
        recipients.clear();
    }

    let sender = match &row.from_name {
        Some(name) => format!("{name} {}", row.from_addr),
        None => row.from_addr.clone(),
    };

    stats.text_bytes += text.len() as u64;
    // **L'ancien document de même identifiant est retiré d'abord.** Sans ça, réindexer un
    // message en ajouterait un second exemplaire : la recherche rendrait deux fois la même
    // ligne, et c'est le genre de défaut qu'on met des semaines à rattacher à sa cause.
    //
    // C'est aussi ce qui rend l'ordre de la passe incrémentale sûr — valider l'index, puis
    // marquer : une coupure entre les deux fait réindexer, et réindexer ne fait rien de plus.
    // Sans objet lors d'une reconstruction, où l'index vient d'être vidé.
    for Sink { writer, fields } in sinks {
        writer.delete_term(tantivy::Term::from_field_i64(fields.id, row.id.0));
        let mut document = doc!(
            fields.id => row.id.0,
            fields.subject => row.subject.as_str(),
            fields.body => text.as_str(),
            fields.from => sender.as_str(),
            fields.to => recipients.as_str(),
            fields.folder => row.folders.as_str(),
            fields.date => row.date,
        );
        if let Some(tolerant) = fields.tolerant {
            document.add_text(tolerant.subject, &row.subject);
            document.add_text(tolerant.body, &text);
            document.add_text(tolerant.from, &sender);
            document.add_text(tolerant.to, &recipients);
        }
        if let Some(stamp) = fields.stamp {
            document.add_i64(stamp, schema::stamp(row.blob, revision));
        }
        writer.add_document(document)?;
    }
    stats.indexed += 1;
    Ok(revision)
}

/// Lit le contenu d'un message ; `None` si la lecture a paniqué.
///
/// Un message qui arrêterait la passe ne serait jamais marqué : il reviendrait en tête à chaque
/// fois, et aucun message arrivé après lui ne serait indexé. Seule la lecture passe par ici — ni le
/// store, ni l'écrivain de l'index —, donc une panique ne laisse à moitié écrits que les tampons
/// que l'appelant vide.
fn contained<T>(read: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).ok()
}

/// Aplatit le corps du message en texte indexable.
///
/// Les parties texte sont prises telles quelles ; les parties HTML passent par
/// [`mailhtml::text`], qui retire le balisage, les URL et le contenu des `<script>`.
///
/// Les deux sont concaténées quand elles coexistent. Un `multipart/alternative` porte le
/// même contenu deux fois, donc on indexe deux fois les mêmes mots — sans conséquence pour
/// un moteur de recherche, et bien moins risqué que de choisir la « bonne » partie et de
/// rater le seul endroit où un mot apparaît.
fn body_text(parsed: &mail_parser::Message<'_>, stored: &[String], out: &mut String) {
    for index in 0..parsed.text_body_count() {
        if let Some(part) = parsed.body_text(index) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&part);
        }
    }
    for index in 0..parsed.html_body_count() {
        if let Some(part) = parsed.body_html(index) {
            mailhtml::text::html_to_text(&part, out);
        }
    }
    // **Et ce que portent les pièces jointes**, depuis le 2026-09-23. Une invitation ne se
    // trouvait pas par le nom de son lieu, et le contenu d'une pièce jointe n'entrait dans aucun
    // des deux index — voir [`crate::attachtext`], qui est **partagé** avec la vectorisation
    // pour que les deux voient exactement le même texte.
    crate::attachtext::attachment_text(parsed, stored, out);
}

/// Ajoute les adresses et les noms d'un en-tête à `out`.
fn addresses(header: Option<&mail_parser::Address<'_>>, out: &mut String) {
    let Some(header) = header else { return };
    for addr in header.iter() {
        for value in [addr.name(), addr.address()].into_iter().flatten() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(value);
        }
    }
}

/// L'identifiant d'un message tel que l'index le rend.
#[must_use]
pub const fn message_id(raw: i64) -> MessageId {
    MessageId(raw)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use tantivy::TantivyError;
    use tantivy::directory::error::LockError;
    use tantivy::error::DataCorruption;

    use super::{contained, unreadable};
    use crate::model::{FolderKind, MessageFlags};
    use crate::{NewMessage, Progress, Store};

    /// Une pièce que la lecture ne comprend pas ne prive d'index ni son message, ni les suivants.
    #[test]
    fn a_message_with_an_odd_calendar_is_indexed_and_so_is_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = Store::open(root).unwrap();
        let calendar = [
            "BEGIN:VCALENDAR",
            "BEGIN:VTIMEZONE",
            "TZID:Ailleurs",
            "BEGIN:STANDARD",
            "DTSTART:16011028T030000",
            "TZOFFSETTO:+0100",
            "RRULE:FREQ=YEARLY;BYDAY=é€;BYMONTH=10",
            "END:STANDARD",
            "END:VTIMEZONE",
            "BEGIN:VEVENT",
            "DTSTART;TZID=Ailleurs:20260910T140000",
            "SUMMARY:Bibliothèque",
            "END:VEVENT",
            "END:VCALENDAR",
        ]
        .join("\r\n");
        let first = format!(
            "From: a@exemple.invalid\r\nSubject: premier\r\n\
             Content-Type: text/calendar; charset=utf-8\r\n\r\n{calendar}\r\n"
        );
        let second = "From: b@exemple.invalid\r\nSubject: second\r\n\r\nLe pamplemousse.\r\n";

        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let inbox = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        for (raw, subject) in [(first.as_str(), "premier"), (second, "second")] {
            let put = store.blobs().put(raw.as_bytes()).unwrap();
            let (id, _) = writer
                .insert_message(&NewMessage {
                    blob: put.hash,
                    rfc822_id: None,
                    date: 1_700_000_000,
                    from_addr: "a@exemple.invalid",
                    from_name: None,
                    subject,
                    size: raw.len() as u64,
                    has_attachments: false,
                })
                .unwrap();
            writer
                .insert_ref(id, inbox, 1_700_000_000, MessageFlags::empty())
                .unwrap();
        }
        writer.commit().unwrap();

        let stats = super::update(&store, &Progress::default()).unwrap();
        assert_eq!(stats.indexed, 2);
        assert_eq!(store.unindexed_total().unwrap(), 0);
        drop(store);

        let mailbox = crate::Mailbox::open(root).unwrap();
        for word in ["premier", "pamplemousse"] {
            assert_eq!(mailbox.search(word, 10).unwrap().len(), 1, "{word}");
        }
        assert_eq!(stats.degraded, 0);
    }

    /// Un message trop coûteux à lire se trouve par son objet, s'ouvre avec ses en-têtes et une
    /// phrase, et n'arrête pas la passe.
    #[test]
    fn a_message_too_costly_to_read_is_found_by_its_subject_and_opens() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = Store::open(root).unwrap();
        let costly = crate::mime::tests::without_boundaries(12_000);
        let next = "From: b@exemple.invalid\r\nSubject: suite\r\n\r\nLe pamplemousse.\r\n";

        let writer = store.writer().unwrap();
        let mut ids = Vec::new();
        for (raw, subject) in [(costly.as_str(), "devis"), (next, "suite")] {
            let put = store.blobs().put(raw.as_bytes()).unwrap();
            let (id, _) = writer
                .insert_message(&NewMessage {
                    blob: put.hash,
                    rfc822_id: None,
                    date: 1_700_000_000,
                    from_addr: "marie@exemple.invalid",
                    from_name: None,
                    subject,
                    size: raw.len() as u64,
                    has_attachments: false,
                })
                .unwrap();
            ids.push(id);
        }
        writer.commit().unwrap();

        let started = mailbound::ThreadClock::start();
        let stats = super::update(&store, &Progress::default()).unwrap();
        assert_eq!((stats.indexed, stats.degraded), (2, 1));
        assert_eq!(store.unindexed_total().unwrap(), 0);
        drop(store);

        let mailbox = crate::Mailbox::open(root).unwrap();
        for word in ["devis", "pamplemousse"] {
            assert_eq!(mailbox.search(word, 10).unwrap().len(), 1, "{word}");
        }
        let opened = mailbox.message(ids[0]).unwrap().unwrap();
        assert_eq!(opened.body, crate::mime::UNREADABLE);
        assert!(opened.attachments.is_empty());
        let shown = mailbox.render(ids[0], mailhtml::Policy::default()).unwrap();
        assert!(shown.unwrap().html.contains(crate::mime::UNREADABLE));
        let opened = mailbox.message(ids[1]).unwrap().unwrap();
        assert!(opened.body.contains("pamplemousse"));
        assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    }

    #[test]
    fn a_reading_that_panics_is_contained() {
        assert_eq!(contained(|| 3), Some(3));
        assert_eq!(contained(|| -> u8 { panic!("lecture impossible") }), None);
    }

    #[test]
    fn only_an_index_that_cannot_be_read_any_more_makes_a_rebuild_erase() {
        // Ce qui fait repartir une reconstruction d'un répertoire vide : un index abîmé, ou d'une
        // forme que ce binaire ne lit pas.
        for error in [
            TantivyError::DataCorruption(DataCorruption::comment_only("meta.json abîmé")),
            TantivyError::FieldNotFound("subject".to_owned()),
            TantivyError::SchemaError("champ d'un autre type".to_owned()),
        ] {
            assert!(unreadable(&error.clone().into()), "{error:?}");
        }
        // Le contrôle inverse : ce qui passe n'efface rien — un fichier tenu, un verrou pris, un
        // répertoire qu'on n'a pas pu créer.
        for error in [
            TantivyError::from(std::io::Error::from_raw_os_error(5)),
            TantivyError::LockFailure(LockError::LockBusy, None),
        ] {
            assert!(!unreadable(&error.clone().into()), "{error:?}");
        }
        assert!(!unreadable(&crate::Error::Io {
            path: camino::Utf8PathBuf::from("search"),
            source: std::io::Error::from(std::io::ErrorKind::StorageFull),
        }));
    }
}
