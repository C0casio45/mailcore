//! `cargo xtask essai-reel` : couper les vrais programmes au pire moment, et compter.
//!
//! ## Qui est vrai
//!
//! `maild` et `mail` sont ceux de la branche, et `ancien-maild` celui de la version livrée avant la
//! recherche tolérante. Ils indexent, importent, mettent en file les déplacements, tranchent les
//! doutes et disent l'état. Les faux serveurs sont ici, derrière un relais qui retient le dialogue à
//! l'octet voulu.
//!
//! **Le vrai `maild` ne peut pas parler à ces serveurs**, et c'est voulu : il lit le mot de passe dans
//! le trousseau de la machine, et n'accepte que du TLS dont le système reconnaît le certificat. Lui
//! faire envoyer un message demanderait d'écrire une entrée de trousseau et d'installer une autorité,
//! ou d'ouvrir dans le produit une porte réservée à l'essai. Ce qui parle au réseau est donc le
//! [`porteur`], un autre processus qui appelle les mêmes fonctions.
//!
//! ## Qui juge
//!
//! Jamais le porteur. Le compte vient des faux serveurs, et l'état affiché vient des vrais programmes.
//! Chaque coupure prouve d'abord qu'elle est tombée où on la voulait. Et chaque famille est rejouée
//! avec un porteur saboté : si le juge ne dit rien, l'essai échoue.
//!
//! L'arrêt normal est la fin de l'entrée standard, qui mène à `Service::stop` ; le signal n'existe pas
//! sous Windows, et `maild/tests/arret.rs` le couvre sous Linux.

mod driver;
mod porteur;
mod relay;
mod scenes;

use anyhow::{Result, ensure};
use camino::{Utf8Path, Utf8PathBuf};
use clap::ValueEnum;

pub(crate) use porteur::{Role, run as porter};

/// Le compte de l'essai.
const ME: &str = "dominique@essai.invalid";
/// Celui des faux serveurs, qui n'ouvrent que sur cette machine et le temps de l'essai.
const PASSWORD: &str = "mot-de-passe-d-essai";

/// Une règle du produit retirée au porteur, pour voir le juge la réclamer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Sabotage {
    /// Remettre d'office un envoi incertain.
    Rejouer,
    /// Effacer les lignes de la file.
    Oublier,
    /// Refaire une copie au lieu de demander si elle existe.
    Recopier,
    /// Purger la source sans avoir copié.
    PurgerSansCopie,
    /// Ne pas reprendre une relève coupée.
    PasDeReprise,
    /// Mettre en service un index à moitié construit.
    BasculerTropTot,
    /// Ne pas rattraper ce qui est arrivé sous l'ancien programme.
    PasDeRattrapage,
}

/// Une famille d'essais.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Family {
    Envoi,
    Deplacement,
    Releve,
    Index,
    Retour,
}

/// Les programmes, et la place où travailler.
pub(super) struct Tools {
    pub(super) work: Utf8PathBuf,
    pub(super) maild: Utf8PathBuf,
    pub(super) mail: Utf8PathBuf,
    pub(super) former: Utf8PathBuf,
}

/// Ce que le juge reproche. Vide : rien.
#[derive(Default)]
pub(super) struct Verdict(Vec<String>);

impl Verdict {
    pub(super) fn expect(&mut self, held: bool, reproach: impl Into<String>) {
        if !held {
            self.0.push(reproach.into());
        }
    }

    pub(super) fn same<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, got: T, wanted: T) {
        self.expect(
            got == wanted,
            format!("{what} : {got:?}, attendu {wanted:?}"),
        );
    }
}

fn contains(bytes: &[u8], words: &str) -> bool {
    bytes.windows(words.len()).any(|it| it == words.as_bytes())
}

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

pub(crate) fn run(
    dir: &Utf8Path,
    maild: Utf8PathBuf,
    mail: Utf8PathBuf,
    former: Utf8PathBuf,
    only: Option<Family>,
) -> Result<()> {
    for binary in [&maild, &mail, &former] {
        ensure!(binary.is_file(), "{binary} manque");
    }
    let tools = Tools {
        work: driver::fresh(dir)?,
        maild,
        mail,
        former,
    };
    let mut wrong = 0;
    // Le sabotage, et ce que le juge doit en dire.
    type Spoiled = (Sabotage, &'static str);
    let families: [(Family, &[Spoiled]); 5] = [
        (
            Family::Envoi,
            &[
                (Sabotage::Rejouer, "remis au serveur : 2"),
                (Sabotage::Oublier, "absent de la file"),
            ],
        ),
        (
            Family::Deplacement,
            &[
                (Sabotage::Recopier, "copies dans la cible : 2"),
                (Sabotage::PurgerSansCopie, "copies chez le serveur : 0"),
            ],
        ),
        (
            Family::Releve,
            &[(Sabotage::PasDeReprise, "messages dans le dossier")],
        ),
        (
            Family::Index,
            &[(Sabotage::BasculerTropTot, "messages trouvés")],
        ),
        (
            Family::Retour,
            &[(Sabotage::PasDeRattrapage, "arrivés sous l'ancien")],
        ),
    ];
    for (family, spoiled) in families {
        if only.is_some_and(|it| it != family) {
            continue;
        }
        println!("\n== {family:?}");
        let began = std::time::Instant::now();
        let verdict = scenes::play(&tools, family, None)?;
        for reproach in &verdict.0 {
            wrong += 1;
            println!("  FAUX  {reproach}");
        }
        if verdict.0.is_empty() {
            println!("  tenu, en {} s", began.elapsed().as_secs());
        }
        for (sabotage, wanted) in spoiled {
            let verdict = scenes::play(&tools, family, Some(*sabotage))?;
            match verdict.0.iter().find(|it| it.contains(wanted)) {
                Some(reproach) => println!("  contrôle {sabotage:?} : vu — {reproach}"),
                None => {
                    wrong += 1;
                    println!(
                        "  FAUX  contrôle {sabotage:?} : le juge devait dire « {wanted} », il a dit {:?}",
                        verdict.0
                    );
                }
            }
        }
    }
    driver::no_secret_left(&tools)?;
    ensure!(wrong == 0, "{wrong} reproche(s)");
    println!("\nTout tient.");
    Ok(())
}
