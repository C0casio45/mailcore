//! La lecture de l'index de métadonnées.
//!
//! Volontairement maigre : ce qu'il faut pour vérifier un import, alimenter `mail stats` et
//! `mail doctor`. L'API de requête complète — recherche, fils, historique d'un contact — vit
//! dans `query.rs` à l'étape 5.
//!
//! Rien ici ne rend un type de `rusqlite`. C'est la frontière : le jour où le moteur change,
//! ce module est réécrit et personne d'autre ne s'en aperçoit.

use rusqlite::{OptionalExtension, params};

use crate::error::Result;
use crate::model::{
    BlobHash, Folder, FolderId, FolderKind, MessageFlags, MessageId, OutboxId, ThreadId,
};
use crate::store::Store;
use crate::store::drafts::DraftId;

/// Toutes les tables qui désignent un blob, par leur colonne `blob_hash`.
///
/// **La seule liste**, lue par le compte des orphelins et par leur purge. Oublier une table ici
/// fait effacer ce qu'elle désigne : la file d'envoi l'a été une journée, les pièces jointes des
/// brouillons trois mois. Un test compare la liste au schéma.
const BLOB_TABLES: [&str; 3] = ["messages", "outbox", "draft_attachments"];

/// Ce qui désigne un blob disparu **sans pouvoir être réimporté** — [`Store::missing_outgoing_blobs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobOwner {
    /// Le corps d'une ligne de la file d'envoi.
    Outgoing(OutboxId),
    /// Une pièce jointe d'un brouillon.
    Draft(DraftId),
}

/// Une ligne de liste : ce qu'il faut pour afficher un message sans ouvrir son blob.
///
/// Assez petite pour qu'en paginer 100 000 reste indolore — critère 2.
#[derive(Debug, Clone)]
pub struct ListItem {
    /// Identifiant interne.
    pub id: MessageId,
    /// L'identité du contenu, pour aller lire le corps.
    pub blob: BlobHash,
    /// Date en secondes Unix.
    pub date: i64,
    /// Adresse de l'expéditeur, en minuscules.
    pub from_addr: String,
    /// Nom affiché de l'expéditeur.
    pub from_name: Option<String>,
    /// Sujet décodé.
    pub subject: String,
    /// Vrai si le message déclare des pièces jointes.
    pub has_attachments: bool,
    /// Les drapeaux **de cette référence**, pas du message.
    pub flags: MessageFlags,
}

/// Tout ce dont l'indexation a besoin pour un message, en une ligne.
///
/// Les dossiers sont pré-joints en une chaîne : l'index plein texte veut un champ texte, et
/// faire une requête par message pour ses dossiers multiplierait par deux le nombre d'allers
/// vers SQLite sur 73 000 messages.
#[derive(Debug, Clone)]
pub struct IndexRow {
    /// Identifiant interne.
    pub id: MessageId,
    /// L'identité du contenu, pour aller relire le corps.
    pub blob: BlobHash,
    /// Sujet décodé.
    pub subject: String,
    /// Adresse de l'expéditeur.
    pub from_addr: String,
    /// Nom affiché de l'expéditeur.
    pub from_name: Option<String>,
    /// Date en secondes Unix.
    pub date: i64,
    /// Les chemins des dossiers qui référencent ce message, séparés par une espace.
    pub folders: String,
    /// La révision du texte des pièces jointes au moment de la lecture — `SCHEMA_V17`. Le
    /// marquage la redonne : un texte de PDF rangé pendant la passe la fait monter, et le message
    /// reste à refaire au lieu d'être marqué avec un document qui ne le porte pas.
    pub attach_rev: i64,
}

/// Les deux comptes que le contrôle du critère 9 compare, lus ensemble — voir
/// [`Store::vector_counts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorCounts {
    /// Tous les messages du store.
    pub messages: u64,
    /// Ceux qui n'ont pas encore de vecteur.
    pub unvectorised: u64,
}

impl VectorCounts {
    /// Ceux qui se disent vectorisés.
    #[must_use]
    pub const fn marked(&self) -> u64 {
        self.messages.saturating_sub(self.unvectorised)
    }
}

/// Ce dont la passe de vectorisation a besoin pour un message.
///
/// ## Pourquoi elle n'est pas [`IndexRow`]
///
/// Deux champs de moins, et c'est le point : l'index plein texte joint les **dossiers** de chaque
/// message, ce qui coûte un `LEFT JOIN` et un `GROUP BY` sur 73 000 lignes. Un embedding ne sait
/// rien faire d'un chemin de dossier — « Archives/2019 » n'est pas du sens, c'est un rangement —
/// donc le payer serait payer pour rien. La date non plus n'entre pas dans le vecteur : la
/// recherche sémantique rend un classement de proximité, et le filtre temporel — « de l'an
/// dernier » — appartient à la requête, pas au sens du message.
///
/// Ce qui reste est ce qui porte du sens et tient dans la fenêtre du modèle : le sujet, le nom de
/// l'expéditeur, et de quoi aller relire le corps.
#[derive(Debug, Clone)]
pub struct VectorRow {
    /// Identifiant interne.
    pub id: MessageId,
    /// L'identité du contenu, pour aller relire le corps.
    pub blob: BlobHash,
    /// Sujet décodé.
    pub subject: String,
    /// Nom affiché de l'expéditeur, s'il en a un.
    ///
    /// Le nom et non l'adresse : « Plomberie Martin » est du langage, `contact@pm-92.fr` est un
    /// identifiant. Une adresse découpée en tokens par un modèle multilingue produit du bruit
    /// qui dilue la moyenne du message — c'est exactement ce que la fenêtre courte interdit de
    /// se permettre.
    pub from_name: Option<String>,
    /// La révision du texte des pièces jointes — voir [`IndexRow::attach_rev`].
    pub attach_rev: i64,
}

/// Un message dont les pièces jointes sont à lire — `SCHEMA_V17`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanRow {
    /// Identifiant interne.
    pub id: MessageId,
    /// L'identité du contenu : c'est elle que l'enfant relit, et elle que l'écriture du résultat
    /// redonne, pour qu'un identifiant réutilisé ne reçoive jamais les pièces d'un autre message.
    pub blob: BlobHash,
    /// Taille du message stocké, pour écarter avant analyse un message trop gros.
    pub size: u64,
}

/// Ce dont la passe de threading a besoin pour un message.
#[derive(Debug, Clone)]
pub struct ThreadRow {
    /// Identifiant interne.
    pub id: MessageId,
    /// L'identité du contenu, pour relire `References` et `In-Reply-To`.
    pub blob: BlobHash,
    /// L'en-tête `Message-ID`, s'il était présent.
    pub rfc822_id: Option<String>,
    /// Date en secondes Unix.
    pub date: i64,
    /// Sujet décodé, avant normalisation.
    pub subject: String,
}
/// Le curseur de pagination : la position du dernier élément rendu.
///
/// `(date, id)` et pas seulement `date` : plusieurs messages partagent la même seconde, et
/// paginer sur une clé non unique saute ou répète des lignes à la frontière des pages.
pub type Cursor = (i64, MessageId);

/// L'état du store, pour `mail stats`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// Comptes connus.
    pub accounts: u64,
    /// Dossiers connus.
    pub folders: u64,
    /// Contenus distincts stockés.
    pub messages: u64,
    /// Références — toujours ≥ `messages` si la dédup fonctionne.
    pub refs: u64,
    /// Copies côté serveur : une par UID connu.
    ///
    /// Toujours ≥ `refs` restreint aux dossiers synchronisés, et l'écart est le nombre de
    /// contenus qu'un serveur détient en double dans un même dossier. Zéro sur un store qui
    /// ne vient que d'un import mbox.
    pub copies: u64,
    /// Messages que la passe de threading n'a pas encore traités.
    pub unthreaded: u64,
    /// Somme des tailles RFC 5322, avant compression.
    pub raw_bytes: u64,
}

impl StoreStats {
    /// Références par message. Au-dessus de 1, la dédup a servi à quelque chose.
    #[must_use]
    pub fn refs_per_message(&self) -> f64 {
        if self.messages == 0 {
            return 0.0;
        }
        self.refs as f64 / self.messages as f64
    }
}

