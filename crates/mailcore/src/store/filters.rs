//! Les filtres : les règles qui rangent le courrier qui arrive, et ce que leur passe lit et écrit.
//!
//! ## Ce que ce module fait, et ce qu'il ne fait pas
//!
//! Aucun réseau, et aucune décision de correspondance : il range les règles (`SCHEMA_V20`), rend
//! les candidats d'une passe et marque ce qui a été examiné. La correspondance est dans
//! [`crate::filters`], le déplacement est celui de [`crate::store::moves`], inchangé, et la
//! conception dans `docs/design-filtres.md`.
//!
//! **Un filtre ne fait que déplacer.** Ni supprimer, ni marquer, ni transférer : un expéditeur
//! peut orienter un filtre en falsifiant son `From`, et seul un rangement se rattrape.
//!
//! ## Une arrivée
//!
//! Le repère `folders.filter_mark` choisit les candidats — les copies de la boîte de réception
//! au-dessus de lui —, le drapeau `messages.filtered` dit la vérité. Voir `SCHEMA_V20` pour ce
//! que chacun couvre. Un message déjà promis à un déplacement n'est **pas** candidat : la
//! requête écarte ce que `shown_refs` cache, sans quoi un filtre remplacerait la cible d'un
//! geste fait à la main.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::model::{AccountId, BlobHash, FolderId, FolderKind, MessageFlags, MessageId};
use crate::store::Store;

/// L'identifiant d'un filtre. `AUTOINCREMENT` : un numéro ne désigne qu'un filtre, pour toujours,
/// et une ligne de `moves` qui le cite ne désignera jamais un autre.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FilterId(pub i64);

/// Ce qu'une condition regarde.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    /// L'expéditeur : `messages.from_addr`, et son nom pour « contient ».
    From,
    /// Les destinataires : les en-têtes `To` et `Cc`, lus dans le blob.
    Recipients,
    /// Le sujet : `messages.subject`.
    Subject,
}

/// Comment une condition compare. Toujours sans casse, avec `to_lowercase` — Unicode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    /// Égal à la valeur — l'adresse, pour l'expéditeur et les destinataires.
    Is,
    /// Contient la valeur — l'adresse ou le nom, pour l'expéditeur et les destinataires.
    Contains,
    /// Finit par la valeur. Un suffixe, comme dans Thunderbird : `@exemple.fr` désigne le domaine,
    /// `exemple.fr` prend aussi `nonexemple.fr`.
    EndsWith,
}

/// Une condition d'un filtre.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    /// Ce qu'elle regarde.
    pub field: Field,
    /// Comment elle compare.
    pub operator: Operator,
    /// La valeur, rangée sans les blancs des bords.
    pub value: String,
}

/// Un filtre, tel que le store le rend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    /// L'identifiant.
    pub id: FilterId,
    /// Le compte : la boîte de réception examinée et le dossier cible en sont.
    pub account: AccountId,
    /// Le nom affiché.
    pub name: String,
    /// L'ordre d'application dans le compte : le premier qui correspond gagne.
    pub position: i64,
    /// Faux : le filtre n'est appliqué qu'à la main.
    pub enabled: bool,
    /// Vrai : toutes les conditions ; faux : l'une d'elles.
    pub match_all: bool,
    /// Les conditions, jamais vides.
    pub conditions: Vec<Condition>,
    /// Le dossier cible. `None` : il a disparu du store, et le filtre ne déplace plus rien.
    pub target: Option<FolderId>,
    /// Création, en secondes Unix.
    pub created_at: i64,
    /// Dernière modification, en secondes Unix.
    pub updated_at: i64,
    /// Les déplacements mis en file par ce filtre, depuis sa création.
    pub moved: u64,
    /// Les messages refusés à la mise en file depuis la dernière modification.
    pub refused: u64,
    /// La phrase du dernier de ces refus.
    pub last_refusal: Option<String>,
    /// Vrai : le filtre décide à l'arrivée et ne range **qu'une fois le message lu** — ici, dans
    /// Thunderbird ou chez le fournisseur, le drapeau `\Seen` de la copie de la boîte de réception.
    pub after_read: bool,
}

