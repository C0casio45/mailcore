//! La copie dans « Envoyés » de ce que le facteur a remis.
//!
//! ## Pourquoi ici, et pas chez le facteur
//!
//! Remettre un message par SMTP n'en laisse aucune trace chez le serveur IMAP : c'est le client
//! qui range sa copie, par `APPEND`. Gmail fait exception — il range lui-même ce qui passe par
//! son SMTP. Le dépôt vit **dans la synchronisation du compte**, après `ENABLE` et avant le
//! premier `EXAMINE` de la moisson, pour trois raisons :
//!
//! - la session IMAP est déjà ouverte et authentifiée — le facteur parle SMTP, pas IMAP ;
//! - la moisson qui suit relit « Envoyés » et y trouve la copie, donc la liste locale la montre
//!   sans attendre un autre passage ;
//! - chaque synchronisation reprend ce qui reste à déposer : une coupure ne perd rien.
//!
//! ## Jamais deux copies
//!
//! Avant tout `APPEND`, la copie est cherchée dans « Envoyés » par son `Message-ID`. Une réponse
//! `OK` perdue — la connexion coupée après que le serveur a rangé le message — laisse la ligne en
//! attente, et c'est cette recherche qui empêche la seconde copie au passage suivant. Pour la même
//! raison, un message dont le `Message-ID` ne se cherche pas n'est **jamais** déposé : rien ne
//! garantirait qu'il ne l'est pas déjà.
//!
//! ## Ce que la copie ne porte pas
//!
//! Le blob est le message tel qu'il est parti, et `Bcc` n'y est jamais écrit — c'est ce qui
//! empêche un destinataire de le lire. La copie déposée ne dit donc pas qui était en copie
//! cachée ; ces adresses restent dans la file, `outbox.recipients`.
//!
//! ## Ce que ce module ne touche pas
//!
//! L'état d'envoi. Une copie refusée ne fait pas d'un message parti un message à renvoyer : la
//! décision est rangée dans `outbox.filed`, à part, et rien d'autre ne change.

use std::io::{Read, Write};

use mailcore::{AccountId, BlobHash, Filing, FolderKind, Store, Unfiled};

use crate::client::Client;
use crate::error::{Error, Result};
use crate::sync::Discovered;

/// La capacité par laquelle Gmail se reconnaît.
pub const GMAIL: &str = "X-GM-EXT-1";

/// Au plus tant d'octets lus pour trouver la fin des en-têtes d'un message à déposer. Un message
/// composé ici a quelques centaines d'octets d'en-têtes ; au-delà, la recherche s'arrête et lit ce
/// qu'elle a.
const HEADER_LIMIT: usize = 256 * 1024;

/// Ce qu'un passage a décidé, message par message.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Filed {
    /// Copies déposées par `APPEND`.
    pub appended: usize,
    /// Copies trouvées déjà présentes — un autre client, ou un `APPEND` dont la réponse s'est
    /// perdue.
    pub found: usize,
    /// Messages dont le serveur range lui-même la copie.
    pub server: usize,
    /// Messages sans dossier « Envoyés » unique où déposer.
    pub nowhere: usize,
    /// Refus comptés pendant ce passage — un dépôt n'est abandonné qu'au dernier.
    pub refusals: usize,
}

