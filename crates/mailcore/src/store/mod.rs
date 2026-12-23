//! Le store : blobs adressés par contenu + index de métadonnées SQLite.
//!
//! ```text
//! <root>/
//! ├── blobs/<aa>/<bb>/<hash>   message RFC 5322 brut, compressé zstd
//! ├── index.sqlite             métadonnées, références, fils, comptes
//! ├── search/                  index tantivy
//! ├── outbox.lock              verrou de remise — voir `outbox::DeliveryLock`
//! ├── outbox.sending           la ligne que le détenteur du verrou remet — voir
//! │                            `Store::in_flight`
//! ├── moves.lock               verrou de poussée des déplacements — voir `moves::MovesLock`
//! └── tmp/                    temporaires d'écriture, même volume que blobs/
//! ```
//!
//! ## La frontière
//!
//! Rien hors de ce module ne sait qu'il y a du SQLite dessous. [`Store::connection`] est
//! `pub(crate)`, pas `pub` : `query.rs` rend des types de [`crate::model`], jamais un
//! `rusqlite::Row`. C'est ce qui rend le choix du moteur révisable — si une mesure condamne
//! SQLite, on remplace ce module et pas le projet.

pub mod blobs;
pub mod db;
pub mod drafts;
pub mod filing;
pub mod filters;
pub mod flags;
pub mod migrations;
pub mod moves;
pub mod outbox;
pub mod pdfs;
pub mod read;
pub mod recall;
pub mod threads;
pub mod write;

use camino::{Utf8Path, Utf8PathBuf};

use crate::error::{Error, Result};
use blobs::{BlobStore, FsBlobStore};

/// Le store ouvert : blobs et index de métadonnées.
#[derive(Debug)]
pub struct Store {
    root: Utf8PathBuf,
    blobs: FsBlobStore,
    conn: rusqlite::Connection,
    /// Vrai pour un store ouvert par [`Store::open_reader`] : voir [`Store::is_reader`].
    reader: bool,
    /// Le verrou de présence, **partagé** tant que ce store est ouvert en écriture. `None` pour un
    /// lecteur, et sur un système de fichiers sans verrous : voir [`Store::alone`].
    presence: Option<std::fs::File>,
}

/// Le fichier du verrou de présence, à la racine du store.
const PRESENCE_LOCK: &str = "store.lock";

/// Le store tenu **seul**. Rendu, il redevient partagé.
#[derive(Debug)]
pub(crate) struct Alone<'a> {
    presence: &'a std::fs::File,
}

impl Drop for Alone<'_> {
    fn drop(&mut self) {
        if let Err(source) = self.presence.unlock() {
            tracing::warn!(%source, "verrou exclusif du store non rendu");
        }
        share(self.presence);
    }
}

/// Reprend le verrou de présence en partagé, une fois l'autre rendu. Un échec se journalise : le store reste utilisable,
/// il n'est seulement plus annoncé.
fn share(presence: &std::fs::File) {
    if let Err(source) = presence.lock_shared() {
        tracing::warn!(%source, "verrou de présence du store non repris");
    }
}

