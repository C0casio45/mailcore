//! Les messages que le serveur annonce et ne rend pas, dossier par dossier.
//!
//! Sans cette liste, chaque relève les redécouvrait : elle relisait tout le dossier depuis le premier
//! d'entre eux, et une série assez longue occupait tout ce qu'elle s'autorise à chercher. Avec elle,
//! une relève commence par ce qui n'a jamais été demandé seul, et les refusés reviennent de loin en
//! loin.
//!
//! Dans un fichier à côté de la base, pour servir aussi à `mail sync`, un processus par relève. **Le
//! perdre ne coûte qu'une relecture** : `EXISTS` ne tombe plus juste, le balayage retrouve les absents.
//! Il est donc lu avec indulgence, et une écriture ratée n'arrête rien. Des numéros, aucun nom.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

use camino::Utf8PathBuf;
use mailcore::{FolderId, Store};

const FILE: &str = "refused.txt";

/// Au plus tard, un message refusé se redemande après un jour.
const LONGEST: i64 = 24 * 3_600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    tries: u32,
    next: i64,
}

/// Les refusés d'un dossier, sous une validité.
#[derive(Debug)]
pub(crate) struct Refused {
    path: Utf8PathBuf,
    folder: i64,
    validity: Option<u32>,
    entries: BTreeMap<u32, Entry>,
    changed: bool,
}

