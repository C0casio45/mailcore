//! « Annuler l'envoi » rend le message : la ligne de file redevient un brouillon.
//!
//! ## Une seule transaction, et rien d'autre ne le garantirait
//!
//! Retirer la ligne puis ranger un brouillon laisserait un instant où le message n'est nulle part ;
//! l'ordre inverse, un instant où il part **et** reste à écrire. Le `DELETE … WHERE state = 'queued'`
//! de [`Store::cancel_outgoing`] et l'insertion du brouillon sont donc validés ensemble : une ligne
//! déjà prise par le facteur n'est pas retirée, et ne rend rien.
//!
//! ## Le brouillon est relu dans les octets de la file
//!
//! Pas dans la mémoire de qui a envoyé : l'annulation marche aussi depuis le panneau de la file après
//! un redémarrage, ou en ligne de commande. Les octets portent tout — destinataires, objet, texte, fil
//! et pièces —, et les copies cachées sont les destinataires de l'enveloppe qu'aucun en-tête ne nomme.
//!
//! ## Trois temps, pour ne pas tenir la boîte
//!
//! Relire décompresse tout le message et range ses pièces : avec vingt-cinq mégaoctets, les autres
//! clients d'un démon attendaient. [`Store::start_recall`] note de quoi relire, [`Recall::reread`]
//! relit **sans le store**, [`Store::finish_recall`] tranche. C'est sûr face au facteur parce que rien
//! n'est décidé avant le dernier temps : une ligne prise entre-temps n'est plus `queued`, et le `WHERE`
//! la refuse. Un numéro de file ne resert jamais (`AUTOINCREMENT`) et un contenu est nommé par son
//! empreinte : ce qui a été relu est bien ce message-là.

use mail_parser::MessageParser;
use rusqlite::params;

use crate::error::Result;
use crate::model::{OutboxId, Outgoing, SendState};
use crate::store::Store;
use crate::store::blobs::{BlobStore as _, FsBlobStore};
use crate::store::drafts::{Draft, DraftAttachment, DraftId, write_draft};
use crate::{addresses, query};

/// Ce qu'une annulation a donné.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recalled {
    /// La ligne n'était plus en attente : rien n'a changé.
    TooLate,
    /// Le message ne partira pas, et il est dans les brouillons.
    Draft(DraftId),
    /// Le message ne partira pas, et il n'a pas pu être rendu : son contenu ne se relit pas.
    Unreadable,
}

/// De quoi relire un envoi à annuler, sans tenir le store. Voir [`Store::start_recall`].
pub struct Recall {
    id: OutboxId,
    /// `None` si la ligne elle-même ne se lit pas.
    line: Option<Outgoing>,
    /// La signature du compte, en texte.
    signature: Option<String>,
    /// La signature n'a pas pu être lue : si le texte en porte une, elle y reste.
    signature_unread: bool,
    blobs: FsBlobStore,
}

/// Un envoi relu, pas encore annulé. Voir [`Store::finish_recall`].
pub struct Reread {
    id: OutboxId,
    draft: Option<Draft>,
    missing: Vec<String>,
}

// À la main : un `Debug` dérivé écrirait les destinataires et le texte du message.
impl std::fmt::Debug for Recall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recall")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Reread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reread")
            .field("id", &self.id)
            .field("lisible", &self.draft.is_some())
            .finish_non_exhaustive()
    }
}

impl Reread {
    /// Le nom des pièces qui n'ont pas pu être rangées : le brouillon revient sans elles. **À dire** —
    /// renvoyé tel quel, le message partirait sans.
    #[must_use]
    pub fn missing(&self) -> &[String] {
        &self.missing
    }
}

