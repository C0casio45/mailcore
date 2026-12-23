//! Les derniers dossiers où l'utilisateur a rangé du courrier, par compte.
//!
//! Des numéros de dossier, aucun nom, comme ce que retient la colonne. Un dossier qui n'existe plus
//! ne se propose pas : l'écran ne garde que ceux qu'il connaît.

use std::collections::BTreeMap;

use camino::Utf8PathBuf;

/// Assez pour ceux qui servent, assez peu pour se lire d'un coup d'œil.
pub const KEPT: usize = 3;

#[derive(Debug, Default)]
pub struct Recent {
    by_account: BTreeMap<i64, Vec<i64>>,
    file: Option<Utf8PathBuf>,
}

impl Recent {
    /// Un fichier absent ou illisible vaut « rien » : ce n'est qu'une commodité.
    pub fn load(file: Option<Utf8PathBuf>) -> Self {
        let by_account = file
            .as_ref()
            .and_then(|it| std::fs::read(it).ok())
            .and_then(|it| serde_json::from_slice(&it).ok())
            .unwrap_or_default();
        Self { by_account, file }
    }

    /// Du plus récent au plus ancien.
    pub fn of(&self, account: i64) -> &[i64] {
        self.by_account.get(&account).map_or(&[], Vec::as_slice)
    }

    /// On vient d'y ranger quelque chose.
    pub fn used(&mut self, account: i64, folder: i64) {
        let folders = self.by_account.entry(account).or_default();
        if folders.first() == Some(&folder) {
            return;
        }
        folders.retain(|it| *it != folder);
        folders.insert(0, folder);
        folders.truncate(KEPT);
        let Some(file) = &self.file else {
            return;
        };
        let written = serde_json::to_vec(&self.by_account)
            .map_err(std::io::Error::other)
            .and_then(|it| {
                if let Some(parent) = file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(file, it)
            });
        if let Err(source) = written {
            tracing::warn!(%source, "dossiers récents non retenus");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_last_ones_come_first_once_and_survive_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let file = Utf8PathBuf::from_path_buf(dir.path().join("a/recents.json")).unwrap();
        let mut recent = Recent::load(Some(file.clone()));
        for folder in [7, 8, 7, 9, 10] {
            recent.used(1, folder);
        }
        recent.used(2, 40);
        let again = Recent::load(Some(file.clone()));
        assert_eq!(again.of(1), [10, 9, 7]);
        assert_eq!(again.of(2), [40]);
        assert!(again.of(3).is_empty());
        std::fs::write(&file, "abîmé").unwrap();
        assert!(Recent::load(Some(file)).of(1).is_empty());
    }
}