/// Dépose dans « Envoyés » la copie de chaque message parti de `account` qui l'attend encore.
///
/// `folders` est la liste que la découverte vient de rendre : le dossier « Envoyés » y est
/// cherché, jamais deviné par son nom ici.
///
/// ## Les erreurs sont triées, pas propagées en bloc
///
/// Un dépôt raté ne doit jamais empêcher le courrier d'arriver, mais une connexion dans un état
/// inconnu ne doit pas servir à la moisson. D'où :
///
/// - un **refus** (`NO`, `BAD`) est compté sur la ligne, et le passage continue : la connexion
///   est intacte. Au [`mailcore::store::outbox::FILING_REFUSALS`]-ième, la copie est abandonnée ;
/// - un message qui n'a **pas la taille** annoncée est abandonné tout de suite — relire le même
///   blob donnera la même taille —, et l'erreur remonte : la connexion est au milieu d'un
///   littéral ;
/// - un dialogue **hors protocole** compte un refus et remonte : la connexion n'est plus sûre,
///   et cinq synchronisations ratées au plus, pas une infinité ;
/// - un « Envoyés » qui **ne s'ouvre pas**, ou un message **illisible**, compte un refus ; un
///   message qui devient illisible au milieu de son dépôt remonte en plus, comme une taille
///   fausse ;
/// - une **coupure** remonte sans rien compter : elle ne dit rien du serveur.
///
/// # Errors
///
/// Une erreur de réseau, de store, ou une connexion laissée dans un état inutilisable.
pub fn file_sent<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    account: AccountId,
    folders: &[Discovered],
) -> Result<Filed> {
    let mut filed = Filed::default();
    // La question la moins chère d'abord : presque toujours, rien n'attend.
    let pending = store.unfiled(account)?;
    if pending.is_empty() {
        return Ok(filed);
    }

    if client.has(GMAIL) && sends_through_gmail(store, account)? {
        for line in &pending {
            if store.record_filing(line.id, Filing::Server)? {
                filed.server += 1;
            }
        }
        tracing::info!(
            account = account.0,
            count = filed.server,
            "copies dans Envoyés rangées par le serveur lui-même"
        );
        return Ok(filed);
    }

    let mut sent = folders.iter().filter(|it| it.kind == FolderKind::Sent);
    let (Some(target), None) = (sent.next(), sent.next()) else {
        let found = folders
            .iter()
            .filter(|it| it.kind == FolderKind::Sent)
            .count();
        for line in &pending {
            if store.record_filing(line.id, Filing::Nowhere)? {
                filed.nowhere += 1;
            }
        }
        tracing::warn!(
            account = account.0,
            sent_folders = found,
            count = filed.nowhere,
            "pas un dossier Envoyés unique : copies non déposées"
        );
        return Ok(filed);
    };

    // Une boîte qu'on ne peut pas ouvrir est un refus pour chaque ligne, compté : sans ça, un
    // « Envoyés » fermé ferait échouer chaque synchronisation avant la moisson, pour toujours.
    if let Err(error) = client.examine(&target.remote_name) {
        let Error::Refused { .. } = error else {
            return Err(error);
        };
        for line in &pending {
            filed.refusals += 1;
            store.refuse_filing(line.id)?;
        }
        tracing::warn!(
            account = account.0,
            count = pending.len(),
            "Envoyés ne s'ouvre pas : dépôt refusé"
        );
        return Ok(filed);
    }
    for line in &pending {
        match file_one(client, store, &target.remote_name, line) {
            Ok(Outcome::Appended) => {
                if store.record_filing(line.id, Filing::Filed)? {
                    filed.appended += 1;
                }
                tracing::info!(job = line.id.0, "copie déposée dans Envoyés");
            }
            Ok(Outcome::Found) => {
                if store.record_filing(line.id, Filing::Filed)? {
                    filed.found += 1;
                }
                tracing::info!(job = line.id.0, "copie déjà présente dans Envoyés");
            }
            Ok(Outcome::Unsearchable) => {
                store.record_filing(line.id, Filing::Refused)?;
                tracing::warn!(
                    job = line.id.0,
                    "Message-ID introuvable ou impossible à chercher : copie non déposée"
                );
            }
            Ok(Outcome::Unreadable) => {
                // Un blob absent ou abîmé ne se répare pas tout seul, mais un disque peut
                // revenir : compté, comme un refus — cinq passages, pas un blocage.
                filed.refusals += 1;
                let gave_up = store.refuse_filing(line.id)?;
                tracing::warn!(job = line.id.0, gave_up, "message à déposer illisible");
            }
            Err(error) => match error {
                Error::Refused { .. } => {
                    filed.refusals += 1;
                    let gave_up = store.refuse_filing(line.id)?;
                    tracing::warn!(job = line.id.0, gave_up, "dépôt refusé par le serveur");
                }
                Error::SizeMismatch { .. } => {
                    store.record_filing(line.id, Filing::Refused)?;
                    tracing::warn!(job = line.id.0, error = %error.for_log(), "copie abandonnée");
                    return Err(error);
                }
                Error::Unreadable { .. } => {
                    let gave_up = store.refuse_filing(line.id)?;
                    tracing::warn!(
                        job = line.id.0,
                        gave_up,
                        "message illisible en cours de dépôt"
                    );
                    return Err(error);
                }
                Error::Malformed { .. } => {
                    let gave_up = store.refuse_filing(line.id)?;
                    tracing::warn!(job = line.id.0, error = %error.for_log(), gave_up, "dépôt hors protocole");
                    return Err(error);
                }
                other => return Err(other),
            },
        }
    }
    Ok(filed)
}

