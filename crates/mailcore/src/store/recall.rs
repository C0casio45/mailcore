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
//!
//! ## Ce qui n'a pas pu être relu se dit
//!
//! Un message trop coûteux se lit en partie ([`crate::mime`]). L'annulation a lieu quand même, et
//! [`Reread::missing`] et [`Reread::is_partial`] disent ce qui manque au brouillon. Les octets de l'envoi
//! restent au magasin.

use rusqlite::params;

use crate::error::Result;
use crate::model::{OutboxId, Outgoing, SendState};
use crate::store::Store;
use crate::store::blobs::{BlobStore as _, FsBlobStore};
use crate::store::drafts::{Draft, DraftAttachment, DraftId, write_draft};
use crate::{addresses, mime, query};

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
    partial: bool,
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
    /// Le nom des pièces qui n'ont pas pu être reprises : le brouillon revient sans elles. **À dire** —
    /// renvoyé tel quel, le message partirait sans.
    #[must_use]
    pub fn missing(&self) -> &[String] {
        &self.missing
    }

    /// Vrai s'il manque au brouillon autre chose qu'une pièce qu'on sait nommer : le texte, un bout de
    /// l'objet ou des destinataires. **À dire** aussi.
    #[must_use]
    pub fn is_partial(&self) -> bool {
        self.partial
    }

    /// La ligne, et son brouillon s'il porte **tout** le message.
    pub(super) fn whole(self) -> (OutboxId, Option<Draft>) {
        let whole = !self.partial && self.missing.is_empty();
        (self.id, self.draft.filter(|_| whole))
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
        self.start_reread(id, SendState::Queued)
    }

    /// De quoi relire une ligne **dans cet état**, et aucun autre.
    pub(super) fn start_reread(&self, id: OutboxId, state: SendState) -> Result<Option<Recall>> {
        let line = match self.outgoing(id) {
            Ok(Some(line)) if line.state == state => Some(line),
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

/// Ce que la relecture a rendu.
struct Returned {
    draft: Draft,
    missing: Vec<String>,
    partial: bool,
}

/// Ce qu'on montre du nom d'une pièce perdue. Un nom coupé peut faire un mébioctet.
const MAX_NAME: usize = 200;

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
        let (draft, (missing, partial)) = reread.map_or_else(Default::default, |it| {
            (Some(it.draft), (it.missing, it.partial))
        });
        Reread {
            id: self.id,
            draft,
            missing,
            partial,
        }
    }

    /// Le brouillon que ces octets étaient, et ce qui n'a pas pu être repris. `None` s'ils ne se lisent
    /// pas comme un message.
    ///
    /// Par `mime`, comme toute lecture : une pièce transférée peut coûter aussi cher ici qu'à son arrivée.
    fn draft_of(&self, line: &Outgoing) -> Result<Option<Returned>> {
        let raw = self.blobs.read(line.blob)?;
        let Some((parsed, loss)) = mime::parse_telling(&raw) else {
            return Ok(None);
        };
        let partial = loss.beyond(parsed.attachments());
        if partial {
            tracing::warn!(job = self.id.0, "envoi annulé relu en partie");
        }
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
            // Pas séparé de ses pièces, ce n'est pas le texte tapé : rien vaut mieux.
            .filter(|_| !loss.unsplit)
            .unwrap_or_default();
        // La signature n'était pas dans le texte tapé : la laisser la doublerait au prochain envoi.
        // Changée depuis, elle ne se reconnaît plus, et reste alors dans le texte, sans être rejointe.
        let sign = match &self.signature {
            _ if loss.unsplit => true,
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
        let files = query::attached_files(&raw, &parsed).zip(parsed.attachments());
        for ((filename, mime, bytes), part) in files {
            if loss.touches(part) {
                missing.push(filename.chars().take(MAX_NAME).collect());
                continue;
            }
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
        Ok(Some(Returned {
            draft,
            missing,
            partial,
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::attachtext::tests::base64;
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

    /// Ces octets mis en file puis relus, comme avant une annulation.
    fn reread(raw: &str) -> (tempfile::TempDir, Store, Reread) {
        let (dir, store, _) = queued();
        let account = store.outbox().unwrap()[0].account;
        let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
        let to = ["jean@exemple.invalid", "cache@exemple.invalid"].map(str::to_owned);
        let size = raw.len() as u64;
        let id = store
            .enqueue(account, blob, "marie@exemple.invalid", &to, size, 1, None)
            .unwrap();
        let reread = store.start_recall(id).unwrap().unwrap().reread();
        (dir, store, reread)
    }

    /// Un message composé ici : son texte, et des pièces en base64.
    fn sent(subject: &str, files: &[(&str, &[u8])]) -> String {
        let files: String = files
            .iter()
            .map(|(fields, content)| {
                format!(
                    "--F\r\n{fields}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
                    base64(content)
                )
            })
            .collect();
        format!(
            "From: marie@exemple.invalid\r\nTo: Jean <jean@exemple.invalid>\r\n\
             Subject: {subject}\r\nIn-Reply-To: <b@x.invalid>\r\n\
             References: <a@x.invalid> <b@x.invalid>\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"F\"\r\n\r\n\
             --F\r\nContent-Type: multipart/alternative; boundary=\"T\"\r\n\r\n\
             --T\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nvoilà\r\nle devis\r\n\
             --T\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>voilà</p>\r\n--T--\r\n\
             {files}--F--\r\n"
        )
    }

    const PDF: &str = "Content-Type: application/pdf; name=\"a.pdf\"\r\n\
                       Content-Disposition: attachment; filename=\"a.pdf\"";
    const LETTER: &str = "Content-Type: message/rfc822; name=\"tr.eml\"\r\n\
                          Content-Disposition: attachment; filename=\"tr.eml\"";

    fn piece(filename: &str, mime: &str, content: &[u8]) -> DraftAttachment {
        DraftAttachment {
            blob: BlobHash::of(content),
            filename: filename.to_owned(),
            mime: mime.to_owned(),
            size: content.len() as u64,
        }
    }

    /// Le brouillon que [`sent`] rend quand rien ne manque.
    fn whole(account: crate::AccountId, attachments: Vec<DraftAttachment>) -> Draft {
        Draft {
            id: None,
            account,
            to: "Jean <jean@exemple.invalid>".to_owned(),
            cc: String::new(),
            bcc: "cache@exemple.invalid".to_owned(),
            subject: "Éloïse".to_owned(),
            body: "voilà\nle devis".to_owned(),
            in_reply_to: Some("b@x.invalid".to_owned()),
            references: vec!["a@x.invalid".to_owned(), "b@x.invalid".to_owned()],
            sign: true,
            attachments,
            updated_at: 0,
        }
    }

    const SUBJECT: &str = "=?utf-8?q?=C3=89lo=C3=AFse?=";

    /// Rien ne change pour un message ordinaire : le même brouillon, champ par champ, et rien à dire. Et
    /// ce qui l'a composé est la lecture que `mail-parser` en ferait seul.
    #[test]
    fn an_ordinary_message_comes_back_as_it_was() {
        let letter = "Subject: x\r\nContent-Type: multipart/mixed; boundary=I\r\n\r\n\
                      --I\r\n\r\ny\r\n--I\r\nContent-Type: image/png\r\n\r\nz\r\n--I--\r\n";
        let csv = "Content-Type: text/csv; name=\"c.csv\"\r\n\
                   Content-Disposition: attachment; filename=\"c.csv\"";
        let raw = sent(
            SUBJECT,
            &[
                (PDF, b"%PDF-1.4"),
                (LETTER, letter.as_bytes()),
                (csv, b"caf\xe9;1\r\n"),
            ],
        );
        let alone = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert!(mime::parse(raw.as_bytes()).unwrap() == alone);

        let (_dir, store, reread) = reread(&raw);
        assert!(reread.missing().is_empty() && !reread.is_partial());
        let expected = whole(
            store.outbox().unwrap()[0].account,
            vec![
                piece("a.pdf", "application/pdf", b"%PDF-1.4"),
                piece("tr.eml", "message/rfc822", letter.as_bytes()),
                piece("c.csv", "text/csv", b"caf\xe9;1\r\n"),
            ],
        );
        assert_eq!(reread.draft, Some(expected));
    }

    /// Une lettre hors de prix, transférée : la relire pour annuler ne coûte pas plus qu'à son arrivée,
    /// et elle revient entière. Compté en travail d'analyse, pas en durée.
    #[test]
    fn a_costly_letter_sent_on_is_not_opened_to_be_cancelled() {
        use crate::mime::tests::{given_during, without_boundaries, work_on};

        let letter = without_boundaries(8_000);
        let raw = sent(SUBJECT, &[(LETTER, letter.as_bytes()), (PDF, b"%PDF-1.4")]);
        let mut back = None;
        let given = given_during(|| back = Some(reread(&raw)));
        let (_dir, store, reread) = back.unwrap();

        assert!(!given.is_empty(), "lu sans passer par `mime`");
        let work: usize = given.iter().map(|it| work_on(it)).sum();
        let bound = 100 * raw.len();
        assert!(work < bound, "{work}");
        // Le contrôle : l'analyseur seul est bien au-dessus.
        assert!(work_on(raw.as_bytes()) > 10 * bound);

        assert!(reread.missing().is_empty() && !reread.is_partial());
        let expected = whole(
            store.outbox().unwrap()[0].account,
            vec![
                piece("tr.eml", "message/rfc822", letter.as_bytes()),
                piece("a.pdf", "application/pdf", b"%PDF-1.4"),
            ],
        );
        assert_eq!(reread.draft, Some(expected));
    }

    /// Une pièce dont un champ a été coupé ne revient pas à moitié : elle est nommée.
    #[test]
    fn a_piece_read_in_part_is_named_and_left_out() {
        let marks = format!("{PDF}; x={}", "'*b".repeat(20_000)).replace("a.pdf", "devis.pdf");
        let raw = sent(SUBJECT, &[(&marks, b"%PDF-1.4"), (PDF, b"%PDF-1.7")]);
        let (_dir, store, reread) = reread(&raw);
        assert_eq!(reread.missing(), ["devis.pdf"]);
        assert!(!reread.is_partial());
        let kept = vec![piece("a.pdf", "application/pdf", b"%PDF-1.7")];
        let expected = whole(store.outbox().unwrap()[0].account, kept);
        assert_eq!(reread.draft, Some(expected));
    }

    /// Un objet coupé, ou un texte qu'on n'a pas su séparer de ses pièces : c'est dit, le reste revient,
    /// l'annulation a lieu, et l'envoi reste au magasin.
    #[test]
    fn a_message_read_in_part_says_so_and_is_cancelled() {
        let cut = sent(
            &format!("devis{}", " =?aa?q?".repeat(20_000)),
            &[(PDF, b"%PDF")],
        );
        let far = sent(SUBJECT, &[(PDF, b"%PDF")])
            .replace("\"T\"", &format!("\"{}\"", "T".repeat(300)))
            .replace("--T", &format!("--{}", "T".repeat(300)));
        for (raw, body) in [(cut, "voilà\nle devis"), (far, "")] {
            let (_dir, store, reread) = reread(&raw);
            assert!(reread.is_partial() && reread.missing().is_empty());
            let id = reread.id;
            let Recalled::Draft(draft) = store.finish_recall(reread, 2).unwrap() else {
                panic!("pas rendu");
            };
            assert!(store.outgoing(id).unwrap().is_none());
            let draft = store.draft(draft).unwrap().unwrap();
            assert_eq!(draft.body, body);
            assert_eq!(draft.to, "Jean <jean@exemple.invalid>");
            assert_eq!(
                draft.attachments,
                [piece("a.pdf", "application/pdf", b"%PDF")]
            );
            let kept = store.blobs().read(BlobHash::of(raw.as_bytes())).unwrap();
            assert!(kept == raw.as_bytes());
        }
    }

    /// Des en-têtes arrêtés avant leur fin : des destinataires peuvent y manquer, donc c'est dit aussi.
    #[test]
    fn headers_stopped_before_their_end_are_said() {
        let raw = |fields: usize| {
            format!(
                "Subject: devis\r\n{}To: jean@exemple.invalid\r\n\r\nle texte\r\n",
                "X: y\r\n".repeat(fields)
            )
        };
        assert!(!reread(&raw(100)).2.is_partial());
        let (_dir, _store, reread) = reread(&raw(1_000_000));
        assert!(reread.is_partial());
        assert_eq!(reread.draft.unwrap().subject, "devis");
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