impl Store {
    /// Annule un envoi pas commencé, et en refait un brouillon.
    ///
    /// **Annuler passe avant rendre.** Un message qui ne se relit pas s'annule quand même : une
    /// relecture ratée empêchait l'annulation, et si le contenu, lui, se lisait — une pièce qu'on ne
    /// sait plus ranger —, le message partait malgré le geste.
    ///
    /// # Errors
    ///
    /// [`crate::Error`] si l'annulation elle-même ne s'écrit pas. Rien n'est alors annulé.
    pub fn recall_outgoing(&self, id: OutboxId, now: i64) -> Result<Recalled> {
        match self.start_recall(id)? {
            Some(recall) => self.finish_recall(recall.reread(), now),
            None => Ok(Recalled::TooLate),
        }
    }

    /// Le premier temps : ce qu'il faut pour relire. `None` si la ligne n'est plus en attente.
    ///
    /// # Errors
    ///
    /// [`crate::Error`] si le store n'est pas lisible.
    pub fn start_recall(&self, id: OutboxId) -> Result<Option<Recall>> {
        let line = match self.outgoing(id) {
            Ok(Some(line)) if line.state == SendState::Queued => Some(line),
            Ok(_) => return Ok(None),
            // La ligne est abîmée : son état ne se lit pas ici, le `WHERE` le lira.
            Err(source @ crate::Error::CorruptRow { .. }) => {
                tracing::warn!(job = id.0, %source, "ligne à annuler illisible");
                None
            }
            Err(other) => return Err(other),
        };
        let signature = line
            .as_ref()
            .map_or(Ok(None), |it| self.signature(it.account));
        let signature_unread = signature
            .as_ref()
            .inspect_err(|source| tracing::warn!(%source, "signature illisible"))
            .is_err();
        Ok(Some(Recall {
            id,
            line,
            signature: signature.ok().flatten().map(|it| it.to_text()),
            signature_unread,
            blobs: self.blobs_apart(),
        }))
    }

    /// Le dernier temps : annule, et range le brouillon dans la même écriture.
    ///
    /// # Errors
    ///
    /// [`crate::Error`] si l'annulation elle-même ne s'écrit pas. Rien n'est alors annulé.
    pub fn finish_recall(&self, reread: Reread, now: i64) -> Result<Recalled> {
        let Reread { id, draft, .. } = reread;
        let Some(draft) = draft else {
            return Ok(if self.cancel_outgoing(id)? {
                tracing::warn!(job = id.0, "envoi annulé sans brouillon");
                Recalled::Unreadable
            } else {
                Recalled::TooLate
            });
        };
        let kept = self.durably(|conn| {
            let changed = conn.execute(
                "DELETE FROM outbox WHERE id = ?1 AND state = ?2",
                params![id.0, SendState::Queued.as_str()],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            write_draft(conn, &draft, now).map(Some)
        })?;
        Ok(match kept {
            Some(draft) => {
                tracing::info!(
                    job = id.0,
                    "envoi annulé avant tout départ, rendu aux brouillons"
                );
                Recalled::Draft(draft)
            }
            None => Recalled::TooLate,
        })
    }
}

impl Recall {
    /// Le temps long : relit le message et range ses pièces. **Rien n'est annulé ici**, et un message
    /// qui ne se relit pas n'est pas une erreur — il s'annulera sans brouillon.
    #[must_use]
    pub fn reread(self) -> Reread {
        let reread = self.line.as_ref().and_then(|line| {
            self.draft_of(line)
                .inspect_err(|source| {
                    tracing::warn!(job = self.id.0, %source, "envoi à annuler illisible");
                })
                .ok()
                .flatten()
        });
        let (draft, missing) = reread.unzip();
        Reread {
            id: self.id,
            draft,
            missing: missing.unwrap_or_default(),
        }
    }

