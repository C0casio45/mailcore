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

use mail_parser::MessageParser;
use rusqlite::params;

use crate::error::Result;
use crate::model::{OutboxId, Outgoing, SendState};
use crate::store::Store;
use crate::store::drafts::{Draft, DraftAttachment, DraftId, write_draft};
use crate::{addresses, query};

/// Ce qu'une annulation a donné.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recalled {
    /// La ligne n'était plus en attente : rien n'a changé.
    TooLate,
    /// Le message ne partira pas, et il est dans les brouillons.
    Draft(DraftId),
    /// Le message ne partira pas, et il n'a pas pu être rendu : son contenu ne se relit pas, ou une
    /// de ses pièces ne se range plus.
    Unreadable,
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
        let line = match self.outgoing(id) {
            Ok(Some(line)) if line.state == SendState::Queued => line,
            Ok(_) => return Ok(Recalled::TooLate),
            // La ligne est abîmée : son état ne se lit pas ici, le `WHERE` le lira.
            Err(source @ crate::Error::CorruptRow { .. }) => {
                return self.cancel_unread(id, &source);
            }
            Err(other) => return Err(other),
        };
        // Relire — décompresser, ranger les pièces — se fait avant la transaction : le facteur peut
        // prendre la ligne pendant ce temps, et c'est le `WHERE` qui le voit.
        let draft = match self.draft_of(&line) {
            Ok(Some(draft)) => draft,
            Ok(None) => return self.cancel_unread(id, &"ce n'est pas un message"),
            Err(source) => return self.cancel_unread(id, &source),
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

    /// Annule sans rendre de brouillon. Le refus est dans le `WHERE` de [`Store::cancel_outgoing`].
    fn cancel_unread(&self, id: OutboxId, why: &dyn std::fmt::Display) -> Result<Recalled> {
        if !self.cancel_outgoing(id)? {
            return Ok(Recalled::TooLate);
        }
        tracing::warn!(job = id.0, %why, "envoi annulé sans brouillon : contenu illisible");
        Ok(Recalled::Unreadable)
    }

    /// Le brouillon que ces octets étaient. `None` s'ils ne se lisent pas comme un message.
    fn draft_of(&self, line: &Outgoing) -> Result<Option<Draft>> {
        let raw = self.blobs().read(line.blob)?;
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
        let signature = self
            .signature(line.account)
            .map(|it| it.map(|it| it.to_text()));
        let sign = match signature {
            Ok(Some(signature)) if !signature.trim().is_empty() => {
                match body.trim_end().strip_suffix(signature.trim_end()) {
                    Some(typed) if typed.is_empty() || typed.ends_with("\n\n") => {
                        body = typed.strip_suffix("\n\n").unwrap_or(typed).to_owned();
                        true
                    }
                    _ => false,
                }
            }
            // Une signature illisible ne vaut pas de perdre le texte : elle y reste, si elle y est.
            Err(source) => {
                tracing::warn!(%source, "signature illisible, laissée dans le brouillon rendu");
                false
            }
            // Rien à joindre : la case garde sa valeur d'un message neuf.
            _ => true,
        };

        let mut attachments = Vec::new();
        for (filename, mime, bytes) in query::attached_files(&raw, &parsed) {
            attachments.push(DraftAttachment {
                blob: self.blobs().put(&bytes)?.hash,
                filename,
                mime,
                size: bytes.len() as u64,
            });
        }
        Ok(Some(Draft {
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
        }))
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