/// Vrai si le compte envoie par Gmail, ou si son serveur d'envoi n'est plus connu.
///
/// Gmail ne range la copie que de ce qui passe par **son** serveur d'envoi. Lire chez lui et envoyer
/// ailleurs laissait le message sans copie nulle part, et la ligne disait « rangée par le serveur ».
/// Le relais d'entreprise, `smtp-relay.gmail.com`, ne range rien non plus.
fn sends_through_gmail(store: &Store, account: AccountId) -> Result<bool> {
    let submission = store
        .full_accounts()?
        .into_iter()
        .find(|it| it.id == account)
        .and_then(|it| it.submission);
    Ok(submission.is_none_or(|it| {
        let host = it.host.trim_end_matches('.');
        ["smtp.gmail.com", "smtp.googlemail.com"]
            .iter()
            .any(|gmail| host.eq_ignore_ascii_case(gmail))
    }))
}

/// Ce que le dépôt d'une ligne a fait.
enum Outcome {
    /// Déposée par `APPEND`.
    Appended,
    /// Déjà présente.
    Found,
    /// Son `Message-ID` ne se lit pas ou ne se cherche pas : rien n'est déposé.
    Unsearchable,
    /// Son blob ne s'ouvre pas ou ne se lit pas.
    Unreadable,
}

/// Cherche la copie d'une ligne dans la boîte déjà ouverte, puis la dépose si elle n'y est pas.
fn file_one<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    mailbox: &[u8],
    line: &Unfiled,
) -> Result<Outcome> {
    let id = match store.blobs().open(line.blob) {
        Ok(mut reader) => match message_id(&mut reader) {
            Ok(id) => id,
            Err(_) => return Ok(Outcome::Unreadable),
        },
        Err(_) => return Ok(Outcome::Unreadable),
    };
    let Some(id) = id else {
        return Ok(Outcome::Unsearchable);
    };
    match client.uid_search_header("Message-ID", &id)? {
        None => return Ok(Outcome::Unsearchable),
        Some(found) if !found.is_empty() => return Ok(Outcome::Found),
        Some(_) => {}
    }
    let Some((stored, filed)) = measure(store, line.blob) else {
        return Ok(Outcome::Unreadable);
    };
    // Une taille en file qui n'est pas celle du blob reste une faute : l'écart passe dans l'annonce,
    // et `append` refuse, comme pour un message qui n'a rien à convertir.
    let size = match line.size {
        0 => filed,
        known => known.saturating_add(filed.saturating_sub(stored)),
    };
    let Ok(body) = store.blobs().open(line.blob) else {
        return Ok(Outcome::Unreadable);
    };
    client.append(mailbox, size, &mut WireLines::new(body))?;
    Ok(Outcome::Appended)
}

/// La taille d'un blob, puis celle de sa copie une fois ses fins de ligne converties, comptées en le
/// lisant par morceaux. `None` s'il ne se lit pas.
fn measure(store: &Store, blob: BlobHash) -> Option<(u64, u64)> {
    let mut lines = WireLines::new(store.blobs().open(blob).ok()?);
    let filed = std::io::copy(&mut lines, &mut std::io::sink()).ok()?;
    Some((lines.taken, filed))
}