impl Store {
    /// Annonce ce store comme ouvert : un verrou partagé, que tous les écrivains prennent
    /// ensemble. N'attend que la fin d'une purge ([`Store::alone`]).
    ///
    /// Un système de fichiers sans verrous n'empêche pas d'ouvrir son courrier : c'est la purge
    /// qui y sera refusée.
    fn announce(root: &Utf8Path) -> Option<std::fs::File> {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join(PRESENCE_LOCK).as_std_path())
            .and_then(|file| {
                if file.try_lock_shared().is_err() {
                    tracing::info!("ouverture en attente : une purge tient le store seule");
                    file.lock_shared()?;
                }
                Ok(file)
            })
            .inspect_err(|source| tracing::warn!(%source, "store ouvert sans verrou de présence"))
            .ok()
    }

    /// Tient le store seul, ou refuse : pour ce qui efface des contenus.
    ///
    /// Un blob s'écrit **avant** la ligne qui le désigne, donc aucune lecture de la base ne dit
    /// qu'il est orphelin tant qu'un autre écrivain vit.
    ///
    /// # Errors
    ///
    /// [`Error::StoreInUse`] si un autre écrivain a le store ouvert, dans ce processus ou un
    /// autre, ou si rien ne permet de le savoir ; [`Error::ReadOnly`] pour un lecteur.
    pub(crate) fn alone(&self) -> Result<Alone<'_>> {
        self.refuse_if_reader(&self.root)?;
        let in_use = || Error::StoreInUse {
            root: self.root.clone(),
        };
        let presence = self.presence.as_ref().ok_or_else(in_use)?;
        // Un verrou partagé ne se convertit pas sur tous les systèmes : il se rend, puis se
        // reprend. **Refusé, le partage se reprend sans rendre une seconde fois** : Windows refuse
        // de rendre un verrou qu'on n'a pas, et le store restait alors ouvert sans être annoncé.
        presence.unlock().map_err(|_| in_use())?;
        if presence.try_lock().is_err() {
            share(presence);
            return Err(in_use());
        }
        Ok(Alone { presence })
    }

    /// Ouvre — et crée si besoin — un store sous `root`.
    ///
    /// Migre le schéma au passage. Appelable sur un store neuf comme sur un store existant.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] si l'arborescence ne peut pas être créée, [`Error::Sqlite`] ou
    /// [`Error::UnsupportedSchema`] si l'index n'est pas exploitable.
    pub fn open(root: impl AsRef<Utf8Path>) -> Result<Self> {
        let root = root.as_ref().to_owned();
        std::fs::create_dir_all(&root).map_err(|e| Error::Io {
            path: root.clone(),
            source: e,
        })?;

        // Avant la base : une purge en cours finit d'abord.
        let presence = Self::announce(&root);
        let blobs = FsBlobStore::open(&root)?;
        let conn = db::open(&root.join("index.sqlite"))?;

        tracing::debug!(root = %root, "store ouvert");
        Ok(Self {
            root,
            blobs,
            conn,
            reader: false,
            presence,
        })
    }

    /// Ouvre un store **existant** en lecture : rien n'est créé, migré ni écrit.
    ///
    /// ## Pourquoi un second chemin d'ouverture
    ///
    /// [`Self::open`] est celui d'un écrivain : il crée l'arborescence et migre le schéma, ce qui
    /// est irréversible. Le serveur MCP qu'un client lance en stdio passait par là, et par tout ce
    /// que le démon monte autour : le 2026-10-30, il a migré le corpus de mesure et lancé sur lui
    /// la moisson et les passes de fond. Pointé sur le store du quotidien, il aurait été un second
    /// écrivain complet à côté de la coquille. La règle « un lecteur n'écrit pas » est donc tenue
    /// **ici, au point d'ouverture**, et pas par la vigilance de chaque appelant :
    ///
    /// - pas de `create_dir_all` — ni de la racine, ni de `blobs/`, ni de `tmp/` ;
    /// - SQLite ouvert en lecture, sans création, sans migration — voir [`db::open_reader`] ;
    /// - les blobs et les fichiers de verrou refusent d'écrire ([`crate::Error::ReadOnly`]).
    ///
    /// Ce qui peut bouger sur le disque est ce que SQLite écrit pour coordonner un lecteur WAL —
    /// `index.sqlite-shm`, et `-wal` vide s'il manquait. [`db::open_reader`] le détaille.
    ///
    /// # Errors
    ///
    /// [`crate::Error::NoStore`] si `index.sqlite` est absent, [`crate::Error::SchemaBehind`] si
    /// le store attend une migration, et ce que rend [`db::open_reader`].
    pub fn open_reader(root: impl AsRef<Utf8Path>) -> Result<Self> {
        let root = root.as_ref().to_owned();
        let index = root.join("index.sqlite");
        match std::fs::metadata(&index) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(Error::NoStore { root }),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NoStore { root });
            }
            Err(source) => {
                return Err(Error::Io {
                    path: index,
                    source,
                });
            }
        }

        let blobs = FsBlobStore::open_reader(&root);
        let conn = db::open_reader(&index)?;

        tracing::debug!(root = %root, "store ouvert en lecture");
        Ok(Self {
            root,
            blobs,
            conn,
            reader: true,
            presence: None,
        })
    }

    /// Vrai si le store a été ouvert par [`Self::open_reader`].
    ///
    /// Ce qui écrit à côté de SQLite le demande avant de toucher au disque — voir
    /// [`Self::refuse_if_reader`] —, et `Mailbox` s'en sert pour ouvrir l'index plein texte sans
    /// jamais le créer.
    #[must_use]
    pub const fn is_reader(&self) -> bool {
        self.reader
    }

    /// [`crate::Error::ReadOnly`] pour `path` si le store a été ouvert en lecture.
    ///
    /// À appeler **avant** de créer un fichier sous la racine. SQLite n'en a pas besoin : sa
    /// connexion de lecteur refuse elle-même.
    pub(crate) fn refuse_if_reader(&self, path: &Utf8Path) -> Result<()> {
        if self.reader {
            return Err(Error::ReadOnly {
                path: path.to_owned(),
            });
        }
        Ok(())
    }

    /// La racine du store.
    #[must_use]
    pub fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// Le répertoire de l'index plein texte d'aujourd'hui. Celui qui **répond** peut être l'ancien :
    /// voir [`crate::index::answering_dir`].
    #[must_use]
    pub fn search_dir(&self) -> Utf8PathBuf {
        self.root.join("search-2")
    }

    /// Le répertoire de l'index des programmes d'avant la recherche tolérante, qui peut manquer.
    #[must_use]
    pub fn former_search_dir(&self) -> Utf8PathBuf {
        self.root.join("search")
    }

    /// Le fichier du magasin de vecteurs.
    ///
    /// Un fichier et non un répertoire : le format est plat et en ajout seul, voir
    /// [`crate::vectors`]. Il vit à côté de l'index tantivy parce qu'il a la même nature — un
    /// dérivé reconstructible depuis les blobs, dont la perte coûte une passe et jamais une
    /// donnée.
    #[must_use]
    pub fn vectors_path(&self) -> Utf8PathBuf {
        Self::vectors_path_in(&self.root)
    }

    /// [`Self::vectors_path`] sans ouvrir le store : pour qui veut un `stat` et rien de plus.
    #[must_use]
    pub fn vectors_path_in(root: &Utf8Path) -> Utf8PathBuf {
        root.join("vectors.bin")
    }

    /// L'accès aux blobs, derrière le trait — les appelants n'ont pas à savoir que c'est le
    /// système de fichiers.
    #[must_use]
    pub fn blobs(&self) -> &dyn BlobStore {
        &self.blobs
    }

    /// Le même magasin, à garder **sans tenir le store** : écrire un blob peut prendre des minutes
    /// sur un disque saturé, et la boîte ne se verrouille pas pour ça. Le store reste ouvert
    /// pendant ce temps — c'est sa présence qui empêche une purge ([`Store::alone`]).
    #[must_use]
    pub fn blobs_apart(&self) -> FsBlobStore {
        self.blobs.clone()
    }

    /// Le magasin de contenus, à garder sans tenir le store.
    pub(crate) fn blob_store(&self) -> FsBlobStore {
        self.blobs.clone()
    }

    /// La connexion à l'index.
    ///
    /// `pub(crate)` et pas `pub` : c'est la frontière décrite en tête de module. Aucun crate
    /// extérieur ne doit pouvoir écrire du SQL contre ce store.
    pub(crate) fn connection(&self) -> &rusqlite::Connection {
        &self.conn
    }
}

