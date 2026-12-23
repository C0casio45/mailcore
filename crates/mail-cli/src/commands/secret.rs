//! Lire un secret : mot de passe d'un compte, jeton d'un démon.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{Context, Result};

/// Lit un secret : sans écho sur un terminal, une ligne de l'entrée standard sinon.
///
/// ## Le terminal est détecté **avant** d'appeler `rpassword`, pas après
///
/// La première version essayait `rpassword::read_password()` et retombait sur une lecture
/// ordinaire en cas d'échec. Ça ne marche pas sur Windows : `rpassword` y ouvre la console
/// (`CONIN$`) au lieu de lire l'entrée standard, donc il **ignore un tube** et attend une
/// frappe qui ne viendra jamais. Le cas scripté — `mail account add … < secret.txt` — se
/// bloquait pour toujours.
///
/// `IsTerminal` de la bibliothèque standard répond à la vraie question : est-ce qu'il y a
/// quelqu'un pour taper ?
///
/// # Errors
///
/// Si l'entrée est illisible.
pub fn read(prompt: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        eprint!("{prompt} : ");
        std::io::stderr().flush().ok();
        let secret = rpassword::read_password().context("lecture du secret sans écho")?;
        eprintln!();
        return Ok(cleaned(&secret));
    }

    // Pas de terminal : le secret vient d'un tube ou d'un fichier, et il n'y a pas d'écho à
    // masquer. Pas de message d'invite non plus — il polluerait la sortie d'un script.
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("lecture du secret sur l'entrée standard")?;
    Ok(cleaned(&line))
}

/// Le secret nu.
///
/// **Le BOM est retiré explicitement.** `trim` ne le fait pas : U+FEFF n'est pas un
/// caractère d'espacement au sens de Rust. Un éditeur Windows — VS Code, Notepad — peut
/// enregistrer en « UTF-8 avec BOM », et le secret partirait alors avec trois octets
/// invisibles en tête. Le serveur refuse, et rien dans le message ne dit pourquoi.
fn cleaned(line: &str) -> String {
    line.strip_prefix('\u{FEFF}')
        .unwrap_or(line)
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::cleaned;

    #[test]
    fn a_secret_saved_by_a_windows_editor_is_read_bare() {
        assert_eq!(cleaned("\u{FEFF}jeton\r\n"), "jeton");
        assert_eq!(cleaned(" jeton \n"), "jeton");
        assert_eq!(cleaned("\u{FEFF}\r\n"), "");
    }
}