/// Un message lu avec les fins de ligne du protocole : `\n` nu et `\r` seul y deviennent `CRLF`.
///
/// Un message écrit avant que le compositeur ne pose ses `CRLF` a des `\n` nus dans son texte. Le
/// `DATA` les convertit en l'envoyant ; sans la même conversion ici, la copie n'était pas ce qui est
/// parti, et un serveur strict pouvait la refuser. Le blob, lui, n'est pas réécrit : son empreinte
/// est ce que la file désigne. Un message qui a déjà ses `CRLF` ressort à l'octet près.
struct WireLines<R> {
    inner: R,
    /// Ce qui a été lu de `inner`.
    taken: u64,
    /// Le dernier octet lu était un `\r`, déjà rendu en `CRLF` : un `\n` qui suit en fait partie.
    after_cr: bool,
    ready: Vec<u8>,
    served: usize,
}

impl<R: Read> WireLines<R> {
    const fn new(inner: R) -> Self {
        Self {
            inner,
            taken: 0,
            after_cr: false,
            ready: Vec::new(),
            served: 0,
        }
    }
}

impl<R: Read> Read for WireLines<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        // Une boucle : un bloc fait du seul `\n` d'un `CRLF` déjà rendu ne donne rien, et rendre
        // zéro voudrait dire que le message est fini.
        while self.served == self.ready.len() {
            let mut chunk = [0_u8; 8 * 1024];
            let read = self.inner.read(&mut chunk)?;
            if read == 0 {
                return Ok(0);
            }
            self.taken += read as u64;
            self.ready.clear();
            self.served = 0;
            for &byte in &chunk[..read] {
                match byte {
                    b'\n' if self.after_cr => {}
                    b'\r' | b'\n' => self.ready.extend_from_slice(b"\r\n"),
                    other => self.ready.push(other),
                }
                self.after_cr = byte == b'\r';
            }
        }
        let count = buffer.len().min(self.ready.len() - self.served);
        buffer[..count].copy_from_slice(&self.ready[self.served..self.served + count]);
        self.served += count;
        Ok(count)
    }
}

/// Le `Message-ID` d'un message, chevrons compris, lu dans ses seuls en-têtes.
///
/// `None` si l'en-tête manque, ou si sa valeur ne peut pas partir telle quelle dans une recherche :
/// vide, hors ASCII imprimable, avec une espace ou un chevron à l'intérieur. Le message est celui
/// que nous avons composé, mais la règle est celle de toute entrée : une valeur qui ne se cherche
/// pas exactement ne se cherche pas du tout.
///
/// # Errors
///
/// L'erreur de lecture du blob.
pub fn message_id(reader: &mut dyn Read) -> Result<Option<String>> {
    let mut header = Vec::new();
    let mut chunk = [0_u8; 8 * 1024];
    while header.len() < HEADER_LIMIT {
        let read = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => read,
            Err(source) if source.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(Error::Network(source)),
        };
        let from = header.len().saturating_sub(3);
        header.extend_from_slice(&chunk[..read]);
        if let Some(end) = header_end(&header[from..]) {
            header.truncate(from + end);
            break;
        }
    }
    header.truncate(HEADER_LIMIT);
    header.extend_from_slice(b"\r\n\r\n");
    let Some(parsed) = mailcore::mime::headers(&header) else {
        return Ok(None);
    };
    let Some(raw) = parsed.message_id() else {
        return Ok(None);
    };
    let bare = raw.trim().trim_start_matches('<').trim_end_matches('>');
    let usable = !bare.is_empty()
        && bare
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'<' && byte != b'>' && byte != b'"');
    Ok(usable.then(|| format!("<{bare}>")))
}

