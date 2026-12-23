//! `mail attach` — liste les pièces jointes d'un message, et en enregistre une.
//!
//! ## Pourquoi cette commande existe
//!
//! Écrite le 2026-09-21, en cherchant une facture dans le corpus réel. Le nom du fichier était
//! dans le message, le montant était dans le PDF, et le client n'avait **aucun moyen** de
//! l'ouvrir : `mail source` rend les octets bruts et tronqués, ce qui montre un base64 et pas un
//! document.
//!
//! C'est le pendant CLI de ce que `mailcore::attachment_bytes` savait déjà faire depuis la phase
//! 1. La fonction existait, la porte manquait.
//!
//! ## Le nom du fichier vient du message, donc il est hostile
//!
//! Un nom de pièce jointe est écrit par l'expéditeur. `../../.ssh/authorized_keys` en est un
//! valide du point de vue du format, et l'enregistrer tel quel écrirait où l'expéditeur veut.
//! Le nom passe donc par `mailapi::filename`, la règle de la coquille, et **rien n'est jamais
//! remplacé** : `budget.xlsx` reçu ne doit pas effacer le `budget.xlsx` du répertoire courant.

use std::io::Write;

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use mailcore::{Mailbox, MessageId};

use mailapi::filename::{mark_from_internet, safe_file_name, split};
use mailapi::human;

/// Point d'entrée de la sous-commande.
///
/// # Errors
///
/// Si le store est introuvable, si le message n'existe pas, ou si le fichier n'est pas
/// enregistrable.
pub fn run(
    store_root: Option<&Utf8PathBuf>,
    id: i64,
    save: Option<usize>,
    out: Option<&Utf8PathBuf>,
) -> Result<()> {
    let root = crate::store_root(store_root)?;
    let mailbox = Mailbox::open_reader(&root).map_err(|it| super::explain_reader(it, &root))?;
    let target = MessageId(id);

    let detail = mailbox
        .message(target)
        .with_context(|| format!("relecture du message #{id}"))?
        .with_context(|| format!("aucun message #{id} dans {root}"))?;

    if detail.attachments.is_empty() {
        println!("Le message #{id} ne porte aucune pièce jointe.");
        return Ok(());
    }

    println!("Message  #{id}  {}", human::line(&detail.item.subject));
    println!();
    for (rank, part) in detail.attachments.iter().enumerate() {
        println!(
            "  {:>2}  {:<48} {:<28} {}",
            rank + 1,
            human::line(part.name.as_deref().unwrap_or("(sans nom)")),
            human::line(&part.mime),
            human::bytes(part.size as u64)
        );
    }

    let Some(rank) = save else {
        println!("\nPour en enregistrer une : `mail attach --id {id} --save <n>`.");
        return Ok(());
    };
    anyhow::ensure!(
        rank >= 1 && rank <= detail.attachments.len(),
        "il n'y a pas de pièce jointe n° {rank} — le message en porte {}",
        detail.attachments.len()
    );

    // Les octets viennent du blob, pas de `Mailbox::source` : celle-ci s'arrête à un plafond de
    // lecture, ce qui est le bon comportement pour *afficher* une source et le mauvais pour
    // reconstituer un fichier.
    let raw = mailbox
        .store()
        .blobs()
        .read(detail.item.blob)
        .with_context(|| format!("relecture des octets du message #{id}"))?;

    let (name, bytes) = mailcore::attachment_bytes(&raw, rank - 1)
        .with_context(|| format!("la pièce jointe n° {rank} n'est pas décodable"))?;

    let target_path = match out {
        Some(path) => {
            write_new(path, &bytes).with_context(|| {
                format!("écriture de {path} — un fichier déjà là n'est jamais remplacé")
            })?;
            path.clone()
        }
        None => write_under_free_name(Utf8Path::new(""), &name, &bytes)
            .context("écriture de la pièce")?,
    };

    println!(
        "\nEnregistré  {target_path}  ({})",
        human::bytes(bytes.len() as u64)
    );
    Ok(())
}

