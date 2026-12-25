//! Les messages que le serveur annonce et ne rend pas, dossier par dossier.
//!
//! Sans cette liste, chaque relève les redécouvrait : elle relisait tout le dossier depuis le premier
//! d'entre eux, et une série assez longue occupait tout ce qu'elle s'autorise à chercher. Avec elle,
//! une relève commence par ce qui n'a jamais été demandé seul, et les refusés reviennent de loin en
//! loin.
//!
//! ## La base ne compte jamais sur ce fichier
//!
//! Il est à côté d'elle, pour servir aussi à `mail sync`, un processus par relève. Il peut donc se perdre,
//! ne pas s'écrire, dater d'une autre sauvegarde, ou perdre des lignes entre deux processus. `folders.uidnext`
//! s'arrête pour cela au premier message manquant, refusé ou pas encore demandé : tout ce qui est en
//! dessous est acquis, **sans rien lire d'autre**. Le compte d'`EXISTS` n'y suffirait pas : un manquant
//! oublié et une suppression ailleurs le font tomber juste.
//!
//! Le fichier dit seulement jusqu'où aller plus vite : « avec **ces copies-là**, tout ce que le serveur a
//! sous tel numéro est là, ou dans la liste ». Une empreinte désigne les copies et la liste. Si la base en a
//! d'autres, ou si une ligne est abîmée, la phrase ne vaut plus, et le dossier est relu une fois depuis son
//! premier manquant. Les lignes de messages, elles, restent bonnes : au pire, l'une retarde une question
//! d'un jour.
//!
//! L'ordre entre ce fichier et la base est donc libre, et une écriture ratée n'arrête rien. Des
//! numéros, aucun nom.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

use camino::Utf8PathBuf;
use mailcore::{FolderId, Store};

use crate::error::Result;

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
    /// Tout ce que le serveur a sous ce numéro est dans la base ou dans la liste. `None` : on ne sait pas.
    reached: Option<u32>,
}

impl Refused {
    /// Ceux d'une autre validité ne désignent plus rien : ils ne sont pas repris.
    ///
    /// # Errors
    ///
    /// Une lecture du store. Le fichier, lui, n'est jamais une erreur.
    pub(crate) fn load(store: &Store, folder: FolderId, validity: Option<u32>) -> Result<Self> {
        let path = store.root().join(FILE);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let mut entries = BTreeMap::new();
        let mut said = None;
        for (_, at, line) in text.lines().filter_map(parse).filter(|it| it.0 == folder.0) {
            match line {
                _ if Some(at) != validity => {}
                Line::Entry(uid, entry) => {
                    entries.insert(uid, entry);
                }
                Line::Reached(reached, seal) => said = Some((reached, seal)),
            }
        }
        let reached = match said {
            Some((reached, seal)) if seal == fingerprint(store, folder, &entries)? => Some(reached),
            _ => None,
        };
        Ok(Self {
            path,
            folder: folder.0,
            validity,
            entries,
            reached,
        })
    }

    /// Le témoin d'où repartir : celui de la base, ou plus loin si la liste dit ce qui manque avant.
    /// Un dossier jamais fini n'en a pas, quoi que dise le fichier.
    pub(crate) fn resume(&self, uidnext: Option<u32>) -> Option<u32> {
        uidnext.map(|it| it.max(self.reached.unwrap_or(0)))
    }

    /// Un passage est allé au bout : tout ce qui est sous `uidnext` a été demandé.
    pub(crate) fn settle(&mut self, uidnext: Option<u32>) {
        self.reached = uidnext;
    }

    pub(crate) fn lowest(&self) -> Option<u32> {
        self.entries.first_key_value().map(|it| *it.0)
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

    /// Demandé seul, et pas rendu, par un serveur qui en rend d'autres. Une fois de plus dès la relève
    /// suivante, puis après une heure, deux, quatre, jusqu'à un jour.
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
    }

    /// Pas rendu, mais rien ne l'est : c'est le serveur, pas lui. Il reste dû, après les autres.
    pub(crate) fn postpone(&mut self, uid: u32, now: i64) {
        if let Some(it) = self.entries.get_mut(&uid) {
            it.next = now;
        }
    }

    /// Ne garde que ceux-là : les autres sont arrivés, ou le serveur ne les a plus.
    pub(crate) fn retain(&mut self, keep: impl Fn(u32) -> bool) {
        self.entries.retain(|uid, _| keep(*uid));
    }

