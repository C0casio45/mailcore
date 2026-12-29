//! Le journal d'un enfant, recopié dans celui de son parent, **borné**.
//!
//! Un enfant lit du courrier : ce qu'il écrit sur sa sortie d'erreur finit dans un journal, sur
//! disque chez la coquille (`docs/PRIVACY.md` §8). Une ligne sans fin ou un enfant bavard ne doit ni
//! le remplir, ni en chasser le reste.

use std::io::{BufReader, Read};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Au-delà, une ligne est coupée.
const LINE: usize = 2 * 1024;

/// Au-delà, les lignes de la minute sont comptées et non recopiées.
pub(crate) const PER_MINUTE: u32 = 200;

/// Ce qu'une sorte d'enfant a encore le droit d'écrire dans la minute — **partagé entre les enfants
/// qui se suivent** : un rattrapage en lance un toutes les quelques secondes, et un plafond par enfant
/// n'en serait pas un.
#[derive(Debug)]
pub(crate) struct Budget {
    /// Le début de la minute. Absent tant que rien n'a été écrit.
    window: Option<Instant>,
    pub(crate) said: u32,
    pub(crate) dropped: u32,
}

impl Budget {
    pub(crate) const fn new() -> Self {
        Self {
            window: None,
            said: 0,
            dropped: 0,
        }
    }

    /// Prend une ligne sur la minute. Faux si elle ne doit pas être recopiée.
    fn take(&mut self, who: &str) -> bool {
        if self
            .window
            .is_none_or(|it| it.elapsed() >= Duration::from_secs(60))
        {
            if self.dropped > 0 {
                tracing::info!(lignes = self.dropped, "{who} : lignes non recopiées");
            }
            *self = Self {
                window: Some(Instant::now()),
                ..Self::new()
            };
        }
        if self.said >= PER_MINUTE {
            self.dropped += 1;
            return false;
        }
        self.said += 1;
        true
    }
}

/// Recopie `stderr` jusqu'à sa fin, en `info`. `watch` voit chaque ligne, recopiée ou non.
///
/// Des octets qui ne sont pas de l'UTF-8 n'arrêtent pas la lecture : un tuyau que personne ne vide
/// bloquerait l'enfant.
pub(crate) fn copy(
    stderr: impl Read,
    budget: &Mutex<Budget>,
    who: &str,
    mut watch: impl FnMut(&[u8]),
) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while crate::attachments::bounded_line(&mut reader, LINE, &mut line).is_some() {
        watch(&line);
        if budget.lock().is_ok_and(|mut it| it.take(who)) {
            let text = String::from_utf8_lossy(&line);
            tracing::info!(enfant = %text.trim_end(), "{who}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;

    #[derive(Clone, Default)]
    struct Journal(Arc<Mutex<Vec<u8>>>);

    impl Write for Journal {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Une ligne d'un mébioctet, des octets qui ne sont pas du texte, puis mille lignes.
    #[test]
    fn a_chattering_child_cannot_fill_the_journal() {
        let mut said = vec![b'x'; 1024 * 1024];
        said.extend_from_slice(b"\n\xff\xfe\n");
        for n in 0..1_000 {
            writeln!(said, "ligne {n}").unwrap();
        }
        let journal = Journal::default();
        let budget = Mutex::new(Budget::new());
        let mut seen = 0;
        {
            let writer = journal.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            copy(said.as_slice(), &budget, "enfant d'essai", |_| seen += 1);
        }
        let journal = String::from_utf8(journal.0.lock().unwrap().clone()).unwrap();
        assert_eq!(seen, 1_002, "l'enfant n'est pas vidé jusqu'au bout");
        assert_eq!(journal.lines().count(), PER_MINUTE as usize);
        assert!(journal.lines().all(|it| it.len() < LINE + 200));
        assert!(journal.contains("ligne 100"), "{journal}");
        assert_eq!(budget.into_inner().unwrap().dropped, 1_002 - PER_MINUTE);
    }
}
