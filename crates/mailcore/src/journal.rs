//! Ce qu'un journal n'admet pas, **quoi que dise `RUST_LOG`**.
//!
//! `docs/PRIVACY.md` §8 : ni sujet, ni adresse, ni corps, à aucun niveau. Notre code tient la règle
//! ligne par ligne. Les dépendances ne la connaissent pas : en `debug`, `rmcp` écrit la requête
//! reçue et la réponse envoyée en entier — le message qu'un agent vient de lire —, et en `trace`
//! `html5ever` écrit les caractères du corps.
//!
//! **Une barrière à côté du filtre, pas des directives ajoutées dedans.** Une directive ajoutée
//! (`rmcp=info`) perd contre une cible plus précise dans la variable (`rmcp::service=trace`). Ici,
//! une ligne doit passer les deux, et la barrière ne lit pas l'environnement.
//!
//! Sous `info`, seuls passent les crates nommés dans [`OURS`] : une dépendance ajoutée demain est
//! bornée sans que personne n'y pense.

use tracing::{Level, Metadata};

/// Les crates dont `RUST_LOG` règle vraiment le niveau : les nôtres, par leur nom exact.
/// `mail_parser` est une dépendance et n'y est pas.
const OURS: &[&str] = &[
    "mail",
    "mail_shell",
    "mail_ui",
    "mail_ui_lib",
    "mailapi",
    "mailauth",
    "mailbound",
    "mailcal",
    "mailcore",
    "maild",
    "mailhtml",
    "mailimport",
    "mailmcp",
    "mailpdf",
    "mailsmtp",
    "mailsync",
    "mailvec",
    "mailview",
];

/// Le niveau le plus bavard qu'une cible peut écrire.
fn ceiling(target: &str) -> Level {
    let name = target.split("::").next().unwrap_or(target);
    match name {
        _ if OURS.contains(&name) => Level::TRACE,
        // Il avertit à chaque tableau mal formé : le cas normal du courrier réel.
        "html5ever" => Level::ERROR,
        // `tantivy` écrit en `info` le chemin de son index à chaque validation ; `rmcp`, le contenu
        // des notifications d'un client.
        "tantivy" | "rmcp" => Level::WARN,
        _ => Level::INFO,
    }
}

/// Vrai si cette ligne a le droit d'être écrite. À poser **en dernier** sur l'abonné, dans chaque
/// programme livré : la règle vaut alors pour toutes ses sorties.
#[must_use]
pub fn admits(line: &Metadata<'_>) -> bool {
    *line.level() <= ceiling(line.target())
}

#[cfg(test)]
mod tests {
    use super::ceiling;
    use tracing::Level;

    #[test]
    fn only_our_own_crates_go_below_info() {
        assert_eq!(ceiling("mailcore::store"), Level::TRACE);
        assert_eq!(ceiling("maild"), Level::TRACE);
        assert_eq!(ceiling("mail::commands::index"), Level::TRACE);
        // Un nom qui ressemble au nôtre, et une dépendance que personne n'a nommée.
        assert_eq!(ceiling("mail_parser::parsers"), Level::INFO);
        assert_eq!(ceiling("mailcore_autre"), Level::INFO);
        assert_eq!(ceiling("hyper::proto"), Level::INFO);
        assert_eq!(ceiling("rmcp::service"), Level::WARN);
        assert_eq!(ceiling("tantivy::indexer"), Level::WARN);
        assert_eq!(ceiling("html5ever::tree_builder"), Level::ERROR);
    }
}