impl Refused {
    /// Ceux d'une autre validité ne désignent plus rien : ils ne sont pas repris.
    pub(crate) fn load(store: &Store, folder: FolderId, validity: Option<u32>) -> Self {
        let path = store.root().join(FILE);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let entries = text
            .lines()
            .filter_map(parse)
            .filter(|it| it.0 == folder.0 && Some(it.1) == validity)
            .map(|(_, _, uid, entry)| (uid, entry))
            .collect();
        Self {
            path,
            folder: folder.0,
            validity,
            entries,
            changed: false,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn contains(&self, uid: u32) -> bool {
        self.entries.contains_key(&uid)
    }

    pub(crate) fn highest(&self) -> Option<u32> {
        self.entries.last_key_value().map(|it| *it.0)
    }

    /// Ceux qu'il est temps de redemander, le plus en retard d'abord.
    pub(crate) fn due(&self, now: i64) -> Vec<u32> {
        // Une échéance plus loin qu'un jour vient d'une horloge qui a reculé.
        let late = |it: &Entry| it.next <= now || it.next > now.saturating_add(LONGEST);
        let mut due: Vec<(i64, u32)> = self
            .entries
            .iter()
            .filter(|(_, it)| late(it))
            .map(|(uid, it)| (it.next, *uid))
            .collect();
        due.sort_unstable();
        due.into_iter().map(|it| it.1).collect()
    }

    /// Demandé seul, et pas rendu. Une fois de plus dès la relève suivante — une panne passagère ne
    /// doit pas retarder un message —, puis après une heure, deux, quatre, jusqu'à un jour.
    pub(crate) fn refuse(&mut self, uid: u32, now: i64) {
        let tries = self
            .entries
            .get(&uid)
            .map_or(1, |it| it.tries.saturating_add(1));
        let wait = match tries {
            1 => 0,
            _ => (3_600_i64 << (tries - 2).min(5)).min(LONGEST),
        };
        self.put(uid, tries, now.saturating_add(wait));
    }

    /// Au-dessus du plafond : le redemander tout de suite ne changerait rien.
    pub(crate) fn too_big(&mut self, uid: u32, now: i64) {
        self.put(uid, 1, now.saturating_add(LONGEST));
    }

    fn put(&mut self, uid: u32, tries: u32, next: i64) {
        self.entries.insert(uid, Entry { tries, next });
        self.changed = true;
    }

    /// Ne garde que ceux-là : les autres sont arrivés, ou le serveur ne les a plus.
    pub(crate) fn retain(&mut self, keep: impl Fn(u32) -> bool) {
        let before = self.entries.len();
        self.entries.retain(|uid, _| keep(*uid));
        self.changed |= self.entries.len() != before;
    }

    /// Écrit ce qui a changé. Sans validité, aucun numéro ne tient d'une relève à l'autre.
    pub(crate) fn save(&mut self) {
        static ONE_WRITER: Mutex<()> = Mutex::new(());
        let Some(validity) = self.validity else {
            return;
        };
        if !std::mem::take(&mut self.changed) {
            return;
        }
        let _guard = ONE_WRITER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut text = String::new();
        for line in std::fs::read_to_string(&self.path)
            .unwrap_or_default()
            .lines()
        {
            if parse(line).is_some_and(|it| it.0 != self.folder) {
                text.push_str(line);
                text.push('\n');
            }
        }
        for (uid, Entry { tries, next }) in &self.entries {
            // Écrire dans une chaîne ne peut pas échouer.
            let _ = writeln!(text, "{} {validity} {uid} {tries} {next}", self.folder);
        }
        let written = if text.is_empty() {
            match std::fs::remove_file(&self.path) {
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
                it => it,
            }
        } else {
            let new = self
                .path
                .with_extension(format!("{}.tmp", std::process::id()));
            std::fs::write(&new, text).and_then(|()| std::fs::rename(&new, &self.path))
        };
        if let Err(source) = written {
            tracing::warn!(folder = self.folder, erreur = ?source.kind(), "messages refusés non retenus");
        }
    }
}

/// `dossier validité uid essais échéance`.
fn parse(line: &str) -> Option<(i64, u32, u32, Entry)> {
    let mut words = line.split(' ');
    let folder = words.next()?.parse().ok()?;
    let validity = words.next()?.parse().ok()?;
    let uid = words.next()?.parse().ok()?;
    let tries = words.next()?.parse().ok()?;
    let next = words.next()?.parse().ok()?;
    words
        .next()
        .is_none()
        .then_some((folder, validity, uid, Entry { tries, next }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        (dir, store)
    }

    #[test]
    fn a_refused_message_is_asked_less_and_less_but_never_forgotten() {
        let (_dir, store) = store();
        let mut it = Refused::load(&store, FolderId(1), Some(7));
        let mut now = 1_000;
        let mut waits = Vec::new();
        for _ in 0..9 {
            it.refuse(5, now);
            let next = it.entries[&5].next;
            assert!(next == now || it.due(next - 1).is_empty());
            assert_eq!(it.due(next), [5]);
            waits.push((next - now) / 3_600);
            now = next;
        }
        assert_eq!(waits, [0, 1, 2, 4, 8, 16, 24, 24, 24]);
        // Une horloge qui recule ne le retient pas des mois.
        assert_eq!(it.due(now - 40 * 86_400), [5]);
    }

    #[test]
    fn the_list_is_kept_by_folder_and_by_validity() {
        let (_dir, store) = store();
        for folder in [1, 2] {
            let mut it = Refused::load(&store, FolderId(folder), Some(7));
            it.refuse(5, 10);
            it.too_big(9, 10);
            it.save();
        }
        let read = |folder, validity| Refused::load(&store, FolderId(folder), validity);
        assert_eq!((read(1, Some(7)).len(), read(2, Some(7)).len()), (2, 2));
        assert_eq!(read(1, Some(7)).due(10), [5]);
        assert_eq!(read(1, Some(8)).len() + read(1, None).len(), 0);
        let mut one = read(1, Some(7));
        one.retain(|_| false);
        one.save();
        assert_eq!((read(1, Some(7)).len(), read(2, Some(7)).len()), (0, 2));

        // Un fichier abîmé ne fait perdre que lui-même.
        std::fs::write(
            store.root().join(FILE),
            "n'importe quoi\n2 7 5 1\n2 7 6 1 0\n",
        )
        .unwrap();
        assert_eq!(read(2, Some(7)).due(0), [6]);
    }
}
