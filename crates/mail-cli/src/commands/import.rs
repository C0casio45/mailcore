//! `mail import` — parcourt un profil Thunderbird et importe son contenu.
//!
//! Rend en fin de course les statistiques du critère 6 : blobs créés, références créées,
//! taux de dédup, messages ignorés, messages en échec.
//!
//! N'écrit jamais dans le profil source (critère 7). Le chemin du profil se passe en
//! argument ou par `MAILCORE_TB_PROFILE` — jamais en dur dans le code.

use std::time::Instant;

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use mailcore::Store;
use mailimport::import::{ImportOptions, ImportStats, import_profile};

use mailapi::human;

/// Point d'entrée de la sous-commande.
///
/// # Errors
///
/// Si le profil est introuvable ou le store inutilisable. Une erreur sur un dossier ou un
/// message n'interrompt pas l'import : elle est comptée et journalisée, et la fonction rend faux.
pub fn run(
    profile: &Utf8PathBuf,
    store_root: Option<&Utf8PathBuf>,
    dry_run: bool,
    include_feeds: bool,
    include_orphans: bool,
) -> Result<bool> {
    let root = crate::store_root(store_root)?;

    // Une simulation ne lit ni n'écrit le store : elle tourne sur un store jetable, et celui de
    // l'utilisateur n'est ni créé ni migré.
    let scratch = if dry_run {
        Some(tempfile::tempdir().context("répertoire de simulation")?)
    } else {
        None
    };
    let opened = match &scratch {
        Some(dir) => {
            Utf8PathBuf::try_from(dir.path().to_path_buf()).context("répertoire de simulation")?
        }
        None => root.clone(),
    };
    let store = Store::open(&opened).with_context(|| format!("ouverture du store {opened}"))?;
    let mut options = ImportOptions::new(profile.as_std_path());
    options.dry_run = dry_run;
    options.include_feeds = include_feeds;
    options.include_orphans = include_orphans;

    println!("Profil  {profile}");
    println!("Store   {root}");
    if dry_run {
        println!("Mode    simulation — rien ne sera écrit");
    }
    println!();

    let started = Instant::now();
    let stats = import_profile(&store, &options, &mailcore::Progress::new()).context("import")?;
    report(&stats, started.elapsed());

    Ok(!stats.is_incomplete())
}

/// Affiche le bilan. C'est cette sortie que le critère 6 demande à voir.
fn report(stats: &ImportStats, elapsed: std::time::Duration) {
    println!("Durée              {elapsed:.1?}");
    println!("Dossiers           {}", stats.folders);
    // Jamais silencieux : ce qui est écarté est dit, avec le moyen de le récupérer.
    if stats.feed_folders_skipped > 0 {
        println!(
            "Flux RSS écartés   {} dossier(s) — --include-feeds pour les importer",
            stats.feed_folders_skipped
        );
    }
    if stats.orphan_folders_skipped > 0 {
        println!(
            "Orphelins écartés  {} dossier(s) de comptes absents de prefs.js —  --include-orphans pour les importer",
            stats.orphan_folders_skipped
        );
    }
    println!("Messages lus       {}", stats.messages_read);
    println!("Contenus stockés   {}", stats.blobs_created);
    println!(
        "Doublons           {} — {:.1} % des messages",
        stats.duplicates,
        stats.dedup_ratio()
    );
    println!("Références créées  {}", stats.refs_created);
    if stats.refs_existing > 0 {
        println!("Réf. déjà là       {}", stats.refs_existing);
    }
    println!();
    println!("Octets RFC 5322    {}", human::bytes(stats.raw_bytes));
    println!("Écrits sur disque  {}", human::bytes(stats.stored_bytes));
    println!(
        "Évités par dédup   {}",
        human::bytes(stats.deduplicated_bytes)
    );

    let anomalies = stats.expunged
        + stats.degraded
        + stats.costly
        + stats.undated
        + stats.unreadable_files
        + stats.aborted_files
        + stats.oversized;
    if anomalies == 0 {
        return;
    }

    // Toujours affiché, jamais enfoui dans un journal : un import qui a perdu quelque chose
    // doit le dire à l'endroit où l'utilisateur regarde.
    println!("\nÀ signaler :");
    if stats.expunged > 0 {
        println!("  {} supprimés non compactés, ignorés", stats.expunged);
    }
    if stats.degraded > 0 {
        println!(
            "  {} en-têtes illisibles — messages stockés quand même",
            stats.degraded
        );
    }
    if stats.costly > 0 {
        println!(
            "  {} au contenu trop long à analyser — importés sur leurs en-têtes",
            stats.costly
        );
    }
    if stats.undated > 0 {
        println!("  {} sans date exploitable", stats.undated);
    }
    if stats.unreadable_files > 0 {
        println!("  {} dossiers illisibles", stats.unreadable_files);
    }
    if stats.aborted_files > 0 {
        println!(
            "  {} dossiers abandonnés en cours de lecture",
            stats.aborted_files
        );
    }
    if stats.oversized > 0 {
        println!("  {} messages trop gros, sautés", stats.oversized);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_dry_run_does_not_even_create_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let base = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let profile = base.join("profil");
        let folder = profile.join("Mail").join("Local Folders");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("Inbox"),
            "From - Thu Jan  1 00:00:00 2026\nFrom: a@exemple.invalid\nSubject: un\n\ncorps\n",
        )
        .unwrap();
        let root = base.join("store");
        assert!(run(&profile, Some(&root), true, false, true).unwrap());
        assert!(!root.exists(), "la simulation a créé le store");
        assert!(run(&profile, Some(&root), false, false, true).unwrap());
        assert_eq!(Store::open(&root).unwrap().stats().unwrap().messages, 1);
    }
}
