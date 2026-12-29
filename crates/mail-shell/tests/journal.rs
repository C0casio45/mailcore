//! La coquille monte son journal par `maild::logging::start`, donc avec la barrière et les paniques
//! réduites — dont les essais sont dans `maild`. Le vrai programme, arrêté avant toute fenêtre par un
//! argument qu'il ne connaît pas.

#![allow(clippy::unwrap_used)]

#[test]
fn the_shell_starts_its_journal_with_the_barrier() {
    let ended = std::process::Command::new(env!("CARGO_BIN_EXE_mail-shell"))
        .arg("--argument-inconnu")
        .env("RUST_LOG", "debug")
        // Un banc n'écrit pas de fichier de journal : l'essai n'en laisse pas chez qui le lance.
        .env("MAILCORE_UI_BENCH", "startup")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(ended.status.code(), Some(2));
    let journal = String::from_utf8_lossy(&ended.stderr);
    assert!(journal.contains("arguments refusés"), "{journal}");
    assert!(
        journal.contains("barrière et paniques réduites posées"),
        "{journal}"
    );
}
