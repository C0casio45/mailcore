//! Lire le contenu d'un message depuis une passe de fond.
//!
//! L'index, les fils et le carnet parcourent tout le courrier, et chacun avait sa règle devant un
//! blob qui ne se lit pas : deux propageaient l'erreur — un seul fichier abîmé arrêtait la passe,
//! et toutes les suivantes sur le même message —, le troisième retirait le message pour toujours
//! au premier refus passager. La règle est ici, une fois : **un second essai, puis on passe au
//! message suivant en le disant**. L'appelant marque le message traité, donc il n'est pas relu à
//! chaque passe ; une reconstruction, elle, le relira.

use std::io::Read;

use crate::error::{Error, Result};
use crate::model::{BlobHash, MessageId};
use crate::store::blobs::BlobStore;

/// Ce qu'on laisse à un autre programme pour rendre un fichier qu'il tient.
const PAUSE: std::time::Duration = std::time::Duration::from_millis(20);

/// Le contenu d'un message, ou la raison de s'en passer.
#[derive(Debug)]
pub(crate) enum Content {
    /// Les octets demandés.
    Bytes(Vec<u8>),
    /// Aucun fichier sous cette empreinte.
    Missing,
    /// Un fichier est là, et il ne se lit pas : deux essais ont échoué.
    Unreadable,
}

/// Le message entier.
pub(crate) fn message(blobs: &dyn BlobStore, id: MessageId, hash: BlobHash) -> Content {
    twice(id, || blobs.read(hash))
}

/// Le bloc d'en-têtes seul, au plus `limit` octets.
pub(crate) fn headers(
    blobs: &dyn BlobStore,
    id: MessageId,
    hash: BlobHash,
    limit: usize,
) -> Content {
    twice(id, || {
        header_block(blobs.open(hash)?, limit).map_err(|source| Error::Io {
            path: "blob".into(),
            source,
        })
    })
}

fn twice(id: MessageId, mut attempt: impl FnMut() -> Result<Vec<u8>>) -> Content {
    let mut last = None;
    for _ in 0..2 {
        match attempt() {
            Ok(bytes) => return Content::Bytes(bytes),
            Err(Error::BlobNotFound(_)) => {
                tracing::warn!(id = id.0, "blob absent");
                return Content::Missing;
            }
            Err(error) => {
                // Un refus du système peut passer ; des octets abîmés ne guérissent pas.
                if last.is_none() && refused_by_system(&error) {
                    std::thread::sleep(PAUSE);
                }
                last = Some(error);
            }
        }
    }
    // Le genre de l'erreur, sans son chemin.
    let kind = match &last {
        Some(Error::Io { source, .. }) => Some(source.kind()),
        _ => None,
    };
    tracing::warn!(id = id.0, ?kind, "blob illisible après deux essais, sauté");
    Content::Unreadable
}

fn refused_by_system(error: &Error) -> bool {
    matches!(error, Error::Io { source, .. } if source.raw_os_error().is_some())
}

/// Lit un flux jusqu'à la première ligne vide comprise, ou `limit` octets.
pub(crate) fn header_block(reader: impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    const STEP: u64 = 8 * 1024;
    let mut reader = reader.take(limit as u64);
    let mut head = Vec::with_capacity(4096);
    loop {
        // Trois octets de recul : une ligne vide à cheval sur deux morceaux se voit quand même.
        let from = head.len().saturating_sub(3);
        if reader.by_ref().take(STEP).read_to_end(&mut head)? == 0 {
            return Ok(head);
        }
        if let Some(end) = blank_line_end(&head[from..]) {
            head.truncate(from + end);
            return Ok(head);
        }
    }
}

/// Où finit la première ligne vide, `\n\n` ou `\n\r\n`.
fn blank_line_end(bytes: &[u8]) -> Option<usize> {
    bytes.iter().enumerate().find_map(|(at, byte)| {
        let rest = &bytes[at + 1..];
        if *byte != b'\n' {
            None
        } else if rest.starts_with(b"\n") {
            Some(at + 2)
        } else if rest.starts_with(b"\r\n") {
            Some(at + 3)
        } else {
            None
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn held() -> Error {
        Error::Io {
            path: "blob".into(),
            source: std::io::Error::from_raw_os_error(5),
        }
    }

    #[test]
    fn a_read_that_fails_once_is_tried_again_and_a_missing_blob_is_not() {
        let mut calls = 0;
        let content = twice(MessageId(1), || {
            calls += 1;
            if calls == 1 {
                Err(held())
            } else {
                Ok(b"contenu".to_vec())
            }
        });
        assert!(matches!(content, Content::Bytes(bytes) if bytes == b"contenu"));

        let mut calls = 0;
        let content = twice(MessageId(1), || {
            calls += 1;
            Err(held())
        });
        assert!(matches!(content, Content::Unreadable));
        assert_eq!(calls, 2, "ni un seul essai, ni une boucle");

        let mut calls = 0;
        let content = twice(MessageId(1), || {
            calls += 1;
            Err(Error::BlobNotFound(BlobHash::of(b"x")))
        });
        assert!(matches!(content, Content::Missing));
        assert_eq!(calls, 1);
    }

    /// Compte ce qui est réellement lu.
    struct Counting<R>(R, usize);

    impl<R: Read> Read for Counting<R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.0.read(buffer)?;
            self.1 += read;
            Ok(read)
        }
    }

    #[test]
    fn only_the_header_block_is_read() {
        let mut raw = b"To: a@exemple.fr\r\n\r\n".to_vec();
        raw.resize(4 * 1024 * 1024, b'x');
        let mut source = Counting(raw.as_slice(), 0);
        let head = header_block(&mut source, 1024 * 1024).unwrap();
        assert_eq!(head, b"To: a@exemple.fr\r\n\r\n");
        assert!(source.1 <= 16 * 1024, "{} octets lus", source.1);
    }

    #[test]
    fn a_blank_line_is_seen_wherever_the_pieces_are_cut() {
        for ending in ["\n\n", "\r\n\r\n"] {
            for length in 8_180..8_200 {
                let mut raw = vec![b'a'; length];
                raw.extend_from_slice(ending.as_bytes());
                let expected = raw.len();
                raw.extend_from_slice(b"corps\n\nsuite");
                let head = header_block(raw.as_slice(), 1 << 20).unwrap();
                assert_eq!(head.len(), expected, "{ending:?} à {length}");
            }
        }
    }
}
