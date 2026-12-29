//! Les deux sorties d'un envoi refusé : le corriger, ou le jeter.
//!
//! ## Une ligne `failed`, et elle seule
//!
//! C'est l'état où l'on sait que rien n'est parti et que rien ne repartira. `queued` s'annule
//! ([`Store::cancel_outgoing`]), `committing` se tranche ([`Store::resolve_doubt`]), et `sent` est
//! parti. Le refus est dans le `WHERE` : une ligne renvoyée entre l'affichage et le clic n'est plus
//! `failed`, et ne sort pas.
//!
//! ## Corriger ne perd jamais la seule copie
//!
//! Contrairement à une annulation ([`crate::store::recall`]), rien ne presse : le message ne part
//! pas. S'il ne se relit pas **en entier**, la ligne reste donc dans la file, qui porte la seule copie
//! complète, et rien n'est rangé dans les brouillons — deux exemplaires pourraient partir tous les deux.

use rusqlite::params;

use crate::error::Result;
use crate::model::{OutboxId, SendState};
use crate::store::Store;
use crate::store::drafts::{DraftId, write_draft};
use crate::store::recall::{Recall, Reread};

/// Ce qu'une correction a donné.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Corrected {
    /// La ligne n'est plus un envoi refusé : rien n'a changé.
    NotFailed,
    /// Le message est dans les brouillons, et plus dans la file.
    Draft(DraftId),
    /// Le message ne se relit pas en entier : **la ligne est toujours là**.
    Unreadable,
}

impl Store {
    /// Le premier temps d'une correction. `None` si la ligne n'est pas un envoi refusé. La relecture se
    /// fait ensuite sans le store, par [`Recall::reread`].
    ///
    /// # Errors
    ///
    /// [`crate::Error`] si le store n'est pas lisible.
    pub fn start_correction(&self, id: OutboxId) -> Result<Option<Recall>> {
        self.start_reread(id, SendState::Failed)
    }

