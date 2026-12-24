//! `mail search` — recherche plein texte dans le corpus indexé.
//!
//! Sert aussi de banc de mesure du critère 4 : p95 sous 50 ms.

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use mailcore::index::{Order, Searcher, answering_dir, open_existing_in};

use mailapi::human;

/// Point d'entrée de la sous-commande.
///
/// # Errors
///
/// Si le store ou l'index est introuvable, ou si la requête est mal formée.
pub fn run(store_root: Option<&Utf8PathBuf>, query: &str, limit: usize) -> Result<()> {
    let root = crate::store_root(store_root)?;
    let store = super::open_reader(Some(&root))?;
    // Sans index, « aucun résultat » serait faux : rien n'a été cherché.
    let (index, _) = open_existing_in(&answering_dir(&store))
        .context("aucun index plein texte utilisable dans ce store — `mail index` le construit")?;
    let searcher = Searcher::open(&index).context("ouverture du chercheur")?;

    let started = std::time::Instant::now();
    let hits = searcher
        .search_by(Some(&store), query, limit, Order::Relevance)
        .context("recherche")?;
    let elapsed = started.elapsed();

    if hits.is_empty() {
        println!("aucun résultat pour « {query} »   ({elapsed:.1?})");
        return Ok(());
    }

    println!("{} résultats en {elapsed:.1?}\n", hits.len());
    for hit in &hits {
        // Une requête par résultat, sur la clé primaire : c'est le prix de ne pas stocker
        // le contenu dans l'index. À 50 résultats, c'est du bruit dans le budget.
        let Some(item) = store.message(hit.id).context("relecture du message")? else {
            println!(
                "  [{}] introuvable dans l'index — voir `mail doctor`",
                hit.id.0
            );
            continue;
        };
        // **L'identifiant en premier, parce qu'une autre commande le réclame.** `mail source
        // --id` documente « l'identifiant tel que `mail search` le rend » — et cette liste ne
        // le rendait nulle part, sauf sur la ligne d'un message introuvable. Deux commandes se
        // citaient sans se parler, et la seule façon d'obtenir un identifiant était de le
        // deviner à partir du nombre de messages indexés.
        println!(
            "  #{:<6} {:>6.2}  {}  {:<32.32}  {}",
            hit.id.0,
            hit.score,
            human::date(item.date),
            human::line(mailapi::sender::shown(
                item.from_name.as_deref(),
                &item.from_addr
            )),
            human::line(&item.subject)
        );
    }
    Ok(())
}
