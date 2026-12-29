//! `mail search` — retrouver un message, avec ce dont on se souvient.
//!
//! Local ou servi par le démon, c'est le même moteur et la même page : `mailapi::souvenir`.

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use mailapi::souvenir::{self, KindName, Match, Params, Recollected};
use mailapi::{dispatch::Sort, human};
use mailcore::index::{Searcher, answering_dir, open_existing_in};

/// Ce que la ligne de commande demande.
#[derive(Debug, Clone, clap::Args)]
pub struct SearchArgs {
    /// La demande, en français ordinaire — `facture de Paul l'an dernier` —, ou une requête exacte :
    /// `"phrase exacte"`, `from:plombier`, `facture -garage`.
    pub query: Vec<String>,
    /// Nombre de résultats par page.
    #[arg(long, default_value_t = 20)]
    pub limit: usize,
    /// La page, à partir de 1.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
    pub page: u32,
    /// L'ordre. Par date, seulement les messages où tout y est.
    #[arg(long, value_enum, default_value = "pertinence")]
    pub sort: By,
    /// Chercher à la lettre ce genre de morceau, au lieu de le comprendre. Répétable.
    #[arg(long, value_enum)]
    pub as_words: Vec<Genre>,
}

/// L'ordre des résultats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum By {
    /// Le plus pertinent d'abord.
    Pertinence,
    /// Le plus récent d'abord.
    Date,
}

/// Un genre de morceau.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Genre {
    /// « De Paul ».
    Personne,
    /// « L'an dernier ».
    Epoque,
    /// « Le pdf ».
    Piece,
    /// « Que j'ai envoyé ».
    Sens,
    /// « Dans la corbeille ».
    Dossier,
}

impl SearchArgs {
    /// La demande, telle que l'API la lit.
    pub fn params(&self) -> Params {
        Params {
            query: self.query.join(" "),
            limit: Some(self.limit),
            sort: match self.sort {
                By::Pertinence => Sort::Relevance,
                By::Date => Sort::Date,
            },
            interpret: true,
            as_words: self
                .as_words
                .iter()
                .map(|it| match it {
                    Genre::Personne => KindName::Person,
                    Genre::Epoque => KindName::Period,
                    Genre::Piece => KindName::Attachment,
                    Genre::Sens => KindName::Direction,
                    Genre::Dossier => KindName::Folder,
                })
                .collect(),
            zone: souvenir::zone_here(),
            ..Params::default()
        }
    }
}

/// Point d'entrée de la sous-commande.
///
/// # Errors
///
/// Si le store ou l'index est introuvable, ou si la requête est mal formée.
pub fn run(store_root: Option<&Utf8PathBuf>, args: &SearchArgs) -> Result<()> {
    let root = crate::store_root(store_root)?;
    let store = super::open_reader(Some(&root))?;
    // Sans index, « aucun résultat » serait faux : rien n'a été cherché.
    let (index, _) = open_existing_in(&answering_dir(&store))
        .context("aucun index plein texte utilisable dans ce store — `mail index` le construit")?;
    let searcher = Searcher::open(&index).context("ouverture du chercheur")?;

    let params = args.params();
    let clock = souvenir::clock(params.zone.as_deref(), None).map_err(told)?;
    let started = std::time::Instant::now();
    let (list, _) = souvenir::list(&searcher, &store, &clock, &params).map_err(told)?;
    let from = (args.page as usize - 1).saturating_mul(params.page());
    let page = souvenir::page(&store, &list, from, |to| to.to_string()).map_err(told)?;
    show(&page, args, started.elapsed());
    Ok(())
}

/// La phrase d'un refus de l'API, sans son code.
fn told(error: mailapi::jsonrpc::Error) -> anyhow::Error {
    anyhow::anyhow!(error.message)
}

/// Écrit une page : ce qui a été compris, le compte, puis les lignes.
pub fn show(page: &Recollected, args: &SearchArgs, elapsed: std::time::Duration) {
    if let Some(read) = &page.interpretation
        && !read.applied.is_empty()
    {
        let said: Vec<String> = read
            .applied
            .iter()
            .map(|it| {
                // Un mot ordinaire lu comme un nom ou une époque : la réponse garde les deux lectures.
                let doubt = if it.clear { "" } else { " (peut-être)" };
                format!("{}{doubt}", human::line(&it.sentence()))
            })
            .collect();
        println!("Compris : {}", said.join(" ; "));
        if !read.words.is_empty() {
            println!("Mots    : {}", human::line(&read.words.join(" ")));
        }
    }
    if page.rows.is_empty() {
        let rest = if args.page > 1 { " à cette page" } else { "" };
        println!("aucun résultat{rest}   ({elapsed:.1?})");
        return;
    }
    match (page.total, page.complete) {
        (Some(total), Some(complete)) => {
            let least = if page.total_exact { "" } else { "au moins " };
            println!(
                "{least}{total} résultat(s), dont {complete} avec tout ce qui est demandé — page {}, \
                 en {elapsed:.1?}\n",
                args.page
            );
        }
        // Un démon plus ancien ne compte pas.
        _ => println!("{} résultat(s) en {elapsed:.1?}\n", page.count),
    }
    for it in page.rows.iter().chain(&page.by_meaning) {
        // « ≈ » : trouvé par le sens, pas par les mots ; « ~ » : il manque quelque chose.
        let mark = match it.matched {
            Some(Match::Meaning) => "≈",
            Some(Match::Some) => "~",
            _ => " ",
        };
        let place = it.places.first().map_or("", |it| it.path.as_str());
        // L'identifiant en premier : `mail source --id` le réclame.
        println!(
            "  #{:<6} {mark} {}  {:<32.32}  {}  [{}]",
            it.row.id,
            human::date(it.row.date),
            human::line(it.row.sender()),
            human::line(&it.row.subject),
            human::line(place)
        );
    }
    if page.next.is_some() {
        println!("\nLa suite : --page {}", args.page + 1);
    } else if page.truncated {
        println!("\n(limite atteinte — il y a probablement d'autres résultats)");
    }
}
