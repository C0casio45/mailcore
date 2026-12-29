//! La colonne de gauche : quoi montrer, dans quel ordre, et ce qui est replié.
//!
//! ## Le moins possible d'abord
//!
//! Cinq comptes font une centaine de dossiers, dont on ouvre trois. Un compte est donc replié —
//! son nom ouvre sa boîte de réception —, et un dossier qui en contient d'autres l'est aussi. Un
//! compte seul n'a pas de ligne à son nom : il n'y a rien à distinguer. Ce que l'utilisateur
//! déplie le reste d'un lancement à l'autre.

use std::collections::BTreeSet;

use camino::Utf8PathBuf;
use mailapi::dto;

use crate::names::Names;

/// Une ligne de la colonne.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Ce qui la désigne dans [`Folds`]. Un numéro, jamais un nom : le fichier est sur le disque.
    pub key: String,
    pub label: String,
    /// Le dossier que la ligne ouvre.
    pub folder: Option<i64>,
    pub unread: u64,
    pub total: u64,
    /// 0 pour un compte, ou pour un dossier quand il n'y a qu'un compte.
    pub depth: usize,
    /// `Some(vrai)` : dépliée. `None` : rien à déplier.
    pub open: Option<bool>,
    /// Une ligne de compte.
    pub account: bool,
}

/// Les lignes que l'utilisateur a mises dans l'état contraire de leur défaut.
#[derive(Debug, Default)]
pub struct Folds {
    flipped: BTreeSet<String>,
    file: Option<Utf8PathBuf>,
}

impl Folds {
    /// Relit ce qui était déplié. Un fichier absent ou illisible vaut « rien » : ce n'est qu'une
    /// préférence d'affichage.
    pub fn load(file: Option<Utf8PathBuf>) -> Self {
        let flipped = file
            .as_ref()
            .and_then(|it| std::fs::read(it).ok())
            .and_then(|it| serde_json::from_slice(&it).ok())
            .unwrap_or_default();
        Self { flipped, file }
    }

    fn is_open(&self, key: &str, by_default: bool) -> bool {
        by_default != self.flipped.contains(key)
    }

    /// Retourne une ligne, et le retient.
    pub fn toggle(&mut self, key: &str) {
        if !self.flipped.remove(key) {
            self.flipped.insert(key.to_owned());
        }
        let Some(file) = &self.file else {
            return;
        };
        let written = serde_json::to_vec(&self.flipped)
            .map_err(std::io::Error::other)
            .and_then(|it| {
                if let Some(parent) = file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(file, it)
            });
        if let Err(source) = written {
            tracing::warn!(%source, "dossiers dépliés non retenus");
        }
    }
}

/// Le rang d'un dossier : ceux qu'on ouvre d'abord, puis les siens, puis ceux qu'on n'ouvre jamais.
fn rank(kind: &str) -> u8 {
    match kind {
        "inbox" => 0,
        "drafts" => 1,
        "sent" => 2,
        "archive" => 3,
        "junk" => 5,
        "trash" => 6,
        _ => 4,
    }
}

/// Le nom d'un dossier. Celui de son rôle quand le compte n'en a qu'un : « INBOX » et
/// « [Gmail]/Corbeille » ne se lisent pas. « Tous les messages » garde le sien.
pub fn label(folder: &dto::Folder, folders: &[dto::Folder]) -> String {
    let known = match folder.kind.as_str() {
        "inbox" => "Réception",
        "drafts" => "Brouillons",
        "sent" => "Envoyés",
        "junk" => "Indésirables",
        "trash" => "Corbeille",
        _ => "",
    };
    let alone = || {
        let same = |it: &&dto::Folder| it.kind == folder.kind && owner(it) == owner(folder);
        folders.iter().filter(same).count() == 1
    };
    if !known.is_empty() && alone() {
        return known.to_owned();
    }
    leaf(&folder.path).to_owned()
}