    /// Le dernier temps : retire la ligne et range le brouillon, dans la même écriture.
    ///
    /// # Errors
    ///
    /// [`crate::Error`] si l'écriture échoue. Rien n'a alors changé.
    pub fn finish_correction(&self, reread: Reread, now: i64) -> Result<Corrected> {
        let (id, Some(draft)) = reread.whole() else {
            return Ok(Corrected::Unreadable);
        };
        let kept = self.durably(|conn| {
            let changed = conn.execute(
                "DELETE FROM outbox WHERE id = ?1 AND state = ?2",
                params![id.0, SendState::Failed.as_str()],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            write_draft(conn, &draft, now).map(Some)
        })?;
        Ok(kept.map_or(Corrected::NotFailed, |draft| {
            tracing::info!(job = id.0, "envoi refusé rendu aux brouillons");
            Corrected::Draft(draft)
        }))
    }

    /// Jette un envoi refusé. Rend `false`, sans rien écrire, si la ligne n'en est pas un.
    ///
    /// [`Store::forget_outgoing`] retire aussi les lignes envoyées, dont la copie dans « Envoyés » peut
    /// encore être à déposer : ici, un écran en retard ne doit pas pouvoir l'emporter.
    ///
    /// # Errors
    ///
    /// [`crate::Error`] si l'écriture échoue.
    pub fn discard_failed(&self, id: OutboxId) -> Result<bool> {
        let changed = self.durably(|conn| {
            Ok(conn.execute(
                "DELETE FROM outbox WHERE id = ?1 AND state = ?2",
                params![id.0, SendState::Failed.as_str()],
            )?)
        })?;
        if changed > 0 {
            tracing::info!(job = id.0, "envoi refusé jeté");
        }
        Ok(changed > 0)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const RAW: &str = "From: marie@exemple.invalid\r\nTo: jean@exemple.invalid\r\n\
        Subject: devis\r\nIn-Reply-To: <b@x.invalid>\r\nReferences: <a@x.invalid> <b@x.invalid>\r\n\
        MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"F\"\r\n\r\n\
        --F\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nle texte\r\n\
        --F\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
        Content-Disposition: attachment; filename=\"a.pdf\"\r\n\r\n%PDF\r\n--F--\r\n";

    const ALL: [SendState; 5] = [
        SendState::Queued,
        SendState::Sending,
        SendState::Committing,
        SendState::Sent,
        SendState::Failed,
    ];

    /// Une ligne de file dans cet état, avec ces octets.
    fn line(raw: &[u8], state: SendState) -> (tempfile::TempDir, Store, OutboxId) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        writer.commit().unwrap();
        let blob = store.blobs().put(raw).unwrap().hash;
        let to = ["jean@exemple.invalid", "cache@exemple.invalid"].map(str::to_owned);
        let id = store
            .enqueue(account, blob, "marie@exemple.invalid", &to, 1, 1, None)
            .unwrap();
        put(&store, id, state);
        (dir, store, id)
    }

    fn put(store: &Store, id: OutboxId, state: SendState) {
        let set = "UPDATE outbox SET state = ?1 WHERE id = ?2";
        let changed = store
            .connection()
            .execute(set, params![state.as_str(), id.0])
            .unwrap();
        assert_eq!(changed, 1);
    }

    fn count(store: &Store) -> i64 {
        store
            .connection()
            .query_row("SELECT count(*) FROM outbox", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_refused_message_comes_back_whole_and_leaves_the_queue() {
        let (_dir, store, id) = line(RAW.as_bytes(), SendState::Failed);
        let reread = store.start_correction(id).unwrap().unwrap().reread();
        let Corrected::Draft(draft) = store.finish_correction(reread, 2).unwrap() else {
            panic!("pas rendu");
        };
        assert_eq!(count(&store), 0);
        let draft = store.draft(draft).unwrap().unwrap();
        assert_eq!(draft.to, "jean@exemple.invalid");
        assert_eq!(draft.bcc, "cache@exemple.invalid");
        assert_eq!(draft.body.trim_end(), "le texte");
        assert_eq!(draft.in_reply_to.as_deref(), Some("b@x.invalid"));
        assert_eq!(draft.references, ["a@x.invalid", "b@x.invalid"]);
        assert_eq!(draft.attachments.len(), 1);
        assert_eq!(draft.attachments[0].filename, "a.pdf");
    }

    #[test]
    fn only_a_refused_line_is_corrected_or_thrown_away() {
        for state in ALL {
            let (_dir, store, id) = line(RAW.as_bytes(), state);
            let failed = state == SendState::Failed;
            let started = store.start_correction(id).unwrap();
            assert_eq!(started.is_some(), failed, "{state:?}");
            assert_eq!(store.discard_failed(id).unwrap(), failed, "{state:?}");
            assert_eq!(count(&store), i64::from(!failed), "{state:?}");
        }
        let (_dir, store, _) = line(RAW.as_bytes(), SendState::Failed);
        assert!(store.start_correction(OutboxId(99)).unwrap().is_none());
        assert!(!store.discard_failed(OutboxId(99)).unwrap());
    }

    /// La ligne a changé d'état pendant la relecture — « Renvoyer », d'un autre poste : elle part, donc
    /// elle ne revient pas aussi dans les brouillons.
    #[test]
    fn a_line_sent_again_meanwhile_is_left_alone() {
        for state in ALL.into_iter().filter(|it| *it != SendState::Failed) {
            let (_dir, store, id) = line(RAW.as_bytes(), SendState::Failed);
            let reread = store.start_correction(id).unwrap().unwrap().reread();
            put(&store, id, state);
            let done = store.finish_correction(reread, 2).unwrap();
            assert_eq!(done, Corrected::NotFailed, "{state:?}");
            assert_eq!(count(&store), 1, "{state:?}");
            assert!(store.drafts().unwrap().is_empty(), "{state:?}");
        }
    }

    /// Un message relu en partie, un contenu perdu, une ligne abîmée : la file garde la seule copie.
    #[test]
    fn what_cannot_be_read_whole_stays_in_the_queue() {
        let marks = format!("filename=\"a.pdf\"; x={}", "'*b".repeat(20_000));
        let piece = RAW.replace("filename=\"a.pdf\"", &marks);
        let partly = RAW.replace("devis", &format!("devis{}", " =?aa?q?".repeat(20_000)));
        for raw in [piece, partly] {
            let (_dir, store, id) = line(raw.as_bytes(), SendState::Failed);
            let reread = store.start_correction(id).unwrap().unwrap().reread();
            assert!(reread.is_partial() || !reread.missing().is_empty());
            let done = store.finish_correction(reread, 2).unwrap();
            assert_eq!(done, Corrected::Unreadable);
            assert_eq!(count(&store), 1);
            assert!(store.drafts().unwrap().is_empty());
        }
        for broken in [
            format!("UPDATE outbox SET blob_hash = x'{}'", "07".repeat(32)),
            "UPDATE outbox SET blob_hash = x'07'".to_owned(),
        ] {
            let (_dir, store, id) = line(RAW.as_bytes(), SendState::Failed);
            store.connection().execute(&broken, []).unwrap();
            let reread = store.start_correction(id).unwrap().unwrap().reread();
            let done = store.finish_correction(reread, 2).unwrap();
            assert_eq!(done, Corrected::Unreadable, "{broken}");
            assert_eq!(count(&store), 1, "{broken}");
            // Et elle se jette : c'est la seule sortie qui lui reste.
            assert!(store.discard_failed(id).unwrap());
        }
    }
}