/// Ce qu'un client écrit : un filtre sans identifiant ni compteurs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterSpec {
    /// Le compte.
    pub account: AccountId,
    /// Le nom affiché.
    pub name: String,
    /// Appliqué aux arrivées.
    pub enabled: bool,
    /// Toutes les conditions, ou l'une.
    pub match_all: bool,
    /// Les conditions.
    pub conditions: Vec<Condition>,
    /// Le dossier cible.
    pub target: FolderId,
    /// Ranger seulement une fois lu. `None` : un filtre neuf range à l'arrivée, un filtre
    /// remplacé **garde** son réglage — un client qui ne connaît pas ce champ ne doit pas faire
    /// d'un filtre « une fois lu » un filtre qui range le courrier avant qu'on l'ait vu.
    pub after_read: Option<bool>,
}

/// Le plus de conditions qu'un filtre peut porter : au-delà, ce n'est plus une règle qu'on relit.
pub const MAX_CONDITIONS: usize = 32;

/// La plus longue valeur de condition, en caractères.
pub const MAX_VALUE: usize = 512;

/// Une boîte de réception que la passe regarde.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inbox {
    /// Le dossier.
    pub folder: FolderId,
    /// Son compte.
    pub account: AccountId,
    /// L'`UIDVALIDITY` connue. `None` : jamais synchronisée, rien à examiner.
    pub validity: Option<u32>,
    /// Le plus grand UID examiné. `None` : jamais vue par une passe.
    pub mark: Option<u32>,
    /// La validité sous laquelle le repère a été posé.
    pub mark_validity: Option<u32>,
    /// Vrai si une moisson de ce dossier est allée **au bout** au moins une fois
    /// (`folders.synced_at`). Une première moisson coupée laisse le début de l'historique dans
    /// le store, et le témoin de reprise posé : ni l'un ni l'autre ne dit que c'est tout.
    pub synced: bool,
}

/// Une copie de la boîte de réception à examiner, avec ce que la correspondance lit du store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// L'UID de la copie.
    pub uid: u32,
    /// Le message.
    pub message: MessageId,
    /// L'adresse de l'expéditeur.
    pub from_addr: String,
    /// Son nom, s'il en a un.
    pub from_name: Option<String>,
    /// Le sujet.
    pub subject: String,
    /// Le blob, pour les destinataires.
    pub blob: BlobHash,
    /// La copie porte `\Seen` chez le serveur — ou marquée lue ici, en attente de poussée.
    pub seen: bool,
}

/// Une décision prise à l'arrivée par un filtre « une fois lu », qui attend la lecture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    /// Le message.
    pub message: MessageId,
    /// Le filtre qui l'a pris.
    pub filter: FilterId,
    /// Sa copie dans la boîte de réception. `None` : elle n'y est plus — rangée à la main, ou
    /// ailleurs —, et il n'y a plus rien à attendre.
    pub copy: Option<Candidate>,
    /// Un déplacement est déjà demandé pour cette copie : un geste, ou cette attente déjà mise en
    /// file. Dans les deux cas, l'attente est finie.
    pub promised: bool,
}

/// Ce qu'une passe retient pour un filtre.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterOutcome {
    /// Le filtre.
    pub filter: FilterId,
    /// Les déplacements mis en file.
    pub moved: u64,
    /// Les messages refusés.
    pub refused: u64,
    /// La phrase du dernier refus.
    pub last_refusal: Option<String>,
}

const COLUMNS: &str = "id, account_id, name, position, enabled, match_all, conditions, target_id,
                       created_at, updated_at, moved, refused, last_refusal, after_read";

fn refused(reason: &str) -> Error {
    Error::FilterRefused {
        reason: reason.to_owned(),
    }
}

fn read_filter(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Filter, String)> {
    let conditions: String = row.get(6)?;
    Ok((
        Filter {
            id: FilterId(row.get(0)?),
            account: AccountId(row.get(1)?),
            name: row.get(2)?,
            position: row.get(3)?,
            enabled: row.get(4)?,
            match_all: row.get(5)?,
            conditions: Vec::new(),
            target: row.get::<_, Option<i64>>(7)?.map(FolderId),
            created_at: row.get(8)?,
            updated_at: row.get(9)?,
            moved: row.get::<_, i64>(10)?.try_into().unwrap_or(0),
            refused: row.get::<_, i64>(11)?.try_into().unwrap_or(0),
            last_refusal: row.get(12)?,
            after_read: row.get(13)?,
        },
        conditions,
    ))
}