    /// Écrit la liste si elle a changé. Sans validité, aucun numéro ne tient d'une relève à l'autre.
    ///
    /// # Errors
    ///
    /// Une lecture du store. Une écriture ratée se journalise.
    pub(crate) fn save(&self, store: &Store) -> Result<()> {
        static ONE_WRITER: Mutex<()> = Mutex::new(());
        let Some(validity) = self.validity else {
            return Ok(());
        };
        let _guard = ONE_WRITER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = std::fs::read_to_string(&self.path).unwrap_or_default();
        let mut text = String::new();
        for line in old.lines() {
            if parse(line).is_some_and(|it| it.0 != self.folder) {
                text.push_str(line);
                text.push('\n');
            }
        }
        // Rien ne manque : le témoin de la base dit tout, et le fichier n'a rien à ajouter.
        if let Some(reached) = self.reached.filter(|_| !self.entries.is_empty()) {
            let seal = fingerprint(store, FolderId(self.folder), &self.entries)?;
            // Écrire dans une chaîne ne peut pas échouer.
            let _ = writeln!(text, "{} {validity} {reached} {seal:016x}", self.folder);
        }
        for (uid, Entry { tries, next }) in &self.entries {
            let _ = writeln!(text, "{} {validity} {uid} {tries} {next}", self.folder);
        }
        if text == old {
            return Ok(());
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
        Ok(())
    }
}

/// Quelles copies la base a dans ce dossier, et quels messages la liste dit manquants. Un seul de plus,
/// de moins ou d'autre la change.
fn fingerprint(store: &Store, folder: FolderId, entries: &BTreeMap<u32, Entry>) -> Result<u64> {
    let copies = store.known_uids(folder)?;
    // FNV-1a : stable d'une version à l'autre, et personne n'a intérêt à la tromper. Aucun numéro ne vaut
    // zéro : il sépare les deux suites.
    let all = copies.into_iter().chain([0]).chain(entries.keys().copied());
    Ok(all.fold(0xcbf2_9ce4_8422_2325, |hash, uid| {
        (hash ^ u64::from(uid)).wrapping_mul(0x0100_0000_01b3)
    }))
}

enum Line {
    /// Jusqu'où tout a été demandé, et l'empreinte de ce pour quoi c'est vrai.
    Reached(u32, u64),
    Entry(u32, Entry),
}

/// `dossier validité témoin empreinte`, ou `dossier validité uid essais échéance`.
fn parse(line: &str) -> Option<(i64, u32, Line)> {
    let mut words = line.split(' ');
    let folder = words.next()?.parse().ok()?;
    let validity = words.next()?.parse().ok()?;
    let uid = words.next()?.parse().ok()?;
    let fourth = words.next()?;
    let line = match (words.next(), words.next()) {
        (None, _) => Line::Reached(uid, u64::from_str_radix(fourth, 16).ok()?),
        (Some(next), None) => Line::Entry(
            uid,
            Entry {
                tries: fourth.parse().ok()?,
                next: next.parse().ok()?,
            },
        ),
        _ => return None,
    };
    Some((folder, validity, line))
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
        let mut it = Refused::load(&store, FolderId(1), Some(7)).unwrap();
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
            let mut it = Refused::load(&store, FolderId(folder), Some(7)).unwrap();
            it.refuse(5, 10);
            it.too_big(9, 10);
            it.settle(Some(12));
            it.save(&store).unwrap();
        }
        let read = |folder, validity| Refused::load(&store, FolderId(folder), validity).unwrap();
        assert_eq!(read(1, Some(7)).resume(Some(5)), Some(12));
        assert_eq!(read(1, Some(8)).resume(Some(5)), Some(5));
        assert_eq!(read(1, Some(7)).resume(None), None);
        // Une ligne perdue : ce qui reste de la liste ne dit plus jusqu'où tout a été demandé.
        let path = store.root().join(FILE);
        let whole = std::fs::read_to_string(&path).unwrap();
        let cut: String = whole
            .split_inclusive('\n')
            .filter(|it| !it.starts_with("1 7 9 "))
            .collect();
        assert_ne!(cut, whole);
        std::fs::write(&path, cut).unwrap();
        assert_eq!(read(1, Some(7)).resume(Some(5)), Some(5));
        assert_eq!(read(2, Some(7)).resume(Some(5)), Some(12));
        std::fs::write(&path, whole).unwrap();
        assert_eq!((read(1, Some(7)).len(), read(2, Some(7)).len()), (2, 2));
        assert_eq!(read(1, Some(7)).due(10), [5]);
        assert_eq!(read(1, Some(8)).len() + read(1, None).len(), 0);
        let mut one = read(1, Some(7));
        one.retain(|_| false);
        one.save(&store).unwrap();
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