/// Le dernier mot d'un chemin.
pub fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// « Clients / Fontaine » : deux dossiers du même nom se distinguent.
pub fn full_name(folder: &dto::Folder, folders: &[dto::Folder]) -> String {
    let named = label(folder, folders);
    if folder.kind != "other" {
        return named;
    }
    let path = folder.path.strip_prefix("INBOX/").unwrap_or(&folder.path);
    path.replace('/', " / ")
}

/// Le compte d'un dossier. Deux comptes peuvent porter le même nom.
fn owner(folder: &dto::Folder) -> (Option<i64>, &str) {
    (folder.account_id, &folder.account)
}

/// Les lignes à dessiner, de haut en bas.
pub fn lines(folders: &[dto::Folder], folds: &Folds, names: &Names) -> Vec<Line> {
    let mut accounts: Vec<(Option<i64>, &str)> = Vec::new();
    for folder in folders {
        if !accounts.contains(&owner(folder)) {
            accounts.push(owner(folder));
        }
    }
    let mut out = Vec::new();
    for (index, account) in accounts.iter().enumerate() {
        let mine: Vec<&dto::Folder> = folders.iter().filter(|it| owner(it) == *account).collect();
        if accounts.len() == 1 {
            children(folders, &mine, None, 0, folds, &mut out);
            break;
        }
        let inbox = mine.iter().find(|it| it.kind == "inbox");
        let key = format!("compte-{}", account.0.unwrap_or(-1 - index as i64));
        let open = folds.is_open(&key, false);
        out.push(Line {
            key,
            label: names.short(account.0, account.1).to_owned(),
            folder: inbox.map(|it| it.id),
            unread: inbox.map_or(0, |it| it.unread),
            total: inbox.map_or(0, |it| it.total),
            depth: 0,
            open: Some(open),
            account: true,
        });
        if open {
            children(folders, &mine, None, 1, folds, &mut out);
        }
    }
    out
}

