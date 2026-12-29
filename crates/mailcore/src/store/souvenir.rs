//! Ce que « retrouver un message avec ce dont on se souvient » lit du store : le carnet, les pièces,
//! le sens, les dossiers d'aujourd'hui. Des lectures seulement, faites par une connexion à part.

use rusqlite::{OptionalExtension as _, params_from_iter};

use crate::error::Result;
use crate::model::{Folder, FolderId, FolderKind, MessageFlags, MessageId};
use crate::store::Store;

/// Quelqu'un du carnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Known {
    pub(crate) address: String,
    pub(crate) name: Option<String>,
    /// Combien de fois l'utilisateur lui a écrit.
    pub(crate) written: i64,
}

/// Où un message est rangé.
#[derive(Debug, Clone)]
pub struct Place {
    /// Le dossier.
    pub folder: Folder,
    /// Le nom du compte.
    pub account: String,
    /// Les drapeaux de cette copie.
    pub flags: MessageFlags,
}

impl Store {
    /// Tout le carnet. Un parcours, sans tri.
    pub(crate) fn known(&self) -> Result<Vec<Known>> {
        let mut statement = self
            .connection()
            .prepare_cached("SELECT address, name, seen_to FROM contacts")?;
        let rows = statement.query_map([], |row| {
            Ok(Known {
                address: row.get(0)?,
                name: row.get(1)?,
                written: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Les messages qui déclarent une pièce jointe ; `pdf` : ceux qui portent un PDF.
    pub(crate) fn with_attachment(&self, pdf: bool) -> Result<Vec<MessageId>> {
        self.ids(
            if pdf {
                "SELECT DISTINCT message_id FROM message_pdfs"
            } else {
                "SELECT id FROM messages WHERE has_attachments <> 0"
            },
            &[],
        )
    }

    /// Les messages écrits par l'utilisateur : d'une adresse d'un de ses comptes, ou rangés dans un
    /// dossier d'envoyés — un alias n'est l'adresse d'aucun compte.
    pub(crate) fn sent_by_me(&self) -> Result<Vec<MessageId>> {
        let own: Vec<String> = crate::contacts::own_addresses(self)?.into_iter().collect();
        let mut out = self.written_by(&own)?;
        out.extend(self.ids(
            "SELECT DISTINCT r.message_id FROM refs r JOIN folders f ON f.id = r.folder_id
             WHERE f.kind = ?1",
            &[FolderKind::Sent.as_str().to_owned()],
        )?);
        Ok(out)
    }

    /// Les messages dont l'expéditeur est **exactement** l'une de ces adresses.
    pub(crate) fn written_by(&self, addresses: &[String]) -> Result<Vec<MessageId>> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; addresses.len()].join(",");
        self.ids(
            &format!("SELECT id FROM messages WHERE from_addr COLLATE NOCASE IN ({marks})"),
            addresses,
        )
    }

    /// Les messages rangés aujourd'hui dans l'un de ces dossiers. `only` : et nulle part ailleurs.
    pub(crate) fn kept_in(&self, folders: &[FolderId], only: bool) -> Result<Vec<MessageId>> {
        // Des nombres du store, jamais un texte reçu.
        let list = folders
            .iter()
            .map(|it| it.0.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let inside = format!("SELECT message_id FROM refs WHERE folder_id IN ({list})");
        if only {
            let outside = format!("SELECT message_id FROM refs WHERE folder_id NOT IN ({list})");
            self.ids(&format!("{inside} EXCEPT {outside}"), &[])
        } else {
            self.ids(&inside, &[])
        }
    }

    /// L'expéditeur d'un message.
    pub(crate) fn sender(&self, message: MessageId) -> Result<Option<(String, Option<String>)>> {
        Ok(self
            .connection()
            .query_row(
                "SELECT from_addr, from_name FROM messages WHERE id = ?1",
                [message.0],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Où ce message est rangé : le dossier où on le cherche d'abord en tête, la corbeille à la fin.
    ///
    /// # Errors
    ///
    /// [`crate::Error::Sqlite`].
    pub fn places(&self, message: MessageId) -> Result<Vec<Place>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT f.id, f.account_id, f.path, f.kind, a.display_name, r.flags
             FROM refs r JOIN folders f ON f.id = r.folder_id JOIN accounts a ON a.id = f.account_id
             WHERE r.message_id = ?1 ORDER BY f.path, f.id",
        )?;
        let rows = statement.query_map([message.0], |row| {
            Ok(Place {
                folder: Folder {
                    id: FolderId(row.get(0)?),
                    account: crate::model::AccountId(row.get(1)?),
                    path: row.get(2)?,
                    kind: FolderKind::from_str_lossy(&row.get::<_, String>(3)?),
                },
                account: row.get(4)?,
                flags: MessageFlags::from_bits_truncate(row.get(5)?),
            })
        })?;
        let mut places = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        places.sort_by_key(|it| match it.folder.kind {
            FolderKind::Other => 0,
            FolderKind::Inbox => 1,
            FolderKind::Sent => 2,
            FolderKind::Drafts => 3,
            // Chez Gmail, tout y est : le dossier ne dit rien.
            FolderKind::Archive => 4,
            FolderKind::Junk => 5,
            FolderKind::Trash => 6,
        });
        Ok(places)
    }

    fn ids(&self, sql: &str, values: &[String]) -> Result<Vec<MessageId>> {
        let mut statement = self.connection().prepare_cached(sql)?;
        let rows =
            statement.query_map(params_from_iter(values), |row| row.get(0).map(MessageId))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
}