/// Combien de noms sont essayés avant de renoncer.
const MAX_TRIES: u32 = 999;

/// Écrit la pièce dans `dir` sous son nom assaini, ou le premier « (2) » qui soit libre.
fn write_under_free_name(dir: &Utf8Path, name: &str, bytes: &[u8]) -> std::io::Result<Utf8PathBuf> {
    let name = safe_file_name(Some(name));
    let (stem, extension) = split(&name);
    for number in 1..=MAX_TRIES {
        let path = dir.join(match (number, extension) {
            (1, _) => name.clone(),
            (_, Some(extension)) => format!("{stem} ({number}).{extension}"),
            (_, None) => format!("{stem} ({number})"),
        });
        match write_new(&path, bytes) {
            Ok(()) => return Ok(path),
            Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(source),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

/// Écrit un fichier **qui n'existe pas** : le système refuse un nom pris. La provenance « Internet »
/// de Windows est posée avant le contenu.
fn write_new(path: &Utf8Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create_new(path)?;
    mark_from_internet(path.as_std_path());
    file.write_all(bytes).inspect_err(|_| {
        // Le nôtre, créé à l'instant : un fichier tronqué passerait pour la pièce.
        let _ = std::fs::remove_file(path);
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mailcore::{NewMessage, Store};

    #[test]
    fn a_received_name_never_replaces_a_file_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        std::fs::write(dir.join("budget.xlsx"), b"a moi").unwrap();
        for expected in ["budget (2).xlsx", "budget (3).xlsx"] {
            let path = write_under_free_name(dir, "../budget.xlsx", b"recu").unwrap();
            assert_eq!(path, dir.join(expected));
            assert_eq!(std::fs::read(path).unwrap(), b"recu");
        }
        assert_eq!(std::fs::read(dir.join("budget.xlsx")).unwrap(), b"a moi");
        // Le nom suit la règle de la coquille.
        let path = write_under_free_name(dir, "NUL.txt", b"x").unwrap();
        assert_eq!(path.file_name(), Some("_NUL.txt"));
    }

    /// De bout en bout : la commande, sur un store, vers un chemin pris puis libre.
    #[test]
    fn saving_to_a_path_that_exists_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().join("store")).unwrap();
        let raw = b"From: a@exemple.invalid\r\nSubject: piece\r\nMIME-Version: 1.0\r\n\
            Content-Type: multipart/mixed; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\n\
            corps\r\n--x\r\nContent-Type: application/octet-stream; name=budget.xlsx\r\n\
            Content-Disposition: attachment; filename=budget.xlsx\r\n\r\nrecu\r\n--x--\r\n";
        let store = Store::open(&root).unwrap();
        let blob = store.blobs().put(raw).unwrap().hash;
        let writer = store.writer().unwrap();
        let (id, _) = writer
            .insert_message(&NewMessage {
                blob,
                rfc822_id: None,
                date: 1_700_000_000,
                from_addr: "a@exemple.invalid",
                from_name: None,
                subject: "piece",
                size: raw.len() as u64,
                has_attachments: true,
            })
            .unwrap();
        writer.commit().unwrap();

        let mine = Utf8PathBuf::from_path_buf(dir.path().join("budget.xlsx")).unwrap();
        std::fs::write(&mine, b"a moi").unwrap();
        assert!(run(Some(&root), id.0, Some(1), Some(&mine)).is_err());
        assert_eq!(std::fs::read(&mine).unwrap(), b"a moi");

        let free = Utf8PathBuf::from_path_buf(dir.path().join("autre.xlsx")).unwrap();
        run(Some(&root), id.0, Some(1), Some(&free)).unwrap();
        assert_eq!(std::fs::read(&free).unwrap(), b"recu");
    }
}