/// Le dossier qui contient celui-ci, parmi ceux qui existent. Jamais la boîte de réception : certains
/// serveurs rangent tout dessous, et la replier cacherait tout.
fn parent<'a>(of: &dto::Folder, mine: &[&'a dto::Folder]) -> Option<&'a dto::Folder> {
    mine.iter()
        .filter(|it| {
            it.kind != "inbox"
                && of
                    .path
                    .strip_prefix(it.path.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|it| it.path.len())
        .copied()
}

fn children(
    all: &[dto::Folder],
    mine: &[&dto::Folder],
    of: Option<i64>,
    depth: usize,
    folds: &Folds,
    out: &mut Vec<Line>,
) {
    let mut inside: Vec<&dto::Folder> = mine
        .iter()
        .filter(|it| parent(it, mine).map(|it| it.id) == of)
        .copied()
        .collect();
    inside.sort_by_key(|it| (rank(&it.kind), it.path.to_lowercase()));
    for folder in inside {
        let key = format!("dossier-{}", folder.id);
        let below = |it: &&&dto::Folder| {
            let mut at = parent(it, mine);
            while let Some(up) = at {
                if up.id == folder.id {
                    return true;
                }
                at = parent(up, mine);
            }
            false
        };
        let hidden: u64 = mine.iter().filter(below).map(|it| it.unread).sum();
        let has_children = mine
            .iter()
            .any(|it| parent(it, mine).is_some_and(|it| it.id == folder.id));
        let open = has_children.then(|| folds.is_open(&key, false));
        out.push(Line {
            key,
            label: label(folder, all),
            folder: Some(folder.id),
            // Repliée, la ligne répond de ce qu'elle cache.
            unread: folder.unread + if open == Some(false) { hidden } else { 0 },
            total: folder.total,
            depth,
            open,
            account: false,
        });
        if open == Some(true) {
            children(all, mine, Some(folder.id), depth + 1, folds, out);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn folder(id: i64, account: i64, path: &str, kind: &str, unread: u64) -> dto::Folder {
        dto::Folder {
            id,
            account: format!("compte {account}"),
            account_id: Some(account),
            path: path.to_owned(),
            kind: kind.to_owned(),
            total: 10,
            unread,
        }
    }

    fn shown(folders: &[dto::Folder], folds: &Folds) -> Vec<String> {
        lines(folders, folds, &Names::default())
            .iter()
            .map(|it| {
                let sign = it.open.map_or("", |it| if it { "- " } else { "+ " });
                format!("{}{sign}{} {}", "  ".repeat(it.depth), it.label, it.unread)
            })
            .collect()
    }

    fn one_account() -> Vec<dto::Folder> {
        vec![
            folder(1, 1, "Corbeille", "trash", 0),
            folder(2, 1, "INBOX", "inbox", 3),
            folder(3, 1, "INBOX/Projets", "other", 0),
            folder(4, 1, "INBOX/Projets/Bois", "other", 2),
            folder(5, 1, "INBOX/Projets/Bois/2026", "other", 1),
            folder(6, 1, "Sent", "sent", 0),
            // Un voisin dont le nom commence pareil n'est pas un enfant.
            folder(7, 1, "INBOX/Projets bis", "other", 0),
        ]
    }

    #[test]
    fn one_account_shows_its_folders_and_the_nested_ones_are_folded() {
        let mut folds = Folds::default();
        assert_eq!(
            shown(&one_account(), &folds),
            [
                "Réception 3",
                "Envoyés 0",
                "+ Projets 3",
                "Projets bis 0",
                "Corbeille 0"
            ]
        );
        folds.toggle("dossier-3");
        let open = shown(&one_account(), &folds);
        assert_eq!(open[2..4], ["- Projets 0", "  + Bois 3"]);
        // Un réglage d'avant, quand le compte seul se repliait, ne cache plus rien.
        folds.toggle("compte-1");
        assert_eq!(shown(&one_account(), &folds), open);
    }

    #[test]
    fn several_accounts_start_folded_and_still_open_their_inbox() {
        let mut folders = one_account();
        folders.push(folder(8, 2, "INBOX", "inbox", 7));
        folders.push(folder(9, 2, "[Gmail]/Corbeille", "trash", 0));
        folders.push(folder(10, 2, "[Gmail]/Tous les messages", "archive", 0));
        let mut folds = Folds::default();
        assert_eq!(shown(&folders, &folds), ["+ compte 1 3", "+ compte 2 7"]);
        assert_eq!(
            lines(&folders, &folds, &Names::default())[1].folder,
            Some(8)
        );
        folds.toggle("compte-2");
        assert_eq!(
            shown(&folders, &folds)[1..],
            [
                "- compte 2 7",
                "  Réception 7",
                "  Tous les messages 0",
                "  Corbeille 0"
            ]
        );
        // Deux corbeilles dans un compte : chacune garde son nom.
        folders.push(folder(11, 2, "Vieille corbeille", "trash", 0));
        assert_eq!(label(&folders[10], &folders), "Vieille corbeille");
    }

    /// Tous les dossiers sortent une fois quand tout est déplié : aucun n'est perdu en route.
    #[test]
    fn nothing_is_lost_when_everything_is_open() {
        let folders = one_account();
        let mut folds = Folds::default();
        folds.toggle("dossier-3");
        folds.toggle("dossier-4");
        let mut ids: Vec<i64> = lines(&folders, &folds, &Names::default())
            .iter()
            .filter_map(|it| it.folder)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn what_was_opened_is_remembered_and_names_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = Utf8PathBuf::from_path_buf(dir.path().join("a/plis.json")).unwrap();
        let mut folds = Folds::load(Some(file.clone()));
        folds.toggle("dossier-3");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[\"dossier-3\"]");
        assert!(Folds::load(Some(file.clone())).is_open("dossier-3", false));
        std::fs::write(&file, "abîmé").unwrap();
        assert!(!Folds::load(Some(file)).is_open("dossier-3", false));
    }
}