    /// Le brouillon que ces octets étaient, et le nom des pièces qui n'ont pas pu être rangées. `None`
    /// s'ils ne se lisent pas comme un message.
    fn draft_of(&self, line: &Outgoing) -> Result<Option<(Draft, Vec<String>)>> {
        let raw = self.blobs.read(line.blob)?;
        let Some(parsed) = MessageParser::default().parse(&raw) else {
            return Ok(None);
        };
        let to = parsed.to().map(query::mailboxes).unwrap_or_default();
        let cc = parsed.cc().map(query::mailboxes).unwrap_or_default();
        let named: Vec<String> = to
            .iter()
            .chain(&cc)
            .map(|it| addresses::one(it).1)
            .collect();
        let bcc: Vec<&str> = line
            .recipients
            .iter()
            .map(String::as_str)
            .filter(|it| !named.iter().any(|named| addresses::same_mailbox(named, it)))
            .collect();

        let mut body = parsed
            .body_text(0)
            // Un texte voyage en `CRLF`, et se tape en `LF` : la signature ne se reconnaîtrait pas.
            .map(|it| it.replace("\r\n", "\n"))
            .unwrap_or_default();
        // La signature n'était pas dans le texte tapé : la laisser la doublerait au prochain envoi.
        // Changée depuis, elle ne se reconnaît plus, et reste alors dans le texte, sans être rejointe.
        let sign = match &self.signature {
            Some(signature) if !signature.trim().is_empty() => {
                match body.trim_end().strip_suffix(signature.trim_end()) {
                    Some(typed) if typed.is_empty() || typed.ends_with("\n\n") => {
                        body = typed.strip_suffix("\n\n").unwrap_or(typed).to_owned();
                        true
                    }
                    _ => false,
                }
            }
            // Une signature illisible ne vaut pas de perdre le texte : elle y reste, si elle y est.
            _ if self.signature_unread => false,
            // Rien à joindre : la case garde sa valeur d'un message neuf.
            _ => true,
        };

        // Une pièce qui ne se range plus — purgée du magasin, et le disque refuse l'écriture — ne fait
        // pas perdre le texte.
        let (mut attachments, mut missing) = (Vec::new(), Vec::new());
        for (filename, mime, bytes) in query::attached_files(&raw, &parsed) {
            match self.blobs.put(&bytes) {
                Ok(put) => attachments.push(DraftAttachment {
                    blob: put.hash,
                    filename,
                    mime,
                    size: bytes.len() as u64,
                }),
                Err(source) => {
                    tracing::warn!(job = self.id.0, %source, "pièce d'un envoi annulé non rangée");
                    missing.push(filename);
                }
            }
        }
        let draft = Draft {
            id: None,
            account: line.account,
            to: to.join(", "),
            cc: cc.join(", "),
            bcc: bcc.join(", "),
            subject: parsed.subject().unwrap_or_default().to_owned(),
            body,
            in_reply_to: parsed.in_reply_to().as_text().map(str::to_owned),
            references: query::reference_chain(&parsed),
            sign,
            attachments,
            updated_at: 0,
        };
        Ok(Some((draft, missing)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::BlobHash;

    /// Un store et un message en file.
    fn queued() -> (tempfile::TempDir, Store, OutboxId) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        writer.commit().unwrap();
        let blob = BlobHash::of(b"x");
        let to = ["jean@exemple.invalid".to_owned()];
        let id = store
            .enqueue(account, blob, "marie@exemple.invalid", &to, 1, 1, None)
            .unwrap();
        (dir, store, id)
    }

    /// La ligne elle-même est abîmée : elle ne se lit pas, et s'annule quand même — sauf déjà prise.
    #[test]
    fn a_queued_line_that_cannot_be_read_is_cancelled_all_the_same() {
        for (state, expected, left) in [
            (SendState::Queued, Recalled::Unreadable, 0),
            (SendState::Committing, Recalled::TooLate, 1),
        ] {
            let (_dir, store, id) = queued();
            store
                .connection()
                .execute(
                    "UPDATE outbox SET blob_hash = x'07', state = ?1",
                    [state.as_str()],
                )
                .unwrap();
            assert!(store.outgoing(id).is_err(), "le cas n'est pas posé");
            assert_eq!(store.recall_outgoing(id, 2).unwrap(), expected);
            let count = "SELECT count(*) FROM outbox";
            let lines: i64 = store
                .connection()
                .query_row(count, [], |row| row.get(0))
                .unwrap();
            assert_eq!(lines, left);
        }
    }
}
