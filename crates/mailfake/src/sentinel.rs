//! Chercher un secret **sentinelle** dans tout ce qu'un essai a écrit : ses fichiers, son journal, le
//! répertoire temporaire du système. Employé par les essais `secret*.rs` de `mailsync` et `mailsmtp`.
//!
//! Un secret part en base64 dans une commande d'authentification : l'appelant donne donc **toutes**
//! les formes à chercher, sinon une ligne qui recopierait la commande passerait.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// Plafond de lecture d'un fichier, pour le balayage du répertoire temporaire.
///
/// 8 Mio. Le répertoire temporaire du système contient ce que les autres applications y
/// laissent, parfois des images disque : les lire en entier ferait durer le test des minutes.
/// La limite est une concession, et elle est nommée — un secret de quarante octets n'a aucune
/// raison de n'apparaître qu'après le huitième mégaoctet d'un fichier.
const SCAN_LIMIT: u64 = 8 * 1024 * 1024;

/// Un tampon de journal partagé, branché sur `tracing`.
#[derive(Debug, Clone, Default)]
pub struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    /// Capte le journal **de tout le processus**, au niveau `TRACE`. Un seul essai par binaire : voir
    /// `mailsync/tests/secret.rs`.
    ///
    /// # Panics
    ///
    /// Si un abonné global est déjà posé.
    #[must_use]
    #[allow(clippy::expect_used)]
    pub fn install() -> Self {
        let captured = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("aucun abonné global ne doit être posé avant celui-ci");
        captured
    }

    /// Ce qui a été écrit jusqu'ici.
    #[must_use]
    pub fn text(&self) -> String {
        let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&guard).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Vrai si l'une des formes du secret est dans ces octets.
fn holds(bytes: &[u8], secrets: &[&str]) -> bool {
    secrets.iter().any(|secret| {
        bytes
            .windows(secret.len())
            .any(|window| window == secret.as_bytes())
    })
}

/// Les fichiers d'une arborescence qui contiennent le secret.
///
/// Les fichiers sont lus **en octets et en entier**. Un secret peut se retrouver dans une page
/// libérée de SQLite, dans un fragment d'index tantivy, dans un temporaire d'écriture — donc
/// pas seulement là où on penserait à regarder.
#[must_use]
pub fn leaks_under(root: &Path, secrets: &[&str]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if std::fs::read(&path).is_ok_and(|bytes| holds(&bytes, secrets)) {
                found.push(path);
            }
        }
    }
    found
}

/// **Le contrôle positif de [`leaks_under`]** : une sentinelle qu'on vient d'écrire se trouve, sous
/// chacune de ses formes, et il n'en reste rien.
///
/// # Panics
///
/// Si le chercheur est aveugle : son zéro ne prouverait rien.
#[allow(clippy::expect_used)]
pub fn assert_the_search_sees(root: &Path, secrets: &[&str]) {
    let control = root.join("controle-positif.txt");
    for secret in secrets {
        std::fs::write(&control, format!("avant {secret} après")).expect("écrire le contrôle");
        assert!(
            leaks_under(root, secrets).contains(&control),
            "le chercheur ne trouve pas une sentinelle qu'on vient d'écrire"
        );
    }
    std::fs::remove_file(&control).expect("retirer le contrôle");
    assert!(
        leaks_under(root, secrets).is_empty(),
        "le contrôle positif n'a pas été retiré"
    );
}

/// Les fichiers du répertoire temporaire du système qui contiennent le secret.
///
/// ## Pourquoi chercher la sentinelle plutôt que les fichiers apparus
///
/// La première version comparait la liste des fichiers avant et après. C'est **faux par
/// construction** : deux tests en parallèle, ou n'importe quelle autre application de la
/// machine, y créent des fichiers pendant la fenêtre de mesure. Le test échouait sur le
/// répertoire temporaire d'un autre test.
///
/// Chercher la sentinelle n'a pas ce défaut : **aucun autre processus ne connaît cette
/// chaîne**. La trouver, c'est une fuite d'ici, et ne pas la trouver ne dépend de personne
/// d'autre.
///
/// Non récursif et plafonné à 8 Mio par fichier.
#[must_use]
pub fn leaks_in_system_temp(secrets: &[&str]) -> Vec<PathBuf> {
    std::fs::read_dir(std::env::temp_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|it| {
            it.metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= SCAN_LIMIT)
        })
        .map(|it| it.path())
        .filter(|it| std::fs::read(it).is_ok_and(|bytes| holds(&bytes, secrets)))
        .collect()
}
