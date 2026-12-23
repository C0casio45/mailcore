//! Ce que coûtent les gestes par lots, écrits sous le verrou de la boîte : ranger et annuler, de un à
//! mille messages, dans une grosse boîte de réception.
//!
//! But : 500 messages en moins de 100 ms. Pendant ce temps, aucune page ne s'ouvre.
//!
//! **Pas de `--store`** : le banc écrit, il crée et efface le sien, comme `measure-filters`.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use mailcore::MessageId;
use mailcore::store::filing::{FILE_LIMIT, HOLD, Origin, Target};

const SIZES: [usize; 4] = [1, 100, 500, FILE_LIMIT];

/// Point d'entrée de la sous-commande.
///
/// # Errors
///
/// Si le store jetable ne peut pas être créé, ou si un geste ne prend pas tout ce qu'on lui donne.
pub fn measure(messages: usize) -> Result<()> {
    anyhow::ensure!(messages >= FILE_LIMIT, "au moins {FILE_LIMIT} messages");
    let dir = tempfile::tempdir().context("répertoire jetable")?;
    let root = camino::Utf8Path::from_path(dir.path()).context("chemin non UTF-8")?;
    let store = mailcore::Store::open(root).context("ouverture du store jetable")?;
    println!("Banc des gestes : {messages} messages synthétiques, store jetable");
    let world = crate::filters::seed(&store, messages)?;

    println!("{:<28} {:>10} {:>10} {:>10}", "", "jetée", "2ᵉ", "3ᵉ");
    for size in SIZES {
        let items: Vec<_> = (1..=i64::try_from(size)?)
            .map(|id| (MessageId(id), Origin::Inboxes))
            .collect();
        let mut filing = [Duration::ZERO; 3];
        let mut undoing = [Duration::ZERO; 3];
        for (file, undo) in filing.iter_mut().zip(&mut undoing) {
            let at = Instant::now();
            let filed = store.file_messages(&items, &Target::Folder(world.target), 1, HOLD)?;
            *file = at.elapsed();
            anyhow::ensure!(filed.receipt.len() == size, "le geste n'a pas tout pris");
            let at = Instant::now();
            let undone = store.undo_moves(&filed.receipt, 1)?;
            *undo = at.elapsed();
            anyhow::ensure!(undone.restored.len() == size, "l'annulation non plus");
        }
        for (name, runs) in [("ranger", filing), ("annuler", undoing)] {
            println!(
                "{:<28} {:>10} {:>10} {:>10}",
                format!("{name} {size}"),
                crate::filters::show(runs[0]),
                crate::filters::show(runs[1]),
                crate::filters::show(runs[2]),
            );
        }
    }
    println!("\nLire la dispersion avant la médiane : la première exécution est jetée.");
    Ok(())
}
