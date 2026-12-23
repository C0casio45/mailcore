//! Où vivent les index plein texte d'un store, et lequel répond.
//!
//! ## Deux répertoires, pour qu'un programme d'avant retrouve le sien
//!
//! `search/` est l'index des programmes d'avant la recherche tolérante. Un tel programme sait lire un
//! index d'aujourd'hui et ne sait pas y écrire : le remplacer sur place rendait le retour en arrière
//! impossible sans tout effacer. L'index d'aujourd'hui a donc son répertoire, `search-2/`, et
//! l'ancien, s'il existe, **continue de recevoir le courrier** — le drapeau `indexed` du store veut
//! dire « dans tous les index en service », et reste vrai pour les deux programmes.
//!
//! L'ancien n'est jamais créé ici, ni effacé : l'enlever est le geste de qui ne reviendra plus en
//! arrière (`docs/design-recherche-mots.md`, § 5).
//!
//! ## Un index en construction porte un témoin
//!
//! [`MARK`] est posé avant le premier fichier et retiré quand l'index est complet. Tant qu'il est là,
//! l'ancien répond.

use camino::{Utf8Path, Utf8PathBuf};

use tantivy::Index;

use crate::error::Result;
use crate::index::schema::Fields;
use crate::index::writer::{open_or_create_in, unreadable};
use crate::store::Store;

/// Le témoin d'un index incomplet, dans son répertoire. tantivy ne ramasse que ce qu'il a inscrit à
/// son registre : il ne l'effacera pas.
const MARK: &str = "en-construction";

/// L'état des deux répertoires, lu d'un coup.
#[derive(Debug, Clone)]
pub(super) struct Place {
    /// L'index d'avant, s'il existe.
    pub(super) former: Option<Utf8PathBuf>,
    /// Le répertoire de l'index d'aujourd'hui, qu'il existe ou non.
    pub(super) current: Utf8PathBuf,
    /// L'index d'aujourd'hui est commencé et pas fini.
    pub(super) building: bool,
    begun: bool,
}

fn has_index(dir: &Utf8Path) -> bool {
    dir.join("meta.json").exists()
}

impl Place {
    pub(super) fn of(store: &Store) -> Self {
        let former = store.former_search_dir();
        let current = store.search_dir();
        Self {
            former: has_index(&former).then_some(former),
            building: current.join(MARK).exists(),
            begun: has_index(&current),
            current,
        }
    }

    /// Vrai si l'index d'aujourd'hui est en service : complet, ou à créer dans un store qui n'en a
    /// aucun autre.
    pub(super) const fn ready(&self) -> bool {
        !self.building && (self.begun || self.former.is_none())
    }

    /// Le répertoire de l'index qui répond.
    pub(super) fn answering(self) -> Utf8PathBuf {
        match self.former {
            Some(former) if self.building || !self.begun => former,
            _ => self.current,
        }
    }
}

/// Le droit de construire, vider ou mettre en service l'index d'aujourd'hui, pour **un seul** à la
/// fois, tous processus confondus : deux programmes ouverts sur un même store, ou `mail index` lancé
/// pendant la passe.
///
/// Rien n'efface ni ne marque `search-2/` sans lui. Le verrou est à côté du répertoire, parce que le
/// répertoire s'efface ; le système le rend à la mort du processus.
pub(super) struct Building {
    pub(super) place: Place,
    _file: std::fs::File,
}

impl Building {
    /// Prend le verrou, ou rend `None` s'il est tenu : à refaire plus tard.
    pub(super) fn take(store: &Store) -> Result<Option<Self>> {
        let path = store.root().join("search-2.lock");
        store.refuse_if_reader(&path)?;
        let io = |source| crate::Error::Io {
            path: path.clone(),
            source,
        };
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(io)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self {
                // Relu sous le verrou.
                place: Place::of(store),
                _file: file,
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(source)) => Err(io(source)),
        }
    }

    /// Ouvre l'index d'aujourd'hui, en service ou non.
    ///
    /// Illisible, ou d'une autre forme que la nôtre, il repart de rien : c'est le cas d'un index en
    /// construction, qui ne répond à personne, et d'une **reconstruction**, qui l'efface de toute
    /// façon. [`super::open_or_create`] refuse, elle, d'écraser un index qu'elle n'a pas su ouvrir —
    /// elle sert des chemins de lecture —, et « Reconstruire l'index », que la coquille propose quand
    /// la recherche manque, échouait précisément là où il devait servir. Une erreur
    /// d'entrée-sortie, elle, n'efface rien : un fichier tenu ou un disque plein passent, et l'index
    /// était peut-être sain.
    pub(super) fn open(&self) -> Result<(Index, Fields)> {
        let ready = self.place.ready();
        if !ready {
            self.mark()?;
        }
        match open_or_create_in(&self.place.current) {
            Ok((index, fields)) if fields.is_current() => Ok((index, fields)),
            Err(error) if !unreadable(&error) => Err(error),
            _ => {
                tracing::warn!("index illisible : il repart de rien");
                wipe(&self.place.current)?;
                // Un index vide ne passe jamais pour complet quand un ancien peut répondre.
                if !ready || self.place.former.is_some() {
                    self.mark()?;
                }
                open_or_create_in(&self.place.current)
            }
        }
    }

    /// Pose le témoin, et le répertoire avec : l'ancien index répond.
    pub(super) fn mark(&self) -> Result<()> {
        let path = self.place.current.join(MARK);
        std::fs::create_dir_all(&self.place.current)
            .and_then(|()| std::fs::write(&path, []))
            .map_err(|source| crate::Error::Io { path, source })
    }

    /// Retire le témoin : l'index d'aujourd'hui répond, et reçoit le courrier.
    pub(super) fn unmark(&self) -> Result<()> {
        let path = self.place.current.join(MARK);
        match std::fs::remove_file(&path) {
            Err(source) if source.kind() != std::io::ErrorKind::NotFound => {
                Err(crate::Error::Io { path, source })
            }
            _ => Ok(()),
        }
    }
}

/// Efface un répertoire d'index, s'il existe.
pub(super) fn wipe(dir: &Utf8Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(source) if source.kind() != std::io::ErrorKind::NotFound => Err(crate::Error::Io {
            path: dir.to_owned(),
            source,
        }),
        _ => Ok(()),
    }
}

/// Le répertoire de l'index qui répond aux recherches. Se relit : il change quand l'index
/// d'aujourd'hui est fini.
#[must_use]
pub fn answering_dir(store: &Store) -> Utf8PathBuf {
    Place::of(store).answering()
}

/// Vrai si l'index d'aujourd'hui n'est pas encore en service : un ancien répond, ou rien. Ne lit que
/// deux noms de fichiers.
#[must_use]
pub fn pending(store: &Store) -> bool {
    !Place::of(store).ready()
}