impl Store {
    /// Tous les dossiers, triés par compte puis par chemin.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn folders(&self) -> Result<Vec<Folder>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT id, account_id, path, kind FROM folders ORDER BY account_id, path",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Folder {
                id: FolderId(row.get(0)?),
                account: crate::model::AccountId(row.get(1)?),
                path: row.get(2)?,
                kind: FolderKind::from_str_lossy(&row.get::<_, String>(3)?),
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Une page de messages d'un dossier, du plus récent au plus ancien.
    ///
    /// `after` est le curseur de la page précédente ; `None` pour la première page.
    ///
    /// **Pagination par clé, jamais `OFFSET`.** Un `OFFSET 50000` demande à SQLite de lire
    /// 50 000 lignes pour en jeter 49 950 ; la page 1000 coûterait alors mille fois la
    /// page 1. Ici toutes les pages coûtent la même chose, et c'est ce qui rend le critère 2
    /// atteignable.
    ///
    /// **Par la vue `shown_refs`** (`SCHEMA_V19`) : un message dont le déplacement est demandé
    /// quitte la liste au geste, sans que `refs` cesse d'être dérivée du serveur. SQLite aplatit
    /// la vue, et la page reste servie par `refs_folder_date` — un test le vérifie.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn page(
        &self,
        folder: FolderId,
        after: Option<Cursor>,
        limit: u32,
    ) -> Result<Vec<ListItem>> {
        // Le curseur absent est représenté par la borne haute : `(date, id) < (MAX, MAX)`
        // est vrai pour toute ligne, donc une seule requête sert les deux cas et le plan
        // d'exécution reste identique d'une page à l'autre.
        let (date, id) = after.map_or((i64::MAX, i64::MAX), |(d, i)| (d, i.0));

        let mut statement = self.connection().prepare_cached(
            "SELECT m.id, m.blob_hash, r.date, m.from_addr, m.from_name, m.subject,
                    m.has_attachments, r.flags
             FROM shown_refs r
             JOIN messages m ON m.id = r.message_id
             WHERE r.folder_id = ?1 AND (r.date, r.message_id) < (?2, ?3)
             ORDER BY r.date DESC, r.message_id DESC
             LIMIT ?4",
        )?;

        let rows = statement.query_map(params![folder.0, date, id, limit], |row| {
            let hash: Vec<u8> = row.get(1)?;
            Ok(ListItem {
                id: MessageId(row.get(0)?),
                blob: blob_hash(&hash),
                date: row.get(2)?,
                from_addr: row.get(3)?,
                from_name: row.get(4)?,
                subject: row.get(5)?,
                has_attachments: row.get::<_, i64>(6)? != 0,
                flags: MessageFlags::from_bits_truncate(row.get(7)?),
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Le curseur à passer pour obtenir la page suivante.
    #[must_use]
    pub fn next_cursor(page: &[ListItem]) -> Option<Cursor> {
        page.last().map(|item| (item.date, item.id))
    }

    /// Un message par son identifiant, sans ses drapeaux.
    ///
    /// Les drapeaux appartiennent à une référence, donc à un dossier : un message vu hors
    /// d'un dossier — un résultat de recherche, par exemple — n'en a pas un jeu unique.
    /// [`ListItem::flags`] est alors vide, et c'est honnête plutôt que d'en inventer.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn message(&self, id: MessageId) -> Result<Option<ListItem>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT id, blob_hash, date, from_addr, from_name, subject, has_attachments
             FROM messages WHERE id = ?1",
        )?;
        let found = statement
            .query_row([id.0], |row| {
                let hash: Vec<u8> = row.get(1)?;
                Ok(ListItem {
                    id: MessageId(row.get(0)?),
                    blob: blob_hash(&hash),
                    date: row.get(2)?,
                    from_addr: row.get(3)?,
                    from_name: row.get(4)?,
                    subject: row.get(5)?,
                    has_attachments: row.get::<_, i64>(6)? != 0,
                    flags: MessageFlags::empty(),
                })
            })
            .optional()?;
        Ok(found)
    }

    /// Les messages que l'index plein texte n'a pas encore vus, au plus `limit`.
    ///
    /// Même forme que `uncounted_for_contacts`, et même raison : la passe tourne après chaque
    /// moisson, donc elle ne doit pas charger le corpus pour trois messages.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn unindexed(&self, limit: usize) -> Result<Vec<IndexRow>> {
        // Les dossiers sont joints comme dans `all_for_indexing` : le champ `folder` de l'index
        // les contient, et une passe incrémentale qui les omettrait rendrait des documents
        // différents de ceux d'une reconstruction.
        let mut statement = self.connection().prepare_cached(
            "SELECT m.id, m.blob_hash, m.subject, m.from_addr, m.from_name, m.date,
                    COALESCE(GROUP_CONCAT(f.path, ' '), ''), m.attach_rev
             FROM messages m
             LEFT JOIN refs r ON r.message_id = m.id
             LEFT JOIN folders f ON f.id = r.folder_id
             WHERE m.indexed = 0
             GROUP BY m.id
             ORDER BY m.id
             LIMIT ?1",
        )?;
        let rows = statement.query_map([i64::try_from(limit).unwrap_or(i64::MAX)], index_row)?;
        collect(rows)
    }

    /// Un message à indexer, par son identifiant — la même ligne que [`Self::unindexed`].
    pub(crate) fn index_row(&self, id: MessageId) -> Result<Option<IndexRow>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT m.id, m.blob_hash, m.subject, m.from_addr, m.from_name, m.date,
                    COALESCE(GROUP_CONCAT(f.path, ' '), ''), m.attach_rev
             FROM messages m
             LEFT JOIN refs r ON r.message_id = m.id
             LEFT JOIN folders f ON f.id = r.folder_id
             WHERE m.id = ?1
             GROUP BY m.id",
        )?;
        Ok(statement.query_row([id.0], index_row).optional()?)
    }

    /// L'empreinte de chaque message telle que l'index la range, et s'il se dit indexé.
    pub(crate) fn index_stamps(&self) -> Result<Vec<(MessageId, i64, bool)>> {
        let mut statement = self
            .connection()
            .prepare("SELECT id, blob_hash, attach_rev, indexed FROM messages ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            let hash: Vec<u8> = row.get(1)?;
            let stamp = crate::index::schema::stamp(blob_hash(&hash), row.get(2)?);
            Ok((MessageId(row.get(0)?), stamp, row.get::<_, i64>(3)? != 0))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Combien de messages restent à indexer.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn unindexed_total(&self) -> Result<u64> {
        let count: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM messages WHERE indexed = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Combien de messages se disent indexés.
    ///
    /// Sert au seul contrôle de cohérence entre les deux magasins : un index vide alors que des
    /// messages se disent indexés veut dire que l'index a été recréé sous les pieds du store.
    /// Voir `SCHEMA_V12`.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn indexed_count(&self) -> Result<u64> {
        let count: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM messages WHERE indexed = 1",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Marque des messages comme indexés.
    ///
    /// **À n'appeler qu'après le `commit` de l'index.** L'ordre est celui qui rend une coupure
    /// sans dommage : un lot indexé puis non marqué sera réindexé — sans effet, l'écriture
    /// remplaçant le document par son identifiant — alors qu'un lot marqué puis non indexé
    /// serait introuvable pour toujours.
    ///
    /// **Conditionnel à la révision des pièces lue avec la ligne** — `SCHEMA_V17`. Un texte de PDF
    /// rangé pendant la passe fait monter `attach_rev` et remet le message à indexer ; un marquage
    /// inconditionnel l'effacerait, et le message garderait pour toujours un document sans son PDF.
    /// Une ligne qui ne correspond plus n'est pas marquée : elle revient à la passe suivante, qui la
    /// refait — sans effet de bord, le document étant remplacé par son identifiant.
    ///
    /// Rend combien de messages ont été marqués.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn mark_indexed(&self, done: &[(MessageId, i64)]) -> Result<usize> {
        let tx = self.connection().unchecked_transaction()?;
        let mut marked = 0;
        {
            let mut statement = tx.prepare_cached(
                "UPDATE messages SET indexed = 1 WHERE id = ?1 AND attach_rev = ?2",
            )?;
            for (id, revision) in done {
                marked += statement.execute(params![id.0, revision])?;
            }
        }
        tx.commit()?;
        Ok(marked)
    }

    /// Remet tous les messages à « pas encore indexé ».
    ///
    /// Le premier pas d'une reconstruction, et le remède quand l'index a été recréé sans que le
    /// store le sache.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn reset_indexed(&self) -> Result<()> {
        self.connection()
            .execute("UPDATE messages SET indexed = 0", [])?;
        Ok(())
    }

    /// Un message par l'identité de son contenu.
    ///
    /// ## Pourquoi cette porte existe
    ///
    /// `messages.id` est un `rowid` : il est attribué à l'import, donc **un réimport le change**.
    /// Tout ce qui doit désigner un message au-delà de la vie d'un store — un jeu de requêtes de
    /// référence, un rapport, un signet — doit le désigner par son contenu.
    ///
    /// Le coût de ne pas l'avoir a été payé le 2026-09-21 : la vérité terrain du critère 1
    /// nommait ses cibles par leur identifiant, le store a été réimporté, et les 22 cibles
    /// pointaient sur d'autres messages. Elles **existaient** toutes, donc le contrôle qui
    /// vérifiait leur existence ne voyait rien.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn message_by_blob(&self, blob: BlobHash) -> Result<Option<MessageId>> {
        let found = self
            .connection()
            .prepare_cached("SELECT id FROM messages WHERE blob_hash = ?1")?
            .query_row([blob.as_bytes().as_slice()], |row| {
                Ok(MessageId(row.get(0)?))
            })
            .optional()?;
        Ok(found)
    }

    /// Les messages qui n'ont pas encore de vecteur, au plus `limit`.
    ///
    /// Même forme que [`Self::unindexed`], sans la jointure des dossiers — voir [`VectorRow`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn unvectorised(&self, limit: usize) -> Result<Vec<VectorRow>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT id, blob_hash, subject, from_name, attach_rev
             FROM messages
             WHERE vectorised = 0
             ORDER BY id
             LIMIT ?1",
        )?;
        let rows = statement.query_map([i64::try_from(limit).unwrap_or(i64::MAX)], vector_row)?;
        collect(rows)
    }

    /// Combien de messages restent à vectoriser.
    ///
    /// La question la moins chère de la passe, et celle qui doit passer en premier : un `COUNT`
    /// sur colonne indexée coûte des microsecondes, là où charger le modèle en coûte cinquante
    /// millions. C'est la leçon du 2026-09-11 sur la passe d'index à vide, appliquée avant
    /// d'avoir le défaut.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn unvectorised_total(&self) -> Result<u64> {
        let count: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM messages WHERE vectorised = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Le nombre de messages et celui des messages à vectoriser, **lus dans un même instantané**.
    ///
    /// Sert le contrôle de cohérence entre les deux magasins — critère 9 de `docs/PHASE-4.md` :
    /// les messages marqués, par différence, se comparent au nombre de records du magasin de
    /// vecteurs. Voir `SCHEMA_V14`.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn vector_counts(&self) -> Result<VectorCounts> {
        // **Une seule instruction**, donc une seule lecture du journal WAL. Deux `COUNT` séparés
        // prenaient chacun leur instantané, et une moisson qui validait entre les deux faisait
        // compter des messages « marqués » qui n'existaient pas au premier : la passe concluait à
        // un magasin plus court que ses drapeaux, l'effaçait, et repartait pour quatre heures.
        // Trouvé par une relecture le 2026-09-25 — 112 faux positifs sur 23 198 appels, en quatre
        // secondes de moisson simulée. Chaque sous-requête garde son index.
        let (messages, unvectorised): (i64, i64) = self.connection().query_row(
            "SELECT (SELECT COUNT(*) FROM messages),
                    (SELECT COUNT(*) FROM messages WHERE vectorised = 0)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(VectorCounts {
            messages: u64::try_from(messages).unwrap_or(0),
            unvectorised: u64::try_from(unvectorised).unwrap_or(0),
        })
    }

    /// Combien de messages se disent vectorisés.
    ///
    /// Non servi par l'index partiel de `SCHEMA_V14`, qui ne porte que les messages **à** faire ;
    /// [`Self::vector_counts`] est la question bon marché.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn vectorised_count(&self) -> Result<u64> {
        let count: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM messages WHERE vectorised = 1",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Marque des messages comme vectorisés.
    ///
    /// **À n'appeler qu'après que les vecteurs sont sur le disque** — `VectorWriter::sync`. Le
    /// même ordre que [`Self::mark_indexed`], et il est sûr pour la même raison : le magasin est
    /// en ajout seul et sa relecture garde le dernier record d'un message, donc revectoriser ne
    /// fait rien. L'ordre inverse laisserait un message sans vecteur, marqué comme en ayant un,
    /// et il ne sortirait plus jamais d'une recherche sémantique.
    ///
    /// **Conditionnel à la révision des pièces**, pour la raison écrite à [`Self::mark_indexed`] :
    /// le texte d'un PDF rangé pendant la passe — ou pendant un lot confié à l'enfant de la
    /// recherche — remet le message à vectoriser, et ce marquage-ci ne doit pas l'effacer.
    ///
    /// Rend combien de messages ont été marqués.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn mark_vectorised(&self, done: &[(MessageId, i64)]) -> Result<usize> {
        let tx = self.connection().unchecked_transaction()?;
        let mut marked = 0;
        {
            let mut statement = tx.prepare_cached(
                "UPDATE messages SET vectorised = 1 WHERE id = ?1 AND attach_rev = ?2",
            )?;
            for (id, revision) in done {
                marked += statement.execute(params![id.0, revision])?;
            }
        }
        tx.commit()?;
        Ok(marked)
    }

    /// Le texte des PDF joints d'un message, dans l'ordre de ses pièces, et la révision qui va
    /// avec — **lus dans une même instruction**, donc un même instantané.
    ///
    /// C'est l'unique porte par laquelle l'index plein texte et la composition du texte vectorisé
    /// voient ce texte : la règle « les deux index voient le même texte » tient par cette fonction.
    /// La révision rendue est celle des textes rendus, et c'est elle que le marquage redonne.
    ///
    /// Les textes se décompressent **un à la fois**, et s'arrêtent au plafond : un message qui
    /// porte neuf PDF ne coûte jamais neuf fois 256 Kio quand on n'en gardera que la moitié de
    /// deux mille caractères. Un texte illisible — compression abîmée — est sauté, pas une erreur :
    /// il ne doit pas empêcher le message d'être indexé.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn attachment_texts(&self, id: MessageId, ceiling: usize) -> Result<(i64, Vec<String>)> {
        let mut statement = self.connection().prepare_cached(
            "SELECT m.attach_rev, p.text
             FROM messages m
             LEFT JOIN message_pdfs p
                    ON p.message_id = m.id AND p.state = ?2 AND p.text IS NOT NULL
             WHERE m.id = ?1
             ORDER BY p.rank",
        )?;
        let mut rows = statement.query(params![id.0, crate::attachtext::PdfState::Text as i64])?;
        let mut revision = 0;
        let mut texts = Vec::new();
        let mut used = 0usize;
        while let Some(row) = rows.next()? {
            revision = row.get(0)?;
            let Some(compressed) = row.get::<_, Option<Vec<u8>>>(1)? else {
                continue;
            };
            if used >= ceiling {
                continue;
            }
            let Some(text) = crate::attachtext::unpack(&compressed) else {
                tracing::warn!(id = id.0, "texte de PDF rangé illisible, sauté");
                continue;
            };
            used = used.saturating_add(text.len());
            texts.push(text);
        }
        Ok((revision, texts))
    }

    /// Les messages dont les pièces jointes n'ont pas encore été lues, **les plus récents
    /// d'abord**, au plus `limit`.
    ///
    /// Les plus récents d'abord : pendant le premier passage sur un store existant — des dizaines
    /// de milliers de messages anciens —, le courrier qui arrive passe devant, au lieu d'attendre
    /// derrière tout l'arriéré.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn unscanned(&self, limit: usize) -> Result<Vec<ScanRow>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT id, blob_hash, size FROM messages
             WHERE attachments_scanned = 0
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = statement.query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
            let hash: Vec<u8> = row.get(1)?;
            Ok(ScanRow {
                id: MessageId(row.get(0)?),
                blob: blob_hash(&hash),
                size: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
            })
        })?;
        collect(rows)
    }

    /// Combien de messages restent à lire pour leurs pièces jointes — la question la moins chère,
    /// posée avant toute autre.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn unscanned_total(&self) -> Result<u64> {
        let count: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM messages WHERE attachments_scanned = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Remet tous les messages à « pas encore vectorisé ».
    ///
    /// Le premier pas d'une passe complète, et le remède quand le magasin a été perdu ou refusé.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn reset_vectorised(&self) -> Result<()> {
        self.connection()
            .execute("UPDATE messages SET vectorised = 0", [])?;
        Ok(())
    }

    /// La taille des octets RFC 5322 d'un message, telle que l'import l'a relevée.
    ///
    /// Séparée de [`Self::message`] parce qu'un seul appelant en a besoin — la vue « source du
    /// message », qui doit dire de combien elle tronque — et que l'ajouter à [`ListItem`] la
    /// ferait lire par la pagination, qui la traverse cent mille fois sans jamais s'en servir.
    ///
    /// La relire du blob coûterait une décompression complète pour compter des octets que
    /// l'index connaît déjà.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn message_size(&self, id: MessageId) -> Result<Option<u64>> {
        let mut statement = self
            .connection()
            .prepare_cached("SELECT size FROM messages WHERE id = ?1")?;
        let found = statement
            .query_row([id.0], |row| row.get::<_, i64>(0))
            .optional()?;
        Ok(found.map(|size| u64::try_from(size).unwrap_or(0)))
    }

    /// L'en-tête `Message-ID` d'un message, tel que la moisson l'a lu — sans ses chevrons, comme
    /// `mail-parser` le rend. `None` pour un message inconnu ou qui n'en a pas.
    ///
    /// Pour la poussée des déplacements, qui cherche par lui une copie que ni `COPYUID` ni la
    /// taille ne désignent. Ce n'est **pas** un identifiant : deux messages peuvent le partager.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn rfc822_id(&self, id: MessageId) -> Result<Option<String>> {
        let mut statement = self
            .connection()
            .prepare_cached("SELECT message_id FROM messages WHERE id = ?1")?;
        let found: Option<Option<String>> =
            statement.query_row([id.0], |row| row.get(0)).optional()?;
        Ok(found.flatten().filter(|it| !it.trim().is_empty()))
    }

    /// Tout ce dont la passe de threading a besoin, dans l'ordre chronologique.
    ///
    /// Trié par date puis par identifiant : la racine d'un fil est son message le plus
    /// ancien, et lire dans l'ordre évite de trier 73 000 lignes en mémoire ensuite.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn all_for_threading(&self) -> Result<Vec<ThreadRow>> {
        let mut statement = self.connection().prepare(
            "SELECT id, blob_hash, message_id, date, subject
             FROM messages ORDER BY date, id",
        )?;
        let rows = statement.query_map([], |row| {
            let hash: Vec<u8> = row.get(1)?;
            Ok(ThreadRow {
                id: MessageId(row.get(0)?),
                blob: blob_hash(&hash),
                rfc822_id: row.get(2)?,
                date: row.get(3)?,
                subject: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
    /// Références pointant vers un message qui n'existe pas.
    ///
    /// Devrait toujours valoir zéro : la clé étrangère l'interdit. Le vérifier quand même,
    /// parce qu'un store ouvert par un binaire qui aurait oublié `PRAGMA foreign_keys` peut
    /// en avoir créé, et qu'une incohérence silencieuse est pire qu'une contrainte violée.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn dangling_refs(&self) -> Result<u64> {
        let value: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM refs r
             WHERE NOT EXISTS (SELECT 1 FROM messages m WHERE m.id = r.message_id)",
            [],
            |row| row.get(0),
        )?;
        Ok(value.unsigned_abs())
    }

    /// Les blobs présents sur le disque que **plus aucun message ne désigne**.
    ///
    /// ## Le symétrique de [`Store::missing_blobs`], et il manquait
    ///
    /// `missing_blobs` répond à « un message dont le contenu a disparu ». Celui-ci répond à
    /// l'inverse : « un contenu que rien ne réclame ». Les deux sont possibles parce que les
    /// blobs vivent **hors** de SQLite, donc hors de ses transactions — un `ROLLBACK` n'efface
    /// pas un fichier.
    ///
    /// Trouvé manquant le 2026-09-09, en vérifiant une affirmation écrite dans `mailsync` :
    /// elle disait que `mail doctor` savait déjà les compter. Il ne savait compter que les
    /// *références* orphelines.
    ///
    /// ## Ce que ça ne fait pas
    ///
    /// Ça compte, ça n'efface rien. Un blob non référencé n'est pas une perte de courrier —
    /// c'est de la place — et le supprimer demande de décider qu'aucun import en cours ne va le
    /// réclamer dans la seconde. Le ramassage sera une action explicite.
    ///
    /// ## Le coût
    ///
    /// Un passage sur les noms de fichiers — aucun contenu lu — et un ensemble d'empreintes en
    /// mémoire : 32 octets par message, soit ~1,5 Mo pour les 48 532 du corpus réel. C'est le
    /// même ordre que le `Vec` de `all_for_indexing`, et c'est assumé pour la même raison :
    /// comparer deux ensembles demande d'en tenir un.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] si l'index est illisible, [`crate::Error::Io`] si
    /// l'arborescence des blobs l'est.
    pub fn orphan_blobs(&self) -> Result<u64> {
        let known = self.named_blobs()?;
        let mut orphans = 0_u64;
        self.blobs.for_each_hash(&mut |hash| {
            if !known.contains(hash.as_bytes()) {
                orphans += 1;
            }
            Ok(())
        })?;
        Ok(orphans)
    }

    /// Les empreintes que le store désigne, toutes tables confondues ([`BLOB_TABLES`]).
    ///
    /// Une seule définition pour le compte et la purge : ils en ont eu deux, et l'écart s'est vu
    /// à la première purge sur le store réel — 6 orphelins comptés, 4 supprimés.
    fn named_blobs(&self) -> Result<std::collections::HashSet<[u8; 32]>> {
        let mut named = std::collections::HashSet::new();
        for table in BLOB_TABLES {
            let mut statement = self
                .connection()
                .prepare(&format!("SELECT blob_hash FROM {table}"))?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let bytes: Vec<u8> = row.get(0)?;
                named.insert(*blob_hash(&bytes).as_bytes());
            }
        }
        Ok(named)
    }

    /// Les envois et les brouillons dont un blob a disparu.
    ///
    /// À part de [`Store::missing_blobs`], qui compte des **messages** — la couverture de l'index
    /// en dépend — et dont le remède est la réimportation. Ici il n'y en a pas : le corps d'un
    /// message en file, la pièce d'un brouillon, n'existent nulle part ailleurs.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn missing_outgoing_blobs(&self) -> Result<Vec<BlobOwner>> {
        let mut missing = Vec::new();
        for (sql, draft) in [
            ("SELECT id, blob_hash FROM outbox ORDER BY id", false),
            (
                "SELECT draft_id, blob_hash FROM draft_attachments ORDER BY draft_id, rank",
                true,
            ),
        ] {
            let mut statement = self.connection().prepare(sql)?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let bytes: Vec<u8> = row.get(1)?;
                if !self.blobs().contains(blob_hash(&bytes))? {
                    let id = row.get(0)?;
                    missing.push(if draft {
                        BlobOwner::Draft(DraftId(id))
                    } else {
                        BlobOwner::Outgoing(OutboxId(id))
                    });
                }
            }
        }
        Ok(missing)
    }

    /// Les temporaires laissés dans `blobs/tmp` par un processus mort, avec leur taille.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Io`] si le répertoire est illisible.
    pub fn stale_temporaries(&self) -> Result<Vec<(camino::Utf8PathBuf, u64)>> {
        self.blobs.stale_temporaries()
    }

    /// Les messages dont le blob a disparu du système de fichiers.
    ///
    /// Aucune contrainte ne peut l'empêcher : les blobs vivent hors de SQLite. C'est
    /// exactement l'état que la position de durabilité de `store::blobs` accepte — un blob
    /// perdu sur coupure d'alimentation est détectable ici et réparable par réimport.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn missing_blobs(&self) -> Result<Vec<MessageId>> {
        let mut statement = self
            .connection()
            .prepare("SELECT id, blob_hash FROM messages ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            let hash: Vec<u8> = row.get(1)?;
            Ok((MessageId(row.get(0)?), blob_hash(&hash)))
        })?;

        let mut missing = Vec::new();
        for row in rows {
            let (id, hash) = row?;
            if !self.blobs().contains(hash)? {
                missing.push(id);
            }
        }
        Ok(missing)
    }

    /// Le fil auquel appartient un message, s'il a été threadé.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn thread_of(&self, message: MessageId) -> Result<Option<ThreadId>> {
        let found: Option<Option<i64>> = self
            .connection()
            .prepare_cached("SELECT thread_id FROM messages WHERE id = ?1")?
            .query_row([message.0], |row| row.get(0))
            .optional()?;
        Ok(found.flatten().map(ThreadId))
    }

    /// Les messages d'un fil, du plus ancien au plus récent.
    ///
    /// Chronologique et non par pertinence : un fil se lit dans l'ordre où il s'est écrit.
    /// Les drapeaux sont vides — ils appartiennent à une référence, donc à un dossier, et un
    /// fil traverse les dossiers.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn thread_messages(&self, thread: ThreadId) -> Result<Vec<ListItem>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT id, blob_hash, date, from_addr, from_name, subject, has_attachments
             FROM messages WHERE thread_id = ?1 ORDER BY date, id",
        )?;
        let rows = statement.query_map([thread.0], |row| {
            let hash: Vec<u8> = row.get(1)?;
            Ok(ListItem {
                id: MessageId(row.get(0)?),
                blob: blob_hash(&hash),
                date: row.get(2)?,
                from_addr: row.get(3)?,
                from_name: row.get(4)?,
                subject: row.get(5)?,
                has_attachments: row.get::<_, i64>(6)? != 0,
                flags: MessageFlags::empty(),
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Les dossiers qui référencent un message, avec les drapeaux propres à chacun.
    ///
    /// Un message présent dans `INBOX` et dans l'archive rend deux entrées — c'est
    /// exactement ce que la dédup rend visible, et un client a besoin de le savoir.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn folders_of(&self, message: MessageId) -> Result<Vec<(String, MessageFlags)>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT f.path, r.flags FROM refs r
             JOIN folders f ON f.id = r.folder_id
             WHERE r.message_id = ?1 ORDER BY f.path",
        )?;
        let rows = statement.query_map([message.0], |row| {
            Ok((
                row.get::<_, String>(0)?,
                MessageFlags::from_bits_truncate(row.get(1)?),
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Vrai si un serveur a une copie connue de ce message. Sans elle, rien ne se range : c'est la
    /// question de `store::filing`, posée avant le geste.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn has_server_copy(&self, message: MessageId) -> Result<bool> {
        Ok(self
            .connection()
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM remote_uids WHERE message_id = ?1)")?
            .query_row([message.0], |row| row.get(0))?)
    }

    /// Les comptes connus : identifiant, type, nom affiché.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn accounts(&self) -> Result<Vec<(crate::model::AccountId, String, String)>> {
        let mut statement = self
            .connection()
            .prepare_cached("SELECT id, kind, display_name FROM accounts ORDER BY display_name")?;
        let rows = statement.query_map([], |row| {
            Ok((
                crate::model::AccountId(row.get(0)?),
                row.get(1)?,
                row.get(2)?,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// La signature d'un compte, si elle est lisible.
    ///
    /// ## Une colonne illisible rend `None`, et n'est pas une erreur
    ///
    /// Trois cas donnent `None` et se ressemblent volontairement : le compte n'a pas de
    /// signature, le compte n'existe pas, la colonne porte quelque chose que ce binaire ne sait
    /// pas relire. Le troisième est le seul intéressant, et il est traité comme les deux autres
    /// pour une raison précise : **une signature abîmée ne doit pas empêcher d'écrire un
    /// message.** Refuser ici ferait échouer la fenêtre de rédaction sur un champ décoratif.
    ///
    /// Ce qui est relu est passé par `normalise` : le document peut venir d'octets que ce code
    /// n'a pas écrits, donc ses invariants — une nature par ligne, des intervalles triés et
    /// disjoints — sont rétablis plutôt que supposés.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] si le store est illisible. Le contenu de la colonne, lui, ne
    /// produit jamais d'erreur.
    pub fn signature(
        &self,
        account: crate::model::AccountId,
    ) -> Result<Option<mailhtml::rich::Document>> {
        let rangee: Option<Option<String>> = self
            .connection()
            .prepare_cached("SELECT signature FROM accounts WHERE id = ?1")?
            .query_row(rusqlite::params![account.0], |row| row.get(0))
            .optional()?;
        let Some(Some(rangee)) = rangee else {
            return Ok(None);
        };
        let Ok(mut document) = serde_json::from_str::<mailhtml::rich::Document>(&rangee) else {
            tracing::warn!(
                account = account.0,
                "signature illisible dans le store, ignorée"
            );
            return Ok(None);
        };
        document.normalise();
        Ok((!document.is_empty()).then_some(document))
    }

    /// Les comptes, en entier, serveur compris — **jamais le secret**.
    ///
    /// ## La cohérence entre `kind` et les colonnes de serveur est vérifiée ici
    ///
    /// Le schéma laisse `host`, `port` et le reste nullables : il le faut, un compte mbox n'a
    /// pas de serveur. Rien n'empêche donc, au niveau de SQLite, un compte `imap` sans hôte —
    /// une insertion incomplète, une migration bricolée à la main.
    ///
    /// Cette fonction **refuse** un tel compte ([`crate::Error::InconsistentAccount`]) au lieu
    /// de rendre un `Server` avec un hôte vide. Un hôte vide finirait par être passé à un
    /// résolveur, et « échouer à la connexion » est un diagnostic beaucoup moins utile que
    /// « ce compte est incohérent en base ».
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`], [`crate::Error::UnknownAuth`],
    /// [`crate::Error::UnknownSecurity`], [`crate::Error::InconsistentAccount`].
    pub fn full_accounts(&self) -> Result<Vec<crate::model::Account>> {
        self.each_account()?.into_iter().collect()
    }

    /// Les comptes qui se lisent, chaque refus dit au journal avec son compte.
    ///
    /// [`Self::full_accounts`] refuse tout dès qu'un compte est incohérent, et c'est juste pour
    /// qui veut **tous** les comptes — `mail account list` doit dire que la base est abîmée. Une
    /// tâche qui sert chaque compte pour lui-même — la veille `IDLE`, le facteur — ne doit pas
    /// s'éteindre pour tous à cause d'un seul : elle prend ceux qui se lisent et dit les autres.
    /// Trouvé le 2026-10-09 sur le corpus de mesure, qui porte un compte `imap` sans hôte.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] si la table ne se lit pas ; un compte refusé est seulement
    /// écarté.
    pub fn usable_accounts(&self) -> Result<Vec<crate::model::Account>> {
        Ok(self
            .each_account()?
            .into_iter()
            .filter_map(|it| match it {
                Ok(account) => Some(account),
                Err(source) => {
                    tracing::warn!(%source, "compte écarté : incohérent en base");
                    None
                }
            })
            .collect())
    }

    /// Chaque compte, **ou la raison pour laquelle il est refusé** : un résultat par compte.
    ///
    /// La forme brute de [`Self::usable_accounts`], pour qui doit montrer les refus.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`] si la table ne se lit pas.
    pub fn each_account(&self) -> Result<Vec<Result<crate::model::Account>>> {
        use crate::model::{Account, AccountId, AccountKind, AuthKind, Security, Server};

        let mut statement = self.connection().prepare_cached(
            "SELECT id, kind, display_name, host, port, username, auth, security, enabled,
                    smtp_host, smtp_port, smtp_username, smtp_auth, smtp_security
             FROM accounts ORDER BY display_name",
        )?;

        // Les colonnes sortent brutes dans une structure locale, et la validation se fait hors
        // de la fermeture : une erreur de `rusqlite` et une erreur de cohérence ne sont pas la
        // même chose, et `query_map` ne sait rendre que la première.
        //
        // Une structure et non un tuple : à quatorze colonnes, un tuple ne se relit plus, et
        // une inversion de deux `Option<String>` voisines passerait le compilateur.
        struct Raw {
            id: i64,
            kind: String,
            display_name: String,
            host: Option<String>,
            port: Option<i64>,
            username: Option<String>,
            auth: Option<String>,
            security: Option<String>,
            enabled: bool,
            smtp_host: Option<String>,
            smtp_port: Option<i64>,
            smtp_username: Option<String>,
            smtp_auth: Option<String>,
            smtp_security: Option<String>,
        }

        let rows: Vec<Raw> = statement
            .query_map([], |row| {
                Ok(Raw {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    display_name: row.get(2)?,
                    host: row.get(3)?,
                    port: row.get(4)?,
                    username: row.get(5)?,
                    auth: row.get(6)?,
                    security: row.get(7)?,
                    enabled: row.get(8)?,
                    smtp_host: row.get(9)?,
                    smtp_port: row.get(10)?,
                    smtp_username: row.get(11)?,
                    smtp_auth: row.get(12)?,
                    smtp_security: row.get(13)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        /// Un compte depuis ses colonnes brutes, ou la raison de le refuser.
        fn account_from(raw: Raw) -> Result<Account> {
            let id = raw.id;
            let kind = AccountKind::from_str_lossy(&raw.kind);
            let missing = |what: &str| crate::Error::InconsistentAccount {
                account: id,
                reason: format!("compte imap sans {what}"),
            };
            let server = match kind {
                AccountKind::Mbox => None,
                AccountKind::Imap => {
                    let host = raw
                        .host
                        .clone()
                        .filter(|it| !it.is_empty())
                        .ok_or_else(|| missing("hôte"))?;
                    let username = raw.username.clone().ok_or_else(|| missing("identifiant"))?;
                    let auth =
                        AuthKind::parse(&raw.auth.clone().ok_or_else(|| missing("mécanisme"))?)?;
                    let security = Security::parse(
                        &raw.security
                            .clone()
                            .ok_or_else(|| missing("mode de chiffrement"))?,
                    )?;
                    // Un port hors de 1..=65535 est une base abîmée, pas une configuration.
                    let port = raw
                        .port
                        .and_then(|it| u16::try_from(it).ok())
                        .filter(|it| *it != 0)
                        .ok_or_else(|| missing("port valide"))?;
                    Some(Server {
                        host,
                        port,
                        username,
                        auth,
                        security,
                    })
                }
            };

            // ## Le serveur de soumission est **tout ou rien**
            //
            // Un `smtp_host` sans `smtp_security` ne dit pas s'il faut du TLS direct ou un
            // `STARTTLS`, et deviner rétrograderait le chiffrement à l'insu de l'utilisateur.
            // Deux colonnes sont donc obligatoires ensemble ; les trois autres se replient sur
            // celles de la lecture, où le repli est sans danger — même identifiant, même
            // mécanisme, même secret.
            //
            // Une configuration à moitié écrite est une **incohérence**, pas une absence : la
            // taire ferait croire à l'utilisateur qu'il a configuré l'envoi.
            let submission = match (&raw.smtp_host, &raw.smtp_security) {
                (None, None) => None,
                (Some(host), Some(security)) if !host.is_empty() => {
                    let security = Security::parse(security)?;
                    let port = raw
                        .smtp_port
                        .and_then(|it| u16::try_from(it).ok())
                        .filter(|it| *it != 0)
                        .unwrap_or_else(|| security.submission_port());
                    let username = raw
                        .smtp_username
                        .clone()
                        .or_else(|| server.as_ref().map(|it| it.username.clone()))
                        .ok_or_else(|| crate::Error::InconsistentAccount {
                            account: id,
                            reason: "serveur de soumission sans identifiant".to_owned(),
                        })?;
                    let auth = match &raw.smtp_auth {
                        Some(label) => AuthKind::parse(label)?,
                        None => server.as_ref().map_or(AuthKind::Password, |it| it.auth),
                    };
                    Some(Server {
                        host: host.clone(),
                        port,
                        username,
                        auth,
                        security,
                    })
                }
                _ => {
                    return Err(crate::Error::InconsistentAccount {
                        account: id,
                        reason: "serveur de soumission à moitié configuré : il faut un hôte \
                                 **et** un mode de chiffrement"
                            .to_owned(),
                    });
                }
            };

            Ok(Account {
                id: AccountId(id),
                kind,
                display_name: raw.display_name,
                server,
                submission,
                enabled: raw.enabled,
            })
        }

        Ok(rows.into_iter().map(account_from).collect())
    }

    /// L'état de synchronisation d'un dossier.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn sync_state(&self, folder: crate::model::FolderId) -> Result<crate::model::SyncState> {
        let mut statement = self.connection().prepare_cached(
            "SELECT remote_name, uidvalidity, uidnext, highest_modseq, synced_at, subscribed
             FROM folders WHERE id = ?1",
        )?;
        let state = statement.query_row([folder.0], |row| {
            Ok(crate::model::SyncState {
                remote_name: row.get::<_, Option<Vec<u8>>>(0)?.unwrap_or_default(),
                uidvalidity: row.get(1)?,
                uidnext: row.get(2)?,
                // Relu en signé — c'est ce que SQLite stocke — puis rendu non signé, comme la
                // RFC 7162 le décrit. Une valeur négative en base est une base abîmée : elle
                // devient `None`, donc « jamais synchronisé », donc une resynchronisation
                // complète. C'est le repli sûr : il refait du travail, il n'en rate pas.
                highest_modseq: row
                    .get::<_, Option<i64>>(3)?
                    .and_then(|it| u64::try_from(it).ok()),
                synced_at: row.get(4)?,
                subscribed: row.get(5)?,
            })
        })?;
        Ok(state)
    }

    /// Les drapeaux de chaque copie d'un contenu dans un dossier.
    ///
    /// Plusieurs valeurs quand le serveur a plusieurs copies du même contenu sous des UID
    /// différents. À passer à [`crate::model::MessageFlags::reduce`].
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn copy_flags(
        &self,
        folder: crate::model::FolderId,
        message: crate::model::MessageId,
    ) -> Result<Vec<crate::model::MessageFlags>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT flags FROM remote_uids WHERE folder_id = ?1 AND message_id = ?2 ORDER BY uid",
        )?;
        let rows = statement.query_map([folder.0, message.0], |row| {
            Ok(crate::model::MessageFlags::from_bits_truncate(row.get(0)?))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Le contenu qu'un UID désigne, s'il est connu.
    ///
    /// Sert à la moisson des drapeaux : une copie déjà connue reçoit ses nouveaux drapeaux
    /// sans qu'on retélécharge son corps.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn copy_message(
        &self,
        folder: crate::model::FolderId,
        uid: u32,
    ) -> Result<Option<MessageId>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT message_id FROM remote_uids WHERE folder_id = ?1 AND uid = ?2",
        )?;
        let found: Option<i64> = statement
            .query_row(params![folder.0, uid], |row| row.get(0))
            .optional()?;
        Ok(found.map(MessageId))
    }

    /// Les UID déjà connus d'un dossier, dans l'ordre croissant.
    ///
    /// **C'est la question de la moisson incrémentale sans `CONDSTORE`** : ce que le serveur
    /// annonce, moins ce qu'on a déjà. Rendus en entier plutôt que paginés parce qu'un UID
    /// fait quatre octets — un dossier de 100 000 messages tient dans 400 Ko, et la moisson a
    /// besoin de l'ensemble pour calculer une différence.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn known_uids(&self, folder: crate::model::FolderId) -> Result<Vec<u32>> {
        let mut statement = self
            .connection()
            .prepare_cached("SELECT uid FROM remote_uids WHERE folder_id = ?1 ORDER BY uid")?;
        let rows = statement.query_map([folder.0], |row| row.get(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Le nombre de copies connues d'un dossier.
    ///
    /// ## Pourquoi un compte et pas [`Store::known_uids`]
    ///
    /// Cette valeur se compare à l'`EXISTS` d'un `EXAMINE` pour savoir si une purge a pu avoir
    /// lieu — voir le balayage dans `mailsync`. La question est « combien », pas « lesquels », et
    /// rapatrier 19 176 entiers pour en prendre la longueur est exactement le genre de coût
    /// qu'on cherche à supprimer ici.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn copies_in(&self, folder: crate::model::FolderId) -> Result<u64> {
        let mut statement = self
            .connection()
            .prepare_cached("SELECT COUNT(*) FROM remote_uids WHERE folder_id = ?1")?;
        let count: i64 = statement.query_row([folder.0], |row| row.get(0))?;
        Ok(count.unsigned_abs())
    }

    /// Le nombre de messages de chaque dossier, en une requête.
    ///
    /// En une requête et non une par dossier : un profil réel a 96 dossiers, et
    /// `list_folders` est appelé à chaque ouverture de client.
    ///
    /// ## Ce que la liste montre, pas ce que `refs` contient
    ///
    /// Un message dont le déplacement est demandé a quitté la liste (`shown_refs`, `SCHEMA_V19`) ;
    /// les compteurs le retirent aussi. Pas par la vue : elle sonderait `moves` pour chacune des
    /// cent mille références, sur une table presque toujours vide. Les références en partance sont
    /// comptées **depuis `moves`** — des couples `(dossier, message)` distincts, puisqu'un message
    /// à deux copies a deux lignes et une seule référence — et soustraites. Le prédicat est celui
    /// de la vue, et un test vérifie que les deux s'accordent.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn folder_counts(&self) -> Result<std::collections::HashMap<FolderId, (u64, u64)>> {
        let counts = |sql: &str| -> Result<std::collections::HashMap<FolderId, (u64, u64)>> {
            let mut statement = self.connection().prepare_cached(sql)?;
            let rows = statement.query_map([], |row| {
                Ok((
                    FolderId(row.get(0)?),
                    (
                        row.get::<_, i64>(1)?.unsigned_abs(),
                        row.get::<_, i64>(2)?.unsigned_abs(),
                    ),
                ))
            })?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        };
        let mut all = counts(
            "SELECT folder_id, COUNT(*), SUM(CASE WHEN flags & 1 = 0 THEN 1 ELSE 0 END)
             FROM refs GROUP BY folder_id",
        )?;
        let leaving = counts(
            "SELECT r.folder_id, COUNT(*), SUM(CASE WHEN r.flags & 1 = 0 THEN 1 ELSE 0 END)
               FROM (SELECT DISTINCT folder_id, message_id FROM moves
                      WHERE state <> 'refused') p
               JOIN refs r ON r.folder_id = p.folder_id AND r.message_id = p.message_id
              GROUP BY r.folder_id",
        )?;
        for (folder, (count, unread)) in leaving {
            if let Some(entry) = all.get_mut(&folder) {
                entry.0 = entry.0.saturating_sub(count);
                entry.1 = entry.1.saturating_sub(unread);
            }
        }
        Ok(all)
    }
    /// Tous les messages, avec de quoi les indexer.
    ///
    /// Rend un `Vec` et non un itérateur paresseux : `rusqlite` tient un emprunt sur la
    /// connexion tant qu'une requête est ouverte, ce qui interdirait d'écrire pendant qu'on
    /// lit. À ~200 octets la ligne, 100 000 messages tiennent dans 20 Mo — négligeable
    /// devant le plafond du critère 3, et bien plus simple qu'un curseur paginé.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn all_for_indexing(&self) -> Result<Vec<IndexRow>> {
        let mut statement = self.connection().prepare(
            "SELECT m.id, m.blob_hash, m.subject, m.from_addr, m.from_name, m.date,
                    COALESCE(GROUP_CONCAT(f.path, ' '), ''), m.attach_rev
             FROM messages m
             LEFT JOIN refs r ON r.message_id = m.id
             LEFT JOIN folders f ON f.id = r.folder_id
             GROUP BY m.id
             ORDER BY m.id",
        )?;

        let rows = statement.query_map([], index_row)?;
        collect(rows)
    }

    /// Supprime les blobs que plus rien ne désigne, et les temporaires abandonnés
    /// ([`FsBlobStore::stale_temporaries`](crate::store::blobs::FsBlobStore::stale_temporaries)).
    ///
    /// ## Ce que « plus aucun » veut dire ici, et ce qu'il ne couvre pas
    ///
    /// Un blob est orphelin si aucune table de `BLOB_TABLES` ne le désigne.
    /// C'est vrai à l'instant de la lecture, et **ce n'est pas suffisant en général** : un
    /// import ou une moisson en cours écrit ses blobs **avant** les lignes qui les désignent —
    /// c'est l'ordre qui évite qu'une ligne pointe vers un blob absent. Un blob fraîchement
    /// écrit y ressemble donc à un orphelin. **Une fenêtre de rédaction ouverte aussi** : la pièce
    /// qu'on y joint n'est désignée qu'une fois le brouillon rangé ou le message mis en file.
    ///
    /// D'où le refus : la purge **tient le store seule** (`Store::alone`), et n'efface rien si une
    /// application, le démon ou une autre commande l'a ouvert. Rien ne l'appelle
    /// automatiquement.
    ///
    /// ## Elle rend ce qu'elle a libéré
    ///
    /// Le nombre de blobs et les octets rendus au système de fichiers, mesurés avant
    /// suppression. C'est ce qu'un utilisateur veut savoir avant de décider si ça valait la
    /// peine.
    ///
    /// # Errors
    ///
    /// [`crate::Error::StoreInUse`] si le store est ouvert ailleurs, [`crate::Error::Sqlite`] si
    /// l'index est illisible, [`crate::Error::Io`] si le magasin l'est. Un blob qui refuse de disparaître est **compté** et n'interrompt pas la purge.
    pub fn purge_orphan_blobs(&self) -> Result<PurgeReport> {
        self.purge_orphans(|| {})
    }

    /// La purge. `between` est appelée entre ses deux lectures — le disque et la base — pour qu'un
    /// test y fasse arriver du courrier.
    fn purge_orphans(&self, between: impl FnOnce()) -> Result<PurgeReport> {
        let _alone = self.alone()?;

        // Le trait est amené dans la portée : `FsBlobStore` a des méthodes propres et des
        // méthodes de trait, et seules les secondes suppriment.
        use crate::store::blobs::BlobStore as _;

        let mut report = PurgeReport::default();
        // **Le disque d'abord, la base ensuite.** Un contenu rangé avec sa ligne entre les deux
        // n'est pas dans le premier relevé, et un orphelin qu'un message vient de reprendre est
        // dans le second. L'ordre inverse effaçait le courrier reçu pendant le parcours. Le verrou
        // ci-dessus l'interdit déjà ; un binaire d'avant lui ne le prend pas.
        let mut doomed = Vec::new();
        self.blobs.for_each_hash(&mut |hash| {
            doomed.push(hash);
            Ok(())
        })?;
        between();
        let alive = self.named_blobs()?;
        doomed.retain(|hash| !alive.contains(hash.as_bytes()));

        for hash in doomed {
            // La taille est relevée **avant** la suppression : après, il n'y a plus rien à
            // mesurer, et un compteur maison serait une seconde vérité sur la même donnée.
            let freed = std::fs::metadata(self.blobs.path_of(hash).as_std_path())
                .map(|it| it.len())
                .unwrap_or(0);
            match self.blobs.delete(hash) {
                Ok(true) => {
                    report.removed += 1;
                    report.freed = report.freed.saturating_add(freed);
                }
                // Déjà parti entre le parcours et la suppression. Rien à signaler.
                Ok(false) => {}
                Err(source) => {
                    tracing::warn!(%hash, %source, "blob orphelin non supprimé");
                    report.failed += 1;
                }
            }
        }
        for (path, size) in self.blobs.stale_temporaries()? {
            match std::fs::remove_file(path.as_std_path()) {
                Ok(()) => {
                    report.temporaries += 1;
                    report.freed = report.freed.saturating_add(size);
                }
                Err(source) => {
                    tracing::warn!(%source, "temporaire abandonné non supprimé");
                    report.failed += 1;
                }
            }
        }
        tracing::info!(
            removed = report.removed,
            temporaries = report.temporaries,
            freed = report.freed,
            failed = report.failed,
            "blobs orphelins purgés"
        );
        Ok(report)
    }

    /// Nombre de contenus distincts stockés.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn message_count(&self) -> Result<u64> {
        self.count("messages")
    }

    /// L'état du store.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn stats(&self) -> Result<StoreStats> {
        let raw_bytes: i64 = self.connection().query_row(
            "SELECT COALESCE(SUM(size), 0) FROM messages",
            [],
            |row| row.get(0),
        )?;
        let unthreaded: i64 = self.connection().query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id IS NULL",
            [],
            |row| row.get(0),
        )?;

        Ok(StoreStats {
            accounts: self.count("accounts")?,
            folders: self.count("folders")?,
            messages: self.count("messages")?,
            refs: self.count("refs")?,
            copies: self.count("remote_uids")?,
            unthreaded: unthreaded.unsigned_abs(),
            raw_bytes: raw_bytes.unsigned_abs(),
        })
    }

    /// Le compteur de version des données de SQLite.
    ///
    /// `PRAGMA data_version` change dès qu'**une autre connexion** valide une transaction
    /// sur cette base. C'est exactement la primitive dont un démon en lecture a besoin en
    /// phase 1 : l'import et l'indexation tournent dans un autre processus (`mail import`),
    /// donc un canal de notification interne au démon ne se déclencherait jamais. Ici, un
    /// `mail import` lancé à côté rend le compteur différent au prochain appel.
    ///
    /// La valeur de départ est arbitraire et n'a aucun sens absolu : elle se compare par
    /// égalité, jamais par ordre.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .connection()
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }

    /// Vérifie que le store est **encore** au schéma de ce binaire.
    ///
    /// La version n'est contrôlée qu'à l'ouverture. Un service qui garde sa connexion pendant qu'un
    /// binaire plus récent migre le même store écrirait, et enverrait, dans un schéma qu'il ne
    /// connaît pas. Une lecture d'un entier dans l'en-tête du fichier : à demander avant d'écrire.
    ///
    /// # Errors
    ///
    /// [`crate::Error::UnsupportedSchema`] si le store a été migré par plus récent que nous,
    /// [`crate::Error::Sqlite`] si le pragma est illisible.
    pub fn require_current(&self) -> Result<()> {
        super::migrations::require_current(self.connection())
    }

    /// Le nombre de lignes que **cette connexion** a modifiées depuis son ouverture.
    ///
    /// ## Le complément indispensable de [`Store::data_version`]
    ///
    /// `PRAGMA data_version` ne bouge **pas** pour les écritures validées sur la connexion qui
    /// l'interroge. Un processus qui sert son propre store — la coquille en mode embarqué — ne
    /// voit donc jamais ses propres écritures, et c'est ce qui faisait qu'un message marqué lu
    /// restait affiché « non lu » jusqu'au redémarrage.
    ///
    /// Les deux compteurs sont complémentaires par construction : l'un voit les autres, l'autre
    /// voit soi. Aucun registre à tenir à la main, donc aucun chemin d'écriture à ne pas
    /// oublier de signaler — ce qui était l'autre solution, et celle qui se dégraderait en
    /// silence au prochain `UPDATE` ajouté ailleurs.
    ///
    /// Monotone, et sans signification absolue : un jeton à comparer, pas une quantité.
    #[must_use]
    pub fn local_changes(&self) -> u64 {
        self.connection().total_changes()
    }

    /// Compte les lignes d'une table. `table` n'est jamais une entrée utilisateur — les
    /// seuls appels viennent d'ici, avec des littéraux.
    fn count(&self, table: &str) -> Result<u64> {
        let value: i64 =
            self.connection()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })?;
        Ok(value.unsigned_abs())
    }
}

/// Lit une ligne d'indexation.
///
/// Partagée par `all_for_indexing` et `unindexed` : les deux doivent produire **le même
/// document**, et deux mappeurs recopiés divergeraient au premier champ ajouté — un index
/// reconstruit ne rendrait alors pas les mêmes résultats qu'un index tenu à jour.
fn index_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<IndexRow> {
    let hash: Vec<u8> = row.get(1)?;
    Ok(IndexRow {
        id: MessageId(row.get(0)?),
        blob: blob_hash(&hash),
        subject: row.get(2)?,
        from_addr: row.get(3)?,
        from_name: row.get(4)?,
        date: row.get(5)?,
        folders: row.get(6)?,
        attach_rev: row.get(7)?,
    })
}

/// Lit une ligne de vectorisation.
///
/// Un seul appelant aujourd'hui — `unvectorised` —, mais il est écrit à part pour la raison que
/// le mappeur d'indexation a apprise : le jour où une passe complète voudra sa propre requête,
/// elle devra produire **la même ligne**, et deux mappeurs recopiés divergent au premier champ
/// ajouté.
fn vector_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VectorRow> {
    let hash: Vec<u8> = row.get(1)?;
    Ok(VectorRow {
        id: MessageId(row.get(0)?),
        blob: blob_hash(&hash),
        subject: row.get(2)?,
        from_name: row.get(3)?,
        attach_rev: row.get(4)?,
    })
}

/// Ramasse un itérateur de lignes, en propageant la première erreur.
fn collect<T>(rows: impl Iterator<Item = rusqlite::Result<T>>) -> Result<Vec<T>> {
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Relit un hash depuis la base.
///
/// Un blob de taille inattendue ne fait pas paniquer : la ligne est rendue avec un hash
/// nul, qui ne correspondra à aucun blob et sera signalé par `mail doctor`. Un index
/// corrompu doit se diagnostiquer, pas faire tomber le démon.
pub(crate) fn blob_hash(bytes: &[u8]) -> BlobHash {
    let mut buffer = [0u8; 32];
    let len = bytes.len().min(32);
    buffer[..len].copy_from_slice(&bytes[..len]);
    BlobHash::from_bytes(buffer)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::AccountId;
    use crate::store::write::NewMessage;
    use camino::Utf8Path;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        (dir, store)
    }

    /// Remplit un dossier de `count` messages, un par seconde décroissante.
    fn fill(store: &Store, count: usize) -> (AccountId, FolderId) {
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();

        for index in 0..count {
            let blob = BlobHash::of(format!("message {index}").as_bytes());
            let date = 1_700_000_000 + index as i64;
            let (id, _) = writer
                .insert_message(&NewMessage {
                    blob,
                    rfc822_id: None,
                    date,
                    from_addr: "a@b.c",
                    from_name: None,
                    subject: &format!("sujet {index}"),
                    size: 100,
                    has_attachments: false,
                })
                .unwrap();
            writer
                .insert_ref(id, folder, date, MessageFlags::empty())
                .unwrap();
        }
        writer.commit().unwrap();
        (account, folder)
    }

    #[test]
    fn an_empty_store_reports_zeroes() {
        let (_dir, store) = store();
        assert_eq!(store.stats().unwrap(), StoreStats::default());
        assert!(store.folders().unwrap().is_empty());
    }

    #[test]
    fn folders_come_back_with_their_role() {
        let (_dir, store) = store();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        writer
            .upsert_folder(account, "Corbeille", FolderKind::Trash)
            .unwrap();
        writer.commit().unwrap();

        let folders = store.folders().unwrap();
        assert_eq!(folders.len(), 2);
        // Triés par chemin : Corbeille avant INBOX.
        assert_eq!(folders[0].path, "Corbeille");
        assert_eq!(folders[0].kind, FolderKind::Trash);
        assert_eq!(folders[1].kind, FolderKind::Inbox);
    }

    #[test]
    fn a_page_comes_back_newest_first() {
        let (_dir, store) = store();
        let (_, folder) = fill(&store, 10);

        let page = store.page(folder, None, 3).unwrap();
        assert_eq!(page.len(), 3);
        assert_eq!(page[0].subject, "sujet 9");
        assert_eq!(page[1].subject, "sujet 8");
        assert_eq!(page[2].subject, "sujet 7");
    }

    #[test]
    fn paging_walks_the_whole_folder_exactly_once() {
        // Le test qui compte : ni saut ni répétition à la frontière des pages.
        let (_dir, store) = store();
        let (_, folder) = fill(&store, 250);

        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = store.page(folder, cursor, 40).unwrap();
            if page.is_empty() {
                break;
            }
            cursor = Store::next_cursor(&page);
            seen.extend(page.into_iter().map(|item| item.id.0));
        }

        assert_eq!(seen.len(), 250);
        let unique: std::collections::HashSet<i64> = seen.iter().copied().collect();
        assert_eq!(unique.len(), 250, "une page a répété des lignes");
    }

    #[test]
    fn paging_is_stable_when_many_messages_share_a_date() {
        // La raison pour laquelle le curseur porte `(date, id)` et pas seulement `date`.
        let (_dir, store) = store();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        for index in 0..100 {
            let blob = BlobHash::of(format!("m{index}").as_bytes());
            let (id, _) = writer
                .insert_message(&NewMessage {
                    blob,
                    rfc822_id: None,
                    date: 42,
                    from_addr: "a@b.c",
                    from_name: None,
                    subject: "meme seconde",
                    size: 10,
                    has_attachments: false,
                })
                .unwrap();
            writer
                .insert_ref(id, folder, 42, MessageFlags::empty())
                .unwrap();
        }
        writer.commit().unwrap();

        let mut seen = std::collections::HashSet::new();
        let mut cursor = None;
        loop {
            let page = store.page(folder, cursor, 7).unwrap();
            if page.is_empty() {
                break;
            }
            cursor = Store::next_cursor(&page);
            for item in page {
                assert!(seen.insert(item.id.0), "ligne rendue deux fois");
            }
        }
        assert_eq!(seen.len(), 100);
    }

    #[test]
    fn an_empty_folder_yields_an_empty_page_and_no_cursor() {
        let (_dir, store) = store();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let folder = writer
            .upsert_folder(account, "Vide", FolderKind::Other)
            .unwrap();
        writer.commit().unwrap();

        let page = store.page(folder, None, 50).unwrap();
        assert!(page.is_empty());
        assert!(Store::next_cursor(&page).is_none());
    }

    #[test]
    fn the_blob_hash_survives_the_round_trip() {
        let (_dir, store) = store();
        let (_, folder) = fill(&store, 1);

        let page = store.page(folder, None, 1).unwrap();
        assert_eq!(page[0].blob, BlobHash::of(b"message 0"));
    }

    #[test]
    fn stats_show_deduplication() {
        let (_dir, store) = store();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let inbox = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let archive = writer
            .upsert_folder(account, "Archive", FolderKind::Archive)
            .unwrap();

        let (id, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(b"un seul contenu"),
                rfc822_id: None,
                date: 1,
                from_addr: "a@b.c",
                from_name: None,
                subject: "s",
                size: 500,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(id, inbox, 1, MessageFlags::empty())
            .unwrap();
        writer
            .insert_ref(id, archive, 1, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();

        let stats = store.stats().unwrap();
        assert_eq!(stats.messages, 1);
        assert_eq!(stats.refs, 2);
        assert_eq!(stats.raw_bytes, 500);
        assert_eq!(stats.unthreaded, 1);
        assert!((stats.refs_per_message() - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_truncated_hash_in_the_index_does_not_panic() {
        // Index corrompu : ça se diagnostique, ça ne fait pas tomber le démon.
        assert_eq!(blob_hash(&[]).as_bytes(), &[0u8; 32]);
        assert_eq!(blob_hash(&[1, 2, 3]).as_bytes()[0..3], [1, 2, 3]);
        assert_eq!(blob_hash(&[7u8; 64]).as_bytes(), &[7u8; 32]);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod orphan_tests {
    use crate::Store;

    /// Un store neuf, jetable.
    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        (dir, store)
    }

    #[test]
    fn a_store_without_blobs_has_no_orphan() {
        let (_dir, store) = store();
        assert_eq!(store.orphan_blobs().unwrap(), 0);
    }

    #[test]
    fn a_blob_that_no_message_names_is_an_orphan() {
        // **Le cas réel** : un lot de moisson coupé entre l'écriture du blob et celle des
        // lignes. Le blob est là, rien ne le désigne.
        let (_dir, store) = store();
        store
            .blobs()
            .put(b"un corps que personne ne reclame")
            .unwrap();
        assert_eq!(store.orphan_blobs().unwrap(), 1);
    }

    #[test]
    fn a_blob_a_message_names_is_not_an_orphan() {
        // Le contrôle inverse, sans lequel le compteur pourrait tout compter et personne ne le
        // verrait : un store sain doit rendre zéro.
        let (_dir, store) = store();
        let body = b"From: a@b\r\nSubject: s\r\n\r\ncorps\r\n";
        let outcome = store.blobs().put(body).unwrap();

        let writer = store.writer().unwrap();
        writer
            .insert_message(&crate::store::write::NewMessage {
                blob: outcome.hash,
                rfc822_id: None,
                date: 0,
                from_addr: "a@b",
                from_name: None,
                subject: "s",
                size: body.len() as u64,
                has_attachments: false,
            })
            .unwrap();
        writer.commit().unwrap();

        assert_eq!(store.orphan_blobs().unwrap(), 0);
    }

    #[test]
    fn a_file_that_is_not_a_hash_is_not_counted() {
        // Le répertoire des blobs peut recevoir n'importe quoi — un outil extérieur, une
        // sauvegarde d'éditeur. Refuser tout l'inventaire à cause d'un intrus rendrait
        // l'inventaire inutile le jour où il y en a un.
        let (dir, store) = store();
        let shard = dir.path().join("blobs").join("zz").join("zz");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::write(shard.join("pas-une-empreinte.txt"), b"bruit").unwrap();

        assert_eq!(store.orphan_blobs().unwrap(), 0);
    }
}

/// Ce qu'une purge de blobs orphelins a libéré.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PurgeReport {
    /// Combien de blobs ont été supprimés.
    pub removed: u64,
    /// Combien de temporaires abandonnés l'ont été.
    pub temporaries: u64,
    /// Octets rendus au système de fichiers, tels que mesurés **avant** suppression.
    pub freed: u64,
    /// Combien ont refusé de disparaître. Comptés, jamais propagés.
    pub failed: u64,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod purge_tests {
    use super::*;
    use crate::store::write::NewMessage;
    use camino::Utf8Path;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        (dir, Store::open(&root).unwrap())
    }

    #[test]
    fn a_blob_no_one_designates_is_purged() {
        let (_dir, store) = store();
        let orphan = store.blobs().put(b"personne ne me designe").unwrap().hash;
        assert_eq!(store.orphan_blobs().unwrap(), 1);

        let report = store.purge_orphan_blobs().unwrap();
        assert_eq!(report.removed, 1);
        assert!(report.freed > 0, "aucun octet rendu");
        assert_eq!(report.failed, 0);
        assert!(!store.blobs().contains(orphan).unwrap());
        assert_eq!(store.orphan_blobs().unwrap(), 0);
    }

    #[test]
    fn a_blob_a_message_designates_survives() {
        // Le contrôle négatif, et c'est celui qui compte : une purge qui supprimerait un blob
        // référencé effacerait du courrier.
        let (_dir, store) = store();
        let kept = store.blobs().put(b"un vrai message").unwrap().hash;
        let writer = store.writer().unwrap();
        writer
            .insert_message(&NewMessage {
                blob: kept,
                rfc822_id: None,
                date: 1,
                from_addr: "a@b.c",
                from_name: None,
                subject: "sujet",
                size: 15,
                has_attachments: false,
            })
            .unwrap();
        writer.commit().unwrap();

        let report = store.purge_orphan_blobs().unwrap();
        assert_eq!(report.removed, 0, "un blob référencé a été supprimé");
        assert!(store.blobs().contains(kept).unwrap());
    }

    #[test]
    fn a_blob_the_outbox_designates_survives_too() {
        // **La seconde table, et celle qu'on oublie.** Un message en file n'est pas dans
        // `messages` : le purger effacerait un message que le facteur allait envoyer.
        let (_dir, store) = store();
        let queued = store.blobs().put(b"en attente de depart").unwrap().hash;
        let account = {
            let writer = store.writer().unwrap();
            let id = writer.upsert_account("imap", "compte").unwrap();
            writer.commit().unwrap();
            id
        };
        store
            .enqueue(
                account,
                queued,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                20,
                1_000,
                None,
            )
            .unwrap();

        let report = store.purge_orphan_blobs().unwrap();
        assert_eq!(report.removed, 0, "un message en file a été purgé");
        assert!(store.blobs().contains(queued).unwrap());
    }

    #[test]
    fn purging_an_empty_store_does_nothing_and_says_so() {
        let (_dir, store) = store();
        assert_eq!(store.purge_orphan_blobs().unwrap(), PurgeReport::default());
    }

    #[test]
    fn a_finished_line_can_be_forgotten_and_an_unfinished_one_cannot() {
        // Le refus qui protège la trace : retirer une ligne douteuse effacerait l'information
        // que le critère 2 existe pour conserver.
        let (_dir, store) = store();
        let account = {
            let writer = store.writer().unwrap();
            let id = writer.upsert_account("imap", "compte").unwrap();
            writer.commit().unwrap();
            id
        };
        let blob = store.blobs().put(b"un message").unwrap().hash;
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                10,
                1_000,
                None,
            )
            .unwrap();

        for state in [
            crate::SendState::Queued,
            crate::SendState::Sending,
            crate::SendState::Committing,
        ] {
            store.commit_outgoing(id, state).unwrap();
            assert!(
                !store.forget_outgoing(id).unwrap(),
                "{state:?} a été retiré alors qu'il n'est pas fini"
            );
            assert!(store.outgoing(id).unwrap().is_some());
        }

        store.commit_outgoing(id, crate::SendState::Sent).unwrap();
        assert!(store.forget_outgoing(id).unwrap());
        assert!(store.outgoing(id).unwrap().is_none());
        // Le blob devient orphelin — c'est la purge qui s'en occupe, pas le retrait.
        assert_eq!(store.orphan_blobs().unwrap(), 1);
    }

    /// Un brouillon rangé, avec une pièce jointe dont le blob est rendu.
    fn draft_with_a_piece(store: &Store) -> (crate::store::drafts::DraftId, BlobHash) {
        let piece = store.blobs().put(b"le devis en piece jointe").unwrap().hash;
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        writer.commit().unwrap();
        let id = store
            .save_draft(
                &crate::store::drafts::Draft {
                    id: None,
                    account,
                    to: "jean@ailleurs.fr".to_owned(),
                    cc: String::new(),
                    bcc: String::new(),
                    subject: "devis".to_owned(),
                    body: String::new(),
                    in_reply_to: None,
                    references: Vec::new(),
                    sign: false,
                    attachments: vec![crate::store::drafts::DraftAttachment {
                        blob: piece,
                        filename: "devis.pdf".to_owned(),
                        mime: "application/pdf".to_owned(),
                        size: 24,
                    }],
                    updated_at: 0,
                },
                1_000,
            )
            .unwrap();
        (id, piece)
    }

    #[test]
    fn a_blob_a_draft_attaches_survives_too() {
        // **La troisième table, oubliée comme l'avait été la file.** La pièce d'un brouillon
        // rangé n'est désignée que par `draft_attachments` : la purger la perd, et l'envoi du
        // brouillon échoue sur une pièce introuvable.
        let (_dir, store) = store();
        let (_, piece) = draft_with_a_piece(&store);

        assert_eq!(store.orphan_blobs().unwrap(), 0, "comptée orpheline");
        let report = store.purge_orphan_blobs().unwrap();
        assert_eq!(report.removed, 0, "la pièce d'un brouillon a été purgée");
        assert!(store.blobs().contains(piece).unwrap());
    }

    #[test]
    fn a_temporary_left_by_a_dead_process_is_purged_once_a_day_old() {
        // Un processus tué pendant le dépôt d'une grosse pièce laisse son temporaire, que rien ne
        // vidait. Un temporaire récent est peut-être celui d'une écriture en cours : il reste.
        let (dir, store) = store();
        let tmp = dir.path().join("tmp");
        let (old, recent) = (tmp.join("ancien"), tmp.join("recent"));
        std::fs::write(&old, b"un reste").unwrap();
        std::fs::write(&recent, b"en cours").unwrap();
        let two_days = std::time::Duration::from_secs(2 * 24 * 3_600);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - two_days)
            .unwrap();

        store.purge_orphan_blobs().unwrap();
        assert!(!old.exists(), "le reste d'un processus mort est gardé");
        assert!(recent.exists(), "un temporaire récent a été effacé");
    }

    #[test]
    fn a_lost_body_that_was_to_be_sent_is_reported() {
        let (_dir, store) = store();
        let account = {
            let writer = store.writer().unwrap();
            let id = writer.upsert_account("imap", "compte").unwrap();
            writer.commit().unwrap();
            id
        };
        store
            .enqueue(
                account,
                BlobHash::of(b"jamais range"),
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                10,
                1_000,
                None,
            )
            .unwrap();
        assert_eq!(
            store.missing_outgoing_blobs().unwrap(),
            [BlobOwner::Outgoing(OutboxId(1))]
        );
        // Et la pièce d'un brouillon, une fois son blob perdu.
        let (draft, piece) = draft_with_a_piece(&store);
        assert_eq!(store.missing_outgoing_blobs().unwrap().len(), 1);
        crate::store::blobs::BlobStore::delete(store.blobs(), piece).unwrap();
        assert_eq!(
            store.missing_outgoing_blobs().unwrap(),
            [BlobOwner::Outgoing(OutboxId(1)), BlobOwner::Draft(draft)]
        );
        // `missing_blobs` compte des messages, et rien d'autre : la couverture de l'index en
        // dépend.
        assert!(store.missing_blobs().unwrap().is_empty());
    }

    #[test]
    fn mail_received_during_the_purge_keeps_its_content() {
        // Un message rangé pendant la purge, contenu puis ligne, dans les règles. Et un contenu
        // **déjà là**, orphelin au début, que ce message retrouve et désigne.
        let (_dir, store) = store();
        store.blobs().put(b"orphelin, puis designe").unwrap();
        store.blobs().put(b"orphelin pour de bon").unwrap();
        let bodies: [&[u8]; 2] = [b"recu pendant la purge", b"orphelin, puis designe"];

        let report = store
            .purge_orphans(|| {
                let writer = store.writer().unwrap();
                for body in bodies {
                    writer
                        .insert_message(&NewMessage {
                            blob: store.blobs().put(body).unwrap().hash,
                            rfc822_id: None,
                            date: 1,
                            from_addr: "a@b.c",
                            from_name: None,
                            subject: "sujet",
                            size: 15,
                            has_attachments: false,
                        })
                        .unwrap();
                }
                writer.commit().unwrap();
            })
            .unwrap();

        assert!(
            store.missing_blobs().unwrap().is_empty(),
            "du courrier reçu a perdu son contenu"
        );
        assert_eq!(report.removed, 1, "le vrai orphelin est resté");
    }

    #[test]
    fn a_store_someone_else_has_open_is_not_purged() {
        let (dir, store) = store();
        let orphan = store.blobs().put(b"orphelin").unwrap().hash;
        let other = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        assert!(
            store.purge_orphan_blobs().is_err(),
            "la purge tourne sous une application ouverte"
        );
        assert!(store.blobs().contains(orphan).unwrap());
        // Refusé, ce store s'annonce encore : l'autre non plus ne peut pas purger sous lui.
        assert!(other.purge_orphan_blobs().is_err());

        // L'application fermée, elle passe — et la purge finie, le store reste tenu.
        drop(other);
        assert_eq!(store.purge_orphan_blobs().unwrap().removed, 1);
        let other = Store::open(Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        assert!(other.purge_orphan_blobs().is_err());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod orphan_agreement_tests {
    use super::*;
    use camino::Utf8Path;

    #[test]
    fn the_count_and_the_purge_agree_on_what_an_orphan_is() {
        // **Le décalage trouvé sur le store réel** : `orphan_blobs` comptait 6, la purge en
        // supprimait 4, parce que la première ignorait la file d'envoi. Deux définitions
        // d'« orphelin » dans le même module sont un mensonge en attente — celle-ci était
        // du bon côté, la suivante ne le serait pas forcément.
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();

        let account = {
            let writer = store.writer().unwrap();
            let id = writer.upsert_account("imap", "compte").unwrap();
            writer.commit().unwrap();
            id
        };
        // Un blob en file — pas un orphelin — et un vrai orphelin.
        let queued = store.blobs().put(b"en file").unwrap().hash;
        store
            .enqueue(
                account,
                queued,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                7,
                1_000,
                None,
            )
            .unwrap();
        store.blobs().put(b"vraiment orphelin").unwrap();

        let counted = store.orphan_blobs().unwrap();
        let purged = store.purge_orphan_blobs().unwrap().removed;
        assert_eq!(
            counted, purged,
            "le compte et la purge ne s'accordent pas sur ce qu'est un orphelin"
        );
        assert_eq!(counted, 1, "le blob en file a été compté orphelin");
        assert!(store.blobs().contains(queued).unwrap());
    }

    #[test]
    fn every_table_of_the_schema_that_names_a_blob_is_in_the_list() {
        // La prochaine table qui désignera un blob ne doit pas être oubliée comme les deux
        // précédentes : c'est le schéma qui le dit, pas la mémoire de quelqu'un.
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        let mut statement = store
            .connection()
            .prepare(
                "SELECT t.name FROM sqlite_master t, pragma_table_info(t.name) c
                  WHERE t.type = 'table' AND c.name = 'blob_hash' ORDER BY t.name",
            )
            .unwrap();
        let tables: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let mut listed = BLOB_TABLES;
        listed.sort_unstable();
        assert_eq!(tables, listed);
    }
}