/// La position de la fin des en-têtes — après la ligne vide — dans `bytes`, si elle y est.
fn header_end(bytes: &[u8]) -> Option<usize> {
    let crlf = bytes
        .windows(4)
        .position(|it| it == b"\r\n\r\n")
        .map(|at| at + 4);
    let lf = bytes
        .windows(2)
        .position(|it| it == b"\n\n")
        .map(|at| at + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{WireLines, message_id};
    use std::io::Read;

    fn id(text: &[u8]) -> Option<String> {
        message_id(&mut &text[..]).unwrap()
    }

    #[test]
    fn the_message_id_is_read_in_the_headers_with_its_angle_brackets() {
        assert_eq!(
            id(b"From: a@b.fr\r\nMessage-ID: <x.1@b.fr>\r\nSubject: s\r\n\r\ncorps"),
            Some("<x.1@b.fr>".to_owned())
        );
        // Plié sur deux lignes, comme un long identifiant peut l'être.
        assert_eq!(
            id(b"Message-ID:\r\n <x.2@b.fr>\r\n\r\n"),
            Some("<x.2@b.fr>".to_owned())
        );
        // Des fins de ligne nues.
        assert_eq!(
            id(b"Message-Id: <x.3@b.fr>\n\ncorps"),
            Some("<x.3@b.fr>".to_owned())
        );
    }

    #[test]
    fn a_message_id_in_the_body_is_not_the_message_id() {
        assert_eq!(
            id(b"From: a@b.fr\r\n\r\nMessage-ID: <corps@b.fr>\r\n"),
            None
        );
        assert_eq!(id(b"From: a@b.fr\n\nMessage-ID: <corps@b.fr>\n"), None);
    }

    #[test]
    fn a_message_id_that_cannot_be_searched_exactly_is_none() {
        for text in [
            &b"From: a@b.fr\r\n\r\n"[..],
            b"Message-ID: <>\r\n\r\n",
            b"Message-ID: <a b@c.fr>\r\n\r\n",
            b"Message-ID: <a\"b@c.fr>\r\n\r\n",
            "Message-ID: <é@c.fr>\r\n\r\n".as_bytes(),
            b"",
        ] {
            assert_eq!(id(text), None, "{}", String::from_utf8_lossy(text));
        }
    }

    #[test]
    fn the_reading_stops_at_the_limit_on_endless_headers() {
        let mut text = b"Message-ID: <loin@b.fr>\r\n".to_vec();
        text.extend(std::iter::repeat_n(b"X-Bruit: 0123456789\r\n".as_slice(), 40_000).flatten());
        assert!(text.len() > super::HEADER_LIMIT);
        // Lu avant la limite : trouvé, sans lire la suite.
        assert_eq!(id(&text), Some("<loin@b.fr>".to_owned()));
    }

    #[test]
    fn line_ends_are_converted_the_same_wherever_the_reads_fall() {
        /// Rend `size` octets à la fois : un `CRLF` tombe à cheval sur deux lectures.
        struct Slow<'a>(&'a [u8], usize);
        impl Read for Slow<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.1.min(buffer.len()).min(self.0.len());
                buffer[..count].copy_from_slice(&self.0[..count]);
                self.0 = &self.0[count..];
                Ok(count)
            }
        }
        let stored = b"a\r\nb\nc\rd\r\r\n\n\r\n\xff\0fin\r";
        let expected = b"a\r\nb\r\nc\r\nd\r\n\r\n\r\n\r\n\xff\0fin\r\n";
        for size in 1..=stored.len() {
            let mut lines = WireLines::new(Slow(stored, size));
            let mut out = Vec::new();
            lines.read_to_end(&mut out).unwrap();
            assert_eq!(out, expected, "lectures de {size}");
            assert_eq!(lines.taken, stored.len() as u64);
            // Déjà conforme : rien ne change.
            let mut again = Vec::new();
            WireLines::new(Slow(expected, size))
                .read_to_end(&mut again)
                .unwrap();
            assert_eq!(again, expected);
        }
    }
}
