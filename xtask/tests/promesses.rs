//! Ce que les documents et les fichiers de déploiement affirment, comparé au code.
//!
//! Une table recopiée à la main se périme au premier ajout, sans bruit. Celles qui disent ce que le
//! démon sait faire sont donc relues ici.
#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::path::PathBuf;

fn read(path: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(root.parent().unwrap().join(path))
        .unwrap()
        .replace("\r\n", "\n")
}

/// Ce qui est entre accents graves dans la première colonne de la table qui commence par `header`.
fn first_column(text: &str, header: &str) -> BTreeSet<String> {
    let start = text
        .find(header)
        .unwrap_or_else(|| panic!("table introuvable : {header}"));
    text[start..]
        .lines()
        .take_while(|line| line.starts_with('|'))
        .skip(2)
        .filter_map(|line| line.split('|').nth(1))
        .flat_map(|cell| cell.split('`').skip(1).step_by(2))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_documented_api_is_the_served_one() {
    let written = first_column(&read("docs/ARCHITECTURE.md"), "| Méthode |");
    let served: BTreeSet<String> = mailapi::method::ALL
        .iter()
        .map(|it| (*it).to_owned())
        .collect();
    let missing: Vec<_> = served.difference(&written).collect();
    let invented: Vec<_> = written.difference(&served).collect();
    assert!(
        missing.is_empty() && invented.is_empty(),
        "docs/ARCHITECTURE.md : méthodes absentes {missing:?}, méthodes inventées {invented:?}"
    );
}

/// Une dépendance « retenue » est dans le verrou.
#[test]
fn every_dependency_of_the_table_is_in_the_lock() {
    let text = read("docs/ARCHITECTURE.md");
    let lock = read("Cargo.lock");
    let start = text.find("| Rôle | Crate |").unwrap();
    let mut seen = 0;
    for line in text[start..]
        .lines()
        .take_while(|it| it.starts_with('|'))
        .skip(2)
    {
        for name in line.split('`').skip(1).step_by(2) {
            seen += 1;
            assert!(
                lock.contains(&format!("\nname = \"{name}\"\n")),
                "docs/ARCHITECTURE.md annonce `{name}`, absent de Cargo.lock"
            );
        }
    }
    assert!(seen > 10, "la table n'a pas été lue : {seen} crate(s)");
}

/// Couper un envoi en cours laisse un message dont personne ne sait s'il est parti.
/// `docs/ARCHITECTURE.md` demande cinq minutes à tout superviseur ; Docker en donne dix secondes.
#[test]
fn the_compose_file_lets_a_send_finish() {
    assert!(
        read("docs/ARCHITECTURE.md").contains("laisser cinq minutes"),
        "le document ne demande plus cinq minutes : revoir ce test et le compose"
    );
    let compose = read("compose.yaml");
    let grace = compose
        .lines()
        .find_map(|line| line.strip_prefix("    stop_grace_period: "))
        .unwrap_or_else(|| panic!("compose.yaml sans `stop_grace_period` : dix secondes"));
    let minutes: u32 = grace
        .strip_suffix('m')
        .and_then(|it| it.parse().ok())
        .unwrap_or_else(|| panic!("durée à écrire en minutes entières : {grace}"));
    assert!(minutes >= 5, "{minutes} minute(s) laissées à un envoi");
}

/// Un contrôle de santé qui n'ouvre aucune socket déclare sain un démon figé.
#[test]
fn the_health_check_opens_the_socket_and_wants_a_refusal() {
    let compose = read("compose.yaml");
    let start = compose.find("    healthcheck:").unwrap();
    let block: String = compose[start..]
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(block.contains("/dev/tcp/127.0.0.1/7847"), "{block}");
    assert!(block.contains(" 401 "), "{block}");
    assert!(
        !block.contains("maild"),
        "`maild check` n'ouvre rien : {block}"
    );
}

/// Le contexte de construction ne porte ni courrier ni jeton.
#[test]
fn the_image_is_built_without_mail_or_secrets() {
    let ignored = read(".dockerignore");
    for needed in [".git", "**/target", "measurements", "**/.env"] {
        assert!(
            ignored.lines().any(|line| line == needed),
            ".dockerignore ne retient pas {needed}"
        );
    }
    assert!(read("Dockerfile").contains("--locked"));
}