/// Une copie candidate : les sept premières colonnes de [`Store::filter_candidates`] et de
/// [`Store::filter_waits`], dans le même ordre.
fn read_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<Candidate> {
    let blob: Vec<u8> = row.get(5)?;
    Ok(Candidate {
        uid: row.get(0)?,
        message: MessageId(row.get(1)?),
        from_addr: row.get(2)?,
        from_name: row.get(3)?,
        subject: row.get(4)?,
        blob: crate::store::read::blob_hash(&blob),
        seen: row.get(6)?,
    })
}

/// Les conditions rangées. Une colonne illisible est une ligne corrompue, pas une règle vide :
/// un filtre sans condition ne correspondrait à rien, en silence.
fn with_conditions((mut filter, raw): (Filter, String)) -> Result<Filter> {
    filter.conditions = serde_json::from_str(&raw).map_err(|_| Error::CorruptRow {
        what: "filters.conditions",
    })?;
    Ok(filter)
}

/// Les règles d'une écriture, vérifiées avant de toucher au store. Rend la spécification nettoyée.
/// La cible d'un filtre : un dossier du même compte, ni la boîte de réception, ni ce que le
/// fournisseur vide. Lu par l'écriture, dans sa transaction, et par la vérification d'un brouillon.
fn check_target(connection: &rusqlite::Connection, spec: &FilterSpec) -> Result<()> {
    let target: Option<(i64, String)> = connection
        .query_row(
            "SELECT account_id, kind FROM folders WHERE id = ?1",
            params![spec.target.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match target {
        Some((account, _)) if account != spec.account.0 => {
            Err(refused("le dossier cible n'est pas dans ce compte"))
        }
        Some((_, kind)) if kind == FolderKind::Inbox.as_str() => Err(refused(
            "le dossier cible est la boîte de réception : il n'y aurait rien à déplacer",
        )),
        // **Un filtre ne supprime jamais**, et la corbeille comme les indésirables sont
        // vidés par le fournisseur, à son rythme : y ranger serait supprimer à terme, sur la
        // foi d'un `From` que n'importe qui peut écrire. Un geste peut, lui, viser la
        // corbeille — c'est l'utilisateur qui a regardé le message.
        Some((_, kind)) if kind == FolderKind::Trash.as_str() => Err(refused(
            "le dossier cible est la corbeille : le fournisseur la vide, et un filtre ne \
                 supprime jamais",
        )),
        Some((_, kind)) if kind == FolderKind::Junk.as_str() => Err(refused(
            "le dossier cible est celui des indésirables : le fournisseur le vide, et un \
                 filtre ne supprime jamais",
        )),
        Some(_) => Ok(()),
        None => Err(refused("le dossier cible n'existe pas")),
    }
}

fn validated(spec: &FilterSpec) -> Result<FilterSpec> {
    let name = spec.name.trim();
    if name.is_empty() {
        return Err(refused("le filtre n'a pas de nom"));
    }
    if spec.conditions.is_empty() {
        return Err(refused("il faut au moins une condition"));
    }
    if spec.conditions.len() > MAX_CONDITIONS {
        return Err(refused("trop de conditions pour un seul filtre"));
    }
    let mut conditions = Vec::with_capacity(spec.conditions.len());
    for condition in &spec.conditions {
        let value = condition.value.trim();
        if value.is_empty() {
            return Err(refused("une condition n'a pas de valeur"));
        }
        if value.chars().count() > MAX_VALUE {
            return Err(refused("une valeur de condition est trop longue"));
        }
        // Un saut de ligne ne correspondrait à rien — les champs comparés n'en ont pas — et
        // rendrait la règle illisible à l'écran.
        if value.chars().any(char::is_control) {
            return Err(refused(
                "une valeur de condition contient un caractère de contrôle",
            ));
        }
        conditions.push(Condition {
            field: condition.field,
            operator: condition.operator,
            value: value.to_owned(),
        });
    }
    Ok(FilterSpec {
        account: spec.account,
        name: name.to_owned(),
        enabled: spec.enabled,
        match_all: spec.match_all,
        conditions,
        target: spec.target,
        after_read: spec.after_read,
    })
}

impl Store {
    /// Les filtres d'un compte, ou de tous, dans l'ordre d'application.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn filters(&self, account: Option<AccountId>) -> Result<Vec<Filter>> {
        let mut statement = self.connection().prepare_cached(&format!(
            "SELECT {COLUMNS} FROM filters
              WHERE ?1 IS NULL OR account_id = ?1
              ORDER BY account_id, position, id"
        ))?;
        let rows = statement
            .query_map(params![account.map(|it| it.0)], read_filter)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(with_conditions).collect()
    }

    /// Un filtre.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn filter(&self, id: FilterId) -> Result<Option<Filter>> {
        let row = self
            .connection()
            .query_row(
                &format!("SELECT {COLUMNS} FROM filters WHERE id = ?1"),
                params![id.0],
                read_filter,
            )
            .optional()?;
        row.map(with_conditions).transpose()
    }

    /// Vérifie un filtre comme [`Self::save_filter`] le ferait — nom, conditions, cible —, sans
    /// rien écrire, et le rend tel qu'il serait rangé. C'est ce que compte
    /// [`crate::filters::count_draft`] : un brouillon refusé à l'écriture n'est pas compté.
    ///
    /// # Errors
    ///
    /// Les refus de [`Self::save_filter`], et [`Error::Sqlite`].
    pub fn check_filter(&self, spec: &FilterSpec) -> Result<FilterSpec> {
        let spec = validated(spec)?;
        check_target(self.connection(), &spec)?;
        Ok(spec)
    }

    /// Crée un filtre (`id` à `None`) ou le remplace.
    ///
    /// Un filtre neuf passe après les autres du compte. Remplacer garde la position et le
    /// nombre de déplacements, et **remet les refus à zéro** : ils parlent de la règle d'avant,
    /// et une cible corrigée qui afficherait encore l'ancien refus ferait chercher une panne
    /// réparée.
    ///
    /// # Errors
    ///
    /// [`Error::FilterRefused`] — sans nom, sans condition, valeur vide, cible hors du compte,
    /// cible qui est la boîte de réception, filtre inconnu ou d'un autre compte —, et
    /// [`Error::Sqlite`].
    pub fn save_filter(&self, id: Option<FilterId>, spec: &FilterSpec, now: i64) -> Result<Filter> {
        let spec = validated(spec)?;
        let conditions =
            serde_json::to_string(&spec.conditions).map_err(|_| Error::Unserialisable {
                what: "filters.conditions",
            })?;
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        check_target(&tx, &spec)?;
        let id = match id {
            Some(id) => {
                let account: Option<i64> = tx
                    .query_row(
                        "SELECT account_id FROM filters WHERE id = ?1",
                        params![id.0],
                        |row| row.get(0),
                    )
                    .optional()?;
                match account {
                    None => return Err(refused("ce filtre n'existe plus")),
                    Some(account) if account != spec.account.0 => {
                        return Err(refused("un filtre ne change pas de compte"));
                    }
                    Some(_) => {}
                }
                tx.execute(
                    "UPDATE filters SET name = ?2, enabled = ?3, match_all = ?4, conditions = ?5,
                                        target_id = ?6, updated_at = ?7, refused = 0,
                                        last_refusal = NULL,
                                        after_read = coalesce(?8, after_read)
                      WHERE id = ?1",
                    params![
                        id.0,
                        spec.name,
                        spec.enabled,
                        spec.match_all,
                        conditions,
                        spec.target.0,
                        now,
                        spec.after_read
                    ],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO filters (account_id, name, position, enabled, match_all,
                                          conditions, target_id, created_at, updated_at,
                                          after_read)
                     SELECT ?1, ?2, coalesce(max(position) + 1, 0), ?3, ?4, ?5, ?6, ?7, ?7, ?8
                       FROM filters WHERE account_id = ?1",
                    params![
                        spec.account.0,
                        spec.name,
                        spec.enabled,
                        spec.match_all,
                        conditions,
                        spec.target.0,
                        now,
                        spec.after_read.unwrap_or(false)
                    ],
                )?;
                FilterId(tx.last_insert_rowid())
            }
        };
        tx.commit()?;
        self.filter(id)?
            .ok_or(Error::CorruptRow { what: "filters.id" })
    }

    /// Supprime un filtre. Rend faux s'il n'existait pas.
    ///
    /// Ses déplacements en file restent : un filtre supprimé ne défait pas ce qu'il a demandé, et
    /// ses lignes perdent seulement leur origine (`moves.filter_id` passe à `NULL`).
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn delete_filter(&self, id: FilterId) -> Result<bool> {
        Ok(self
            .connection()
            .execute("DELETE FROM filters WHERE id = ?1", params![id.0])?
            > 0)
    }

    /// Range les filtres d'un compte dans l'ordre donné.
    ///
    /// # Errors
    ///
    /// [`Error::FilterRefused`] si la liste ne nomme pas exactement les filtres du compte — un
    /// client qui a une liste ancienne ne doit pas en perdre un —, [`Error::Sqlite`].
    pub fn reorder_filters(&self, account: AccountId, order: &[FilterId]) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        let known: HashSet<i64> = tx
            .prepare_cached("SELECT id FROM filters WHERE account_id = ?1")?
            .query_map(params![account.0], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let asked: HashSet<i64> = order.iter().map(|it| it.0).collect();
        if asked != known || asked.len() != order.len() {
            return Err(refused(
                "l'ordre ne nomme pas exactement les filtres du compte : relisez la liste",
            ));
        }
        {
            let mut update = tx.prepare_cached("UPDATE filters SET position = ?2 WHERE id = ?1")?;
            for (position, id) in order.iter().enumerate() {
                update.execute(params![id.0, i64::try_from(position).unwrap_or(i64::MAX)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Les déplacements d'un filtre que le serveur a refusés, avec leur phrase : le message et la
    /// raison. C'est là qu'on voit une cible supprimée ou renommée chez le serveur.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn filter_refusals(&self, id: FilterId) -> Result<Vec<(MessageId, Option<String>)>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT message_id, last_error FROM moves
              WHERE filter_id = ?1 AND state = 'refused'
              ORDER BY id",
        )?;
        let rows = statement
            .query_map(params![id.0], |row| {
                Ok((MessageId(row.get(0)?), row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Les boîtes de réception d'un compte, ou de tous.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn inboxes_to_filter(&self, account: Option<AccountId>) -> Result<Vec<Inbox>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT id, account_id, uidvalidity, filter_mark, filter_validity,
                    synced_at IS NOT NULL
               FROM folders
              WHERE kind = 'inbox' AND (?1 IS NULL OR account_id = ?1)
              ORDER BY id",
        )?;
        let rows = statement
            .query_map(params![account.map(|it| it.0)], |row| {
                Ok(Inbox {
                    folder: FolderId(row.get(0)?),
                    account: AccountId(row.get(1)?),
                    validity: row.get(2)?,
                    mark: row.get(3)?,
                    mark_validity: row.get(4)?,
                    synced: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Le plus grand UID connu d'un dossier.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn highest_uid(&self, folder: FolderId) -> Result<Option<u32>> {
        Ok(self.connection().query_row(
            "SELECT max(uid) FROM remote_uids WHERE folder_id = ?1",
            params![folder.0],
            |row| row.get(0),
        )?)
    }

    /// Pose le repère d'une boîte de réception jamais vue, **sans rien déplacer** : tout ce
    /// qu'elle contient est tenu pour examiné. Rend le nombre de messages marqués.
    ///
    /// C'est ce qui fait qu'un compte ajouté, ou un store qui vient d'être migré, ne range pas
    /// tout son historique à la première passe — l'existant ne bouge que sur un geste.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn start_filter_mark(&self, inbox: FolderId) -> Result<usize> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        let marked = tx.execute(
            "UPDATE messages SET filtered = 1
              WHERE filtered = 0
                AND id IN (SELECT message_id FROM remote_uids WHERE folder_id = ?1)",
            params![inbox.0],
        )?;
        tx.execute(
            "UPDATE folders
                SET filter_mark = (SELECT coalesce(max(uid), 0) FROM remote_uids
                                    WHERE folder_id = ?1),
                    filter_validity = uidvalidity
              WHERE id = ?1 AND uidvalidity IS NOT NULL",
            params![inbox.0],
        )?;
        tx.commit()?;
        Ok(marked)
    }

    /// Les copies d'une boîte de réception d'UID dans `]after, upto]`, par UID croissant, au plus
    /// `limit` — celles dont le message n'a pas été examiné si `unexamined`, toutes sinon.
    ///
    /// Une copie dont le message est promis à un déplacement depuis ce dossier n'est jamais
    /// rendue : c'est la définition de `shown_refs`, sans laquelle un filtre remplacerait la
    /// cible d'un geste fait à la main.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn filter_candidates(
        &self,
        inbox: FolderId,
        after: u32,
        upto: u32,
        limit: usize,
        unexamined: bool,
    ) -> Result<Vec<Candidate>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT u.uid, m.id, m.from_addr, m.from_name, m.subject, m.blob_hash,
                    (u.flags & ?6) <> 0
               FROM remote_uids u JOIN messages m ON m.id = u.message_id
              WHERE u.folder_id = ?1 AND u.uid > ?2 AND u.uid <= ?3
                AND (?5 = 0 OR m.filtered = 0)
                AND NOT EXISTS (SELECT 1 FROM moves mv
                                 WHERE mv.folder_id = u.folder_id
                                   AND mv.message_id = u.message_id
                                   AND mv.state <> 'refused')
              ORDER BY u.uid
              LIMIT ?4",
        )?;
        let rows = statement
            .query_map(
                params![
                    inbox.0,
                    after,
                    upto,
                    i64::try_from(limit).unwrap_or(i64::MAX),
                    unexamined,
                    MessageFlags::SEEN.bits()
                ],
                read_candidate,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Vrai si une boîte de réception a des décisions qui attendent la lecture. La question la
    /// moins chère d'abord : la passe de chaque synchronisation la pose, et presque toujours la
    /// réponse est non.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn has_filter_waits(&self, inbox: FolderId) -> Result<bool> {
        Ok(self.connection().query_row(
            "SELECT EXISTS (SELECT 1 FROM filter_waits WHERE folder_id = ?1)",
            params![inbox.0],
            |row| row.get(0),
        )?)
    }

    /// Les décisions qui attendent la lecture dans une boîte de réception, avec ce qu'il faut
    /// pour trancher : la copie — absente si elle a quitté la boîte —, son drapeau `\Seen`, et
    /// si un déplacement est déjà demandé pour elle.
    ///
    /// Une boîte de réception ne garde qu'une copie d'un message ; s'il en avait deux, la plus
    /// ancienne est prise, et elle est tenue pour lue si l'une l'est.
    ///
    /// **`INDEXED BY remote_uids_message`, et ce n'est pas une coquetterie.** Sans statistiques,
    /// SQLite prenait la clé primaire de `remote_uids` — `(folder_id, uid)` — et parcourait toute
    /// la boîte de réception **pour chaque attente** : 25 s par synchronisation sur trente mille
    /// attentes (`cargo xtask measure-filters`, le 2026-12-21). Un `INDEXED BY` qui ne peut plus
    /// servir fait échouer la requête au lieu de la ralentir en silence.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn filter_waits(&self, inbox: FolderId) -> Result<Vec<Wait>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT min(u.uid), m.id, m.from_addr, m.from_name, m.subject, m.blob_hash,
                    max((u.flags & ?2) <> 0),
                    w.filter_id,
                    EXISTS (SELECT 1 FROM moves mv
                             WHERE mv.folder_id = w.folder_id
                               AND mv.message_id = w.message_id),
                    w.message_id
               FROM filter_waits w
               JOIN messages m ON m.id = w.message_id
               LEFT JOIN remote_uids u INDEXED BY remote_uids_message
                      ON u.message_id = w.message_id AND u.folder_id = w.folder_id
              WHERE w.folder_id = ?1
              GROUP BY w.message_id
              ORDER BY w.message_id",
        )?;
        let rows = statement
            .query_map(params![inbox.0, MessageFlags::SEEN.bits()], |row| {
                let uid: Option<u32> = row.get(0)?;
                Ok(Wait {
                    message: MessageId(row.get(9)?),
                    filter: FilterId(row.get(7)?),
                    copy: match uid {
                        Some(_) => Some(read_candidate(row)?),
                        None => None,
                    },
                    promised: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Clôt les attentes tranchées d'une boîte de réception, en une transaction : les lignes sont
    /// retirées et chaque filtre compte ce qu'il a mis en file.
    ///
    /// Appelée **après** la mise en file : une coupure entre les deux laisse l'attente, que la
    /// passe suivante retire — le message est alors promis à son déplacement.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn finish_waits(
        &self,
        inbox: FolderId,
        settled: &[MessageId],
        outcomes: &[FilterOutcome],
    ) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        {
            let mut forget = tx.prepare_cached(
                "DELETE FROM filter_waits WHERE folder_id = ?1 AND message_id = ?2",
            )?;
            for message in settled {
                forget.execute(params![inbox.0, message.0])?;
            }
        }
        record(&tx, outcomes)?;
        tx.commit()?;
        Ok(())
    }

    /// Range des décisions qui attendent la lecture, hors d'une passe : l'application à la main
    /// d'un filtre « une fois lu ». Une décision déjà rangée pour la même copie est remplacée — le
    /// dernier geste gagne.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn wait_for_read(
        &self,
        inbox: FolderId,
        waits: &[(MessageId, FilterId)],
        now: i64,
    ) -> Result<()> {
        if waits.is_empty() {
            return Ok(());
        }
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        insert_waits(&tx, inbox, waits, now)?;
        tx.commit()?;
        Ok(())
    }

    /// Les décisions en attente de lecture, par filtre : ce que l'écran affiche.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn waiting_for_read(&self, id: FilterId) -> Result<u64> {
        let count: i64 = self.connection().query_row(
            "SELECT count(*) FROM filter_waits WHERE filter_id = ?1",
            params![id.0],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Clôt la passe d'une boîte de réception, en une transaction : les messages examinés sont
    /// marqués, les décisions des filtres « une fois lu » sont rangées dans `filter_waits`, le
    /// repère avance à `upto` sous `validity`, et chaque filtre compte ce qu'il a mis en file et
    /// ce qui a été refusé.
    ///
    /// Appelée **après** la mise en file des déplacements : une coupure entre les deux fait
    /// réexaminer, et une demande répétée remplace la ligne `pending` sans doublon. L'ordre
    /// inverse perdrait le déplacement.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    #[allow(clippy::too_many_arguments)]
    pub fn finish_filtering(
        &self,
        inbox: FolderId,
        examined: &[MessageId],
        waits: &[(MessageId, FilterId)],
        upto: u32,
        validity: u32,
        outcomes: &[FilterOutcome],
        now: i64,
    ) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        {
            let mut mark = tx.prepare_cached("UPDATE messages SET filtered = 1 WHERE id = ?1")?;
            for message in examined {
                mark.execute(params![message.0])?;
            }
        }
        // Dans la **même** transaction que le marquage : un message marqué examiné sans son
        // attente ne serait jamais rangé, une attente sans marquage serait reprise et réécrite —
        // sans dommage, la clé est la copie.
        insert_waits(&tx, inbox, waits, now)?;
        tx.execute(
            "UPDATE folders SET filter_mark = ?2, filter_validity = ?3 WHERE id = ?1",
            params![inbox.0, upto, validity],
        )?;
        record(&tx, outcomes)?;
        tx.commit()?;
        Ok(())
    }

    /// Compte ce qu'une application à la main a mis en file — le même compteur que la passe.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn record_filter_outcomes(&self, outcomes: &[FilterOutcome]) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        record(&tx, outcomes)?;
        tx.commit()?;
        Ok(())
    }
}

fn insert_waits(
    tx: &rusqlite::Connection,
    inbox: FolderId,
    waits: &[(MessageId, FilterId)],
    now: i64,
) -> Result<()> {
    let mut wait = tx.prepare_cached(
        "INSERT INTO filter_waits (folder_id, message_id, filter_id, since)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (folder_id, message_id) DO UPDATE
            SET filter_id = excluded.filter_id, since = excluded.since",
    )?;
    for (message, filter) in waits {
        wait.execute(params![inbox.0, message.0, filter.0, now])?;
    }
    Ok(())
}

fn record(tx: &rusqlite::Connection, outcomes: &[FilterOutcome]) -> Result<()> {
    let mut update = tx.prepare_cached(
        "UPDATE filters SET moved = moved + ?2, refused = refused + ?3,
                            last_refusal = coalesce(?4, last_refusal)
          WHERE id = ?1",
    )?;
    for it in outcomes {
        update.execute(params![
            it.filter.0,
            i64::try_from(it.moved).unwrap_or(i64::MAX),
            i64::try_from(it.refused).unwrap_or(i64::MAX),
            it.last_refusal
        ])?;
    }
    Ok(())
}