/// Le répertoire de données par défaut de mailcore.
///
/// # Errors
///
/// [`Error::Io`] si la plateforme ne sait pas dire où vivent les données utilisateur, ou si
/// le chemin n'est pas de l'UTF-8.
pub fn default_root() -> Result<Utf8PathBuf> {
    let dirs = directories::ProjectDirs::from("", "", "mailcore").ok_or_else(|| Error::Io {
        path: Utf8PathBuf::from("<répertoire de données>"),
        source: std::io::Error::other("répertoire de données introuvable sur cette plateforme"),
    })?;

    Utf8PathBuf::from_path_buf(dirs.data_dir().to_path_buf()).map_err(|p| Error::Io {
        path: Utf8PathBuf::from(p.to_string_lossy().into_owned()),
        source: std::io::Error::other("chemin de données non UTF-8"),
    })
}

/// Un relevé de fichiers : chemin relatif, et contenu — `None` pour un répertoire.
#[cfg(test)]
pub(crate) type Tree = std::collections::BTreeMap<String, Option<Vec<u8>>>;

/// Tout ce qu'il y a sous `root`, octet pour octet : un répertoire vaut `None`, un fichier son
/// contenu. Pour les tests qui vérifient qu'un lecteur n'a rien écrit — sur des stores de quelques
/// fichiers.
///
/// Les deux fichiers que SQLite écrit pour coordonner un lecteur WAL, `index.sqlite-wal` et
/// `index.sqlite-shm`, sont rendus à part : chaque test dit ce qu'il en attend, au lieu de les
/// ignorer en silence.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) fn snapshot(root: &Utf8Path) -> (Tree, [Option<Vec<u8>>; 2]) {
    fn walk(root: &Utf8Path, dir: &Utf8Path, out: &mut Tree) {
        for entry in dir.read_dir_utf8().unwrap() {
            let path = entry.unwrap().into_path();
            let name = path.strip_prefix(root).unwrap().as_str().replace('\\', "/");
            if path.is_dir() {
                out.insert(name, None);
                walk(root, &path, out);
            } else {
                out.insert(name, Some(std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut tree = std::collections::BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut tree);
    }
    let wal = tree.remove("index.sqlite-wal").flatten();
    let shm = tree.remove("index.sqlite-shm").flatten();
    (tree, [wal, shm])
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        (dir, store)
    }

    #[test]
    fn lays_out_the_expected_tree() {
        let (_dir, s) = temp_store();
        assert!(s.root().join("blobs").is_dir());
        assert!(s.root().join("tmp").is_dir());
        assert!(s.root().join("index.sqlite").is_file());
    }

    #[test]
    fn creates_a_missing_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path())
            .unwrap()
            .join("pas/encore/la");
        assert!(Store::open(&root).is_ok());
    }

    #[test]
    fn reopening_is_not_destructive() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();

        let hash = {
            let s = Store::open(&root).unwrap();
            s.blobs().put(b"un message").unwrap().hash
        };

        let reopened = Store::open(&root).unwrap();
        assert!(reopened.blobs().contains(hash).unwrap());
        assert_eq!(
            migrations::user_version(reopened.connection()).unwrap(),
            migrations::SCHEMA_VERSION
        );
    }

    #[test]
    fn two_stores_do_not_share_state() {
        let (_a, first) = temp_store();
        let (_b, second) = temp_store();

        let hash = first.blobs().put(b"un message").unwrap().hash;
        assert!(!second.blobs().contains(hash).unwrap());
    }

    // --- `open_reader` ---------------------------------------------------------------------

    #[test]
    fn a_reader_pointed_at_no_store_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let parent = Utf8Path::from_path(dir.path()).unwrap().to_owned();

        // Une racine absente : refusée, et toujours absente.
        let absent = parent.join("pas/encore/la");
        assert!(matches!(
            Store::open_reader(&absent),
            Err(Error::NoStore { root }) if root == absent
        ));
        assert!(!parent.join("pas").exists(), "la racine a été créée");

        // Une racine vide : refusée, et toujours vide — ni `blobs/`, ni `tmp/`, ni base.
        let empty = parent.join("vide");
        std::fs::create_dir(&empty).unwrap();
        let before = snapshot(&parent);
        assert!(matches!(
            Store::open_reader(&empty),
            Err(Error::NoStore { .. })
        ));
        assert_eq!(snapshot(&parent), before, "le lecteur a créé quelque chose");
    }

    #[test]
    fn a_reader_store_writes_no_file_beside_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let hash = {
            let store = Store::open(&root).unwrap();
            store.blobs().put(b"un message").unwrap().hash
        };
        let (files, journal) = snapshot(&root);
        assert_eq!(journal, [None, None], "précondition : un store fermé");

        let reader = Store::open_reader(&root).unwrap();
        assert!(reader.is_reader());
        // La lecture marche…
        assert_eq!(reader.blobs().read(hash).unwrap(), b"un message");
        // … et chaque écriture est refusée avant de toucher au disque.
        let refused = |outcome: Result<()>| matches!(outcome, Err(Error::ReadOnly { .. }));
        assert!(refused(reader.blobs().put(b"un autre").map(drop)));
        assert!(refused(
            reader.blobs().put_reader(&mut &b"un flux"[..]).map(drop)
        ));
        assert!(refused(reader.blobs().put_writer().map(drop)));
        assert!(refused(reader.blobs().delete(hash).map(drop)));
        assert!(refused(reader.lock_delivery().map(drop)));
        assert!(refused(pdfs::ScanLock::try_acquire(&reader).map(drop)));
        drop(reader);

        let (after, [wal, _shm]) = snapshot(&root);
        assert_eq!(after, files, "un fichier du store a changé");
        // Ce que SQLite a créé pour lire, et rien de plus : un journal vide — voir
        // `db::open_reader`.
        assert_eq!(wal.as_deref(), Some(&[][..]));
    }

    /// Une racine qui n'a que sa base — copiée, ou archivée par un outil qui laisse les répertoires
    /// vides en route : un lecteur l'ouvre, et n'y crée ni `blobs/` ni `tmp/`. Les autres tests
    /// ouvrent des stores que `Store::open` a déjà garnis, où un `create_dir_all` ne se verrait pas.
    #[test]
    fn a_reader_creates_no_blob_store_beside_a_lone_base() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        drop(db::open(&root.join("index.sqlite")).unwrap());
        let (files, journal) = snapshot(&root);
        assert_eq!(
            files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["index.sqlite"],
            "précondition : la base seule"
        );
        assert_eq!(journal, [None, None], "précondition : une base fermée");

        let reader = Store::open_reader(&root).unwrap();
        // Un magasin absent se lit comme un magasin vide.
        let hash = crate::model::BlobHash::of(b"un message");
        assert!(matches!(
            reader.blobs().read(hash),
            Err(Error::BlobNotFound(missing)) if missing == hash
        ));
        assert!(!reader.blobs().contains(hash).unwrap());
        drop(reader);

        let (after, _) = snapshot(&root);
        assert_eq!(after, files, "le lecteur a créé quelque chose");
    }

    #[test]
    fn a_writer_store_is_not_a_reader() {
        // Le contrôle inverse du précédent : la barrière ne vise que le lecteur.
        let (_dir, store) = temp_store();
        assert!(!store.is_reader());
        assert!(store.blobs().put(b"un message").is_ok());
        assert!(store.lock_delivery().is_ok());
    }
}
