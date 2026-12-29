//! La recherche par mots tolère-t-elle ce qu'on tape vraiment — accents oubliés, pluriels,
//! conjugaisons — sans rien coûter à qui tape juste ?
//!
//! ## Écrit avant le moteur
//!
//! Le corpus, les 120 requêtes ([`crate::tolerance_queries`]) et la règle ([`verdict`]) ont été
//! figés avant la première ligne du moteur, et `docs/design-recherche-mots.md` les énonce. Un jeu
//! écrit après le moteur ressemble toujours au moteur.
//!
//! ## Tout est inventé, et ce banc n'accepte aucun chemin de store
//!
//! Trois mille messages, français et anglais, tirés d'une graine fixe : les cibles et les pièges du
//! jeu, noyés dans du courrier ordinaire qui parle de factures et de réunions, au singulier comme
//! au pluriel. Ce que ça établit : les **mécanismes**, et l'absence de recul. Ce que ça n'établit
//! pas : la part des recherches réelles qui y gagnent — le corpus réel seul le dirait.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use mailcore::index::Searcher;
use mailcore::store::write::NewMessage;
use mailcore::{FolderKind, MessageFlags, MessageId, Progress, Store};

use crate::tolerance_queries::{Kind, QUERIES, Query};

/// La taille du corpus, cibles et pièges compris.
const MESSAGES: usize = 3_000;

/// La graine du courrier ordinaire.
const SEED: u64 = 20_261_222;

/// Le seuil que tout le projet emploie : la première page.
const TOP: usize = 10;

// --- La règle, gelée avec le jeu. ---

/// Combien des 56 requêtes tolérantes doivent finir dans les dix premiers.
const TOLERANT_IN_TOP: usize = 50;
/// Et combien de plus qu'avant.
const TOLERANT_NET_GAIN: usize = 20;
/// Combien de requêtes tolérantes peuvent laisser leur piège passer devant la cible. Pour les
/// requêtes exactes, c'est zéro.
const TOLERANT_TRAPS: usize = 3;

/// Un message du corpus.
struct Mail {
    from: (String, String),
    subject: String,
    body: String,
}

/// Point d'entrée de la sous-commande.
///
/// `understood` : le bras « après » passe par la recherche qui comprend la demande, dont ce banc est la
/// clause 6 (`docs/design-recherche-souvenir.md`).
///
/// # Errors
///
/// Si le store jetable ne peut pas être créé ou lu, ou si la règle n'est pas tenue.
pub fn measure(work: &Utf8Path, understood: bool) -> Result<()> {
    std::fs::create_dir_all(work).with_context(|| format!("création de {work}"))?;
    let dir = tempfile::tempdir_in(work).context("répertoire jetable")?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| anyhow::anyhow!("chemin non UTF-8 : {}", path.display()))?;

    let mails = corpus();
    println!("Banc de la recherche tolérante");
    println!(
        "  corpus inventé  : {} messages, graine {SEED}",
        mails.len()
    );
    println!(
        "  jeu gelé        : {} requêtes, empreinte {}",
        QUERIES.len(),
        fingerprint()
    );

    let before = Arm::build(&root.join("avant"), &mails, true)?;
    let after = Arm::build(&root.join("apres"), &mails, false)?;
    let (first, second) = (before.read(&mails, false)?, after.read(&mails, understood)?);
    report(&first, &second);
    verdict(&first, &second, &mails)
}

/// Ce que la tolérance coûte : indexation, taille, passage d'un ancien index, latence — sur
/// `messages` messages du même courrier inventé. Chaque bras est refait à chaque tour, l'ordre
/// alterné, et **le premier tour est jeté**.
///
/// # Errors
///
/// Si un store jetable ne peut pas être créé ou lu.
pub fn cost(work: &Utf8Path, messages: usize, rounds: usize) -> Result<()> {
    anyhow::ensure!(rounds >= 2, "au moins deux tours : le premier est jeté");
    std::fs::create_dir_all(work).with_context(|| format!("création de {work}"))?;
    let mails = corpus_of(messages);
    println!(
        "Coût de la recherche tolérante, {} messages inventés, {rounds} tours dont un jeté",
        mails.len()
    );
    const NAMES: [&str; 2] = ["avant", "après"];
    let mut spent: [Vec<Duration>; 2] = Default::default();
    let mut waits: [Vec<Vec<Duration>>; 2] = Default::default();
    for round in 0..rounds {
        let dir = tempfile::tempdir_in(work).context("répertoire jetable")?;
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
            .map_err(|path| anyhow::anyhow!("chemin non UTF-8 : {}", path.display()))?;
        let mut arms = Vec::new();
        for side in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            arms.push((
                side,
                Arm::build(&root.join(NAMES[side]), &mails, side == 0)?,
            ));
        }
        for (side, arm) in &arms {
            spent[*side].push(arm.indexing);
            waits[*side].push(Vec::new());
        }
        for turn in 0..PASSES {
            for query in &QUERIES {
                for step in 0..2 {
                    let (side, arm) = &arms[(turn + step) % 2];
                    let at = Instant::now();
                    arm.searcher.search(query.text, PAGE)?;
                    waits[*side][round].push(at.elapsed());
                }
            }
        }
        if round + 1 == rounds {
            for (side, arm) in &arms {
                println!("  {} : index de {:.2} Mio", NAMES[*side], mib(arm.bytes));
            }
            let former = arms.into_iter().find(|(side, _)| *side == 0);
            if let Some((
                _,
                Arm {
                    store, searcher, ..
                },
            )) = former
            {
                drop(searcher);
                let at = Instant::now();
                let done = mailcore::index::upgrade(&store, &Progress::new())?;
                anyhow::ensure!(done, "l'ancien index n'a pas été refait");
                println!(
                    "  passage de l'ancien au nouveau : {:.0} ms",
                    ms(at.elapsed())
                );
            }
        }
    }
    for side in 0..2 {
        let kept: Vec<String> = spent[side][1..]
            .iter()
            .map(|it| format!("{:.0}", ms(*it)))
            .collect();
        println!("  {} : indexation {} ms", NAMES[side], kept.join(" / "));
        for (round, waits) in waits[side].iter_mut().enumerate().skip(1) {
            waits.sort_unstable();
            println!(
                "    tour {round} : recherche p50 {:.3} ms, p95 {:.3} ms, max {:.3} ms",
                ms(waits[waits.len() / 2]),
                ms(waits[waits.len() * 95 / 100]),
                ms(waits[waits.len() - 1])
            );
        }
    }
    Ok(())
}

/// Combien de fois le jeu est joué par tour, et combien de résultats sont demandés — ce que la
/// coquille demande.
const PASSES: usize = 5;
const PAGE: usize = 200;

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

/// L'empreinte du jeu et du corpus : ce qui a été gelé.
fn fingerprint() -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(format!("{QUERIES:?}").as_bytes());
    for mail in corpus() {
        for part in [&mail.from.0, &mail.from.1, &mail.subject, &mail.body] {
            hasher.update(part.as_bytes());
            hasher.update(b"\0");
        }
    }
    hasher.finalize().to_hex()[..16].to_owned()
}

/// Un store, son index, et ce que les deux ont coûté.
struct Arm {
    store: Store,
    searcher: Searcher,
    ids: Vec<MessageId>,
    indexing: Duration,
    bytes: u64,
}

impl Arm {
    /// `former` : l'index d'avant les champs tolérants, que la recherche interroge comme avant.
    fn build(root: &Utf8Path, mails: &[Mail], former: bool) -> Result<Self> {
        let store = Store::open(root).context("store jetable")?;
        if former {
            mailcore::index::upgrade::create_former_in(&store.former_search_dir())?;
        }
        let ids = fill(&store, mails)?;
        let at = Instant::now();
        let stats = mailcore::index::update(&store, &Progress::new()).context("indexation")?;
        let indexing = at.elapsed();
        anyhow::ensure!(stats.indexed == mails.len() as u64, "indexation incomplète");
        let (index, _) = mailcore::index::open_or_create(&store)?;
        let searcher = Searcher::open(&index)?;
        let bytes = size_of(&mailcore::index::answering_dir(&store))?;
        Ok(Self {
            store,
            searcher,
            ids,
            indexing,
            bytes,
        })
    }

    /// Joue les 120 requêtes.
    fn read(&self, mails: &[Mail], understood: bool) -> Result<Reading> {
        let place: HashMap<MessageId, usize> = self
            .ids
            .iter()
            .enumerate()
            .map(|(index, id)| (*id, index))
            .collect();
        if understood {
            mailcore::contacts::update(&self.store, &Progress::new()).context("carnet")?;
        }
        let mut answers = Vec::with_capacity(QUERIES.len());
        for query in &QUERIES {
            if understood {
                answers.push(self.understood(query.text, &place, mails.len())?);
                continue;
            }
            // Sans plafond : un rang censuré ne se compare pas.
            let hits = self
                .searcher
                .search(query.text, mails.len())
                .with_context(|| format!("requête refusée : {}", query.text))?;
            let scored: Vec<(usize, f32)> = hits
                .iter()
                .filter_map(|hit| Some((*place.get(&hit.id)?, hit.score)))
                .collect();
            answers.push(scored);
        }
        Ok(Reading {
            answers,
            indexing: self.indexing,
            bytes: self.bytes,
            messages: self.store.message_count()?,
        })
    }

    /// La même demande, par la recherche qui comprend. Le score est la place, à rebours.
    #[allow(clippy::cast_precision_loss)]
    fn understood(
        &self,
        query: &str,
        place: &HashMap<MessageId, usize>,
        limit: usize,
    ) -> Result<Vec<(usize, f32)>> {
        use mailcore::index::recollect::{Ask, Filters, period::Clock};
        let ask = Ask {
            query,
            as_words: &[],
            filters: &Filters::default(),
            order: mailcore::index::Order::Relevance,
            limit,
        };
        // Le 29 décembre 2026.
        let clock = Clock::utc(mailcal::time::days_from_civil(2026, 12, 29));
        let found = self.searcher.recollect(&self.store, &clock, &ask)?.found;
        let count = found.len();
        Ok(found
            .iter()
            .enumerate()
            .filter_map(|(at, it)| Some((*place.get(&it.id)?, (count - at) as f32)))
            .collect())
    }
}

/// Ce qu'un bras a répondu : pour chaque requête, les messages — leur place dans le corpus — et
/// leur score.
struct Reading {
    answers: Vec<Vec<(usize, f32)>>,
    indexing: Duration,
    bytes: u64,
    messages: u64,
}

impl Reading {
    /// Le rang d'un message : un de plus que le nombre de messages **strictement** mieux notés. À
    /// score égal, l'ordre dépend du segment où le document est tombé, pas du moteur.
    fn rank(&self, query: usize, mail: usize) -> Option<usize> {
        let answers = &self.answers[query];
        let (_, score) = answers.iter().find(|(found, _)| *found == mail)?;
        Some(1 + answers.iter().filter(|(_, other)| other > score).count())
    }

    /// Le rang de la cible.
    fn target(&self, query: usize) -> Option<usize> {
        self.rank(query, 2 * query)
    }

    /// Le piège passe-t-il devant la cible — ou sort-il sans elle ?
    fn trapped(&self, query: usize) -> bool {
        match (self.target(query), self.rank(query, 2 * query + 1)) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(target), Some(trap)) => trap < target,
        }
    }

    fn in_top(&self, query: usize) -> bool {
        self.target(query).is_some_and(|rank| rank <= TOP)
    }
}

fn shown(rank: Option<usize>) -> String {
    rank.map_or_else(|| "—".to_owned(), |rank| rank.to_string())
}

fn report(before: &Reading, after: &Reading) {
    println!(
        "\n{:<18} {:>3}  {:>13}  {:>13}  {:>13}",
        "genre", "n", "premier", "dix premiers", "piège devant"
    );
    for kind in Kind::ALL {
        let of: Vec<usize> = (0..QUERIES.len())
            .filter(|query| QUERIES[*query].kind == kind)
            .collect();
        let count = |reading: &Reading, wanted: &dyn Fn(&Reading, usize) -> bool| {
            of.iter().filter(|query| wanted(reading, **query)).count()
        };
        let pair = |wanted: &dyn Fn(&Reading, usize) -> bool| {
            format!("{} → {}", count(before, wanted), count(after, wanted))
        };
        println!(
            "{:<18} {:>3}  {:>13}  {:>13}  {:>13}",
            kind.label(),
            of.len(),
            pair(&|reading, query| reading.target(query) == Some(1)),
            pair(&Reading::in_top),
            pair(&Reading::trapped),
        );
    }
    println!("\nRang de la cible, requête par requête, quand il change ou reste mauvais :");
    for (index, query) in QUERIES.iter().enumerate() {
        let (old, new) = (before.target(index), after.target(index));
        if old != new || !after.in_top(index) || after.trapped(index) {
            println!(
                "  {:<16} {:<58} {:>5} → {:<5}{}",
                query.kind.label(),
                query.text,
                shown(old),
                shown(new),
                if after.trapped(index) {
                    " piège devant"
                } else {
                    ""
                }
            );
        }
    }
    for (label, reading) in [("avant", before), ("après", after)] {
        println!(
            "\n{label} : {} messages indexés en {:.0} ms, index de {:.2} Mio",
            reading.messages,
            ms(reading.indexing),
            mib(reading.bytes)
        );
    }
}

/// **La règle, gelée.** Quatre clauses, toutes exigées :
///
/// 1. aucune requête exacte ne perd un rang ;
/// 2. un message qui porte tous les mots tapés, tels quels, passe devant tout message à qui il en
///    manque un — donc, pour un mot seul, le mot exact devant ses variantes ;
/// 3. un piège ne passe jamais devant la cible d'une requête exacte, et devant celle d'au plus
///    [`TOLERANT_TRAPS`] requêtes tolérantes ;
/// 4. des 56 requêtes tolérantes, au moins [`TOLERANT_IN_TOP`] ont leur cible dans les dix
///    premiers, [`TOLERANT_NET_GAIN`] de plus qu'avant, et aucune n'en sort.
fn verdict(before: &Reading, after: &Reading, mails: &[Mail]) -> Result<()> {
    let mut broken = Vec::new();
    let (mut old, mut new, mut traps) = (0, 0, 0);
    for (index, query) in QUERIES.iter().enumerate() {
        if query.kind.is_exact() {
            let lost = match (before.target(index), after.target(index)) {
                (Some(_), None) => true,
                (Some(old), Some(new)) => new > old,
                (None, _) => false,
            };
            if lost {
                broken.push(format!("1. « {} » perd son rang", query.text));
            }
            if after.trapped(index) {
                broken.push(format!("3. « {} » laisse passer son piège", query.text));
            }
        } else {
            old += usize::from(before.in_top(index));
            new += usize::from(after.in_top(index));
            traps += usize::from(after.trapped(index));
            if before.in_top(index) && !after.in_top(index) {
                broken.push(format!("4. « {} » sort des dix premiers", query.text));
            }
        }
        if let Some(count) = misplaced(query, &after.answers[index], mails) {
            broken.push(format!(
                "2. « {} » : {count} message(s) incomplets devant un message qui a tous les mots",
                query.text
            ));
        }
    }
    println!("\nRequêtes tolérantes dans les {TOP} premiers : {old} → {new}, {traps} piège(s)");
    if new < TOLERANT_IN_TOP {
        broken.push(format!("4. {new} dans les dix, {TOLERANT_IN_TOP} exigées"));
    }
    if new < old + TOLERANT_NET_GAIN {
        broken.push(format!(
            "4. gain net de {}, {TOLERANT_NET_GAIN} exigé",
            new.saturating_sub(old)
        ));
    }
    if traps > TOLERANT_TRAPS {
        broken.push(format!("3. {traps} pièges devant, {TOLERANT_TRAPS} permis"));
    }
    if broken.is_empty() {
        println!("Règle tenue.");
        return Ok(());
    }
    for line in &broken {
        println!("  ✗ {line}");
    }
    anyhow::bail!("règle non tenue : {} manquement(s)", broken.len())
}

/// La clause 2, vérifiée sur le **texte** des messages et non par l'index : combien de messages
/// incomplets sont mieux notés qu'un message complet. `None` si aucun, ou si la requête n'est pas
/// faite que de mots simples — une phrase ordinaire a des mots-outils, et la règle n'en dit rien.
fn misplaced(query: &Query, answers: &[(usize, f32)], mails: &[Mail]) -> Option<usize> {
    let plain = query
        .text
        .chars()
        .all(|c| c.is_alphabetic() || c.is_whitespace());
    if !plain || query.kind == Kind::Sentence {
        return None;
    }
    let wanted: Vec<String> = split(query.text).collect();
    let complete = |mail: usize| {
        let words = &mails[mail];
        let present: HashSet<String> = split(&words.subject)
            .chain(split(&words.body))
            .chain(split(&words.from.0))
            .chain(split(&words.from.1))
            .collect();
        wanted.iter().all(|word| present.contains(word))
    };
    let lowest = answers
        .iter()
        .filter(|(mail, _)| complete(*mail))
        .map(|(_, score)| *score)
        .fold(f32::INFINITY, f32::min);
    let count = answers
        .iter()
        .filter(|(mail, score)| *score > lowest && !complete(*mail))
        .count();
    (count > 0).then_some(count)
}

fn split(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

fn size_of(dir: &Utf8Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir).with_context(|| format!("lecture de {dir}"))? {
        total += entry?.metadata()?.len();
    }
    Ok(total)
}

/// Range le corpus dans un store neuf. Les identifiants reviennent dans l'ordre du corpus.
fn fill(store: &Store, mails: &[Mail]) -> Result<Vec<MessageId>> {
    let writer = store.writer()?;
    let account = writer.upsert_account("import", "banc")?;
    let folder = writer.upsert_folder(account, "INBOX", FolderKind::Inbox)?;
    let mut ids = Vec::with_capacity(mails.len());
    for (index, mail) in mails.iter().enumerate() {
        let (name, address) = &mail.from;
        let raw = format!(
            "From: {name} <{address}>\r\nTo: moi@exemple.invalid\r\nSubject: {}\r\n\
             Message-ID: <{index}@banc.invalid>\r\nMIME-Version: 1.0\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
            mail.subject, mail.body
        );
        let blob = store.blobs().put(raw.as_bytes())?.hash;
        let date = 1_760_000_000 + i64::try_from(index)? * 600;
        let (id, _) = writer.insert_message(&NewMessage {
            blob,
            rfc822_id: Some(&format!("{index}@banc.invalid")),
            date,
            from_addr: address,
            from_name: Some(name),
            subject: &mail.subject,
            size: raw.len() as u64,
            has_attachments: false,
        })?;
        writer.insert_ref(id, folder, date, MessageFlags::empty())?;
        ids.push(id);
    }
    writer.commit()?;
    Ok(ids)
}

/// Le corpus : la cible et le piège de la requête `n` sont aux places `2n` et `2n + 1`, le courrier
/// ordinaire derrière.
fn corpus() -> Vec<Mail> {
    corpus_of(MESSAGES)
}

fn corpus_of(messages: usize) -> Vec<Mail> {
    let owned = |from: (&str, &str), (subject, body): (&str, &str)| Mail {
        from: (from.0.to_owned(), from.1.to_owned()),
        subject: subject.to_owned(),
        body: body.to_owned(),
    };
    let mut mails = Vec::with_capacity(messages);
    for query in &QUERIES {
        mails.push(owned(query.from, query.target));
        mails.push(owned(("Lettre", "lettre@diffusion.invalid"), query.trap));
    }
    let mut draw = Draw(SEED);
    while mails.len() < messages {
        mails.push(ordinary(&mut draw));
    }
    mails
}

/// Un générateur à graine fixe (splitmix64) : le même corpus partout, sans dépendance.
struct Draw(u64);

impl Draw {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % bound as u64).unwrap_or(0)
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

const PEOPLE: [&str; 24] = [
    "Alice Bernier",
    "Bruno Castel",
    "Camille Dorval",
    "Denis Evrard",
    "Elsa Fournier",
    "Fabien Guérin",
    "Gaëlle Huet",
    "Henri Jourdan",
    "Inès Klein",
    "Julien Lacroix",
    "Karine Meunier",
    "Laurent Noblet",
    "Mélanie Ozanne",
    "Nicolas Payet",
    "Olivia Quentin",
    "Pierre Rivière",
    "Quitterie Sabatier",
    "Romain Thibault",
    "Sarah Urbain",
    "Thomas Valois",
    "James Whitfield",
    "Emma Yardley",
    "Oliver Stone",
    "Hannah Reed",
];

/// Les sujets ordinaires. Des mots du jeu y sont, seuls et souvent au pluriel : c'est ce qui noie
/// une requête de deux mots. Aucun ne porte tous les mots d'une requête — un test le vérifie.
const TOPICS: [(&str, &[&str]); 16] = [
    (
        "Votre facture de {mois}",
        &[
            "La facture de {mois} est disponible dans votre espace client.",
            "Le montant sera débité le {jour}.",
            "Vos factures sont conservées pendant dix ans.",
        ],
    ),
    (
        "Réunion d'équipe du {jour}",
        &[
            "La réunion est déplacée à {heure}.",
            "Chacun présente ses sujets en cinq minutes.",
            "Le compte rendu suivra dans la journée.",
        ],
    ),
    (
        "Confirmation de commande",
        &[
            "Votre commande est confirmée et part {jour}.",
            "Vous recevrez un message dès l'envoi du colis.",
            "Les retours sont gratuits pendant trente jours.",
        ],
    ),
    (
        "Contrat et avenant",
        &[
            "Le contrat est joint, merci de le relire avant {jour}.",
            "Deux points restent à préciser dans le contrat.",
            "Le service juridique a donné son accord.",
        ],
    ),
    (
        "Photos du week-end",
        &[
            "Les photos du week-end sont en ligne.",
            "Il y a une photo de groupe à la fin.",
            "Dis-moi lesquelles tu veux garder.",
        ],
    ),
    (
        "Votre train de {jour}",
        &[
            "Votre billet est disponible dans l'application.",
            "Présentez votre billet au contrôle.",
            "Les billets sont échangeables jusqu'à la veille.",
        ],
    ),
    (
        "Point sur le projet",
        &[
            "Le projet avance comme prévu pour {mois}.",
            "Il reste trois tickets ouverts sur la nouvelle version.",
            "On en reparle {jour} à {heure}.",
        ],
    ),
    (
        "Les informations de {mois}",
        &[
            "Voici les nouvelles de {mois} dans votre région.",
            "Le jardin partagé reprend ses activités.",
            "Une pièce de théâtre amateur sera donnée {jour}.",
        ],
    ),
    (
        "Rendez-vous de {jour}",
        &[
            "Votre rendez-vous est confirmé pour {jour} à {heure}.",
            "Merci d'arriver dix minutes avant.",
            "Pour changer la date, répondez à ce message.",
        ],
    ),
    (
        "Votre compte client",
        &[
            "Une connexion à votre compte a eu lieu {jour}.",
            "Si c'était vous, il n'y a rien à faire.",
            "Votre dossier est à jour dans votre espace.",
        ],
    ),
    (
        "Weekly report",
        &[
            "The weekly report is ready for you.",
            "Sales are up compared with last month.",
            "Let me know if you have any question before {jour}.",
        ],
    ),
    (
        "Meeting moved",
        &[
            "The meeting is moved to another room.",
            "Please review the notes before we start.",
            "The label on the door is wrong, use the second one.",
        ],
    ),
    (
        "Your order has shipped",
        &[
            "Your order has shipped and should arrive soon.",
            "You can track your parcel from your account.",
            "Returns are free for thirty days.",
        ],
    ),
    (
        "Re: ce soir",
        &[
            "D'accord pour ce soir, je passe vers {heure}.",
            "Tu peux prendre du pain en route ?",
            "Les enfants dorment chez leur grand-mère.",
        ],
    ),
    (
        "Offre de {mois}",
        &[
            "Profitez de nos offres jusqu'au {jour}.",
            "La livraison est offerte sur tout le site.",
            "L'eau et l'énergie coûtent moins cher la nuit.",
        ],
    ),
    (
        "Lettre de l'association",
        &[
            "L'association vous remercie pour votre soutien.",
            "Les cotisations sont à régler avant {jour}.",
            "Un concert gratuit clôt la saison.",
        ],
    ),
];

const CLOSINGS: [&str; 6] = [
    "Bonne journée à vous, et à très bientôt pour la suite.",
    "Cordialement,\r\nLe service client\r\nCe message est envoyé automatiquement, merci de ne pas y répondre.",
    "Merci et bonne soirée.",
    "Best regards, and thank you for your time.",
    "Vous recevez ce message parce que vous êtes inscrit sur notre liste. Pour ne plus le recevoir, suivez le lien en bas de la page.",
    "À demain !",
];

const MONTHS: [&str; 12] = [
    "janvier",
    "février",
    "mars",
    "avril",
    "mai",
    "juin",
    "juillet",
    "août",
    "septembre",
    "octobre",
    "novembre",
    "décembre",
];
const DAYS: [&str; 7] = [
    "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi", "dimanche",
];
const HOURS: [&str; 6] = ["9 h", "10 h 30", "14 h", "15 h 30", "17 h", "18 h 45"];

/// Un message ordinaire.
fn ordinary(draw: &mut Draw) -> Mail {
    let name = draw.pick(&PEOPLE);
    let (subject, sentences) = TOPICS[draw.below(TOPICS.len())];
    let mut body = String::from("Bonjour,\r\n");
    for _ in 0..(2 + draw.below(5)) {
        // Une phrase sur quatre vient d'un autre sujet : le courrier réel mélange.
        let from = if draw.below(4) == 0 {
            TOPICS[draw.below(TOPICS.len())].1
        } else {
            sentences
        };
        body.push_str(draw.pick(from));
        body.push(' ');
    }
    body.push_str("\r\n");
    body.push_str(draw.pick(&CLOSINGS));
    body.push_str(&format!(
        "\r\n{name}\r\nNuméro client {}\r\n",
        10_000 + draw.below(90_000)
    ));
    let mut dress = |text: &str| {
        text.replace("{mois}", draw.pick(&MONTHS))
            .replace("{jour}", draw.pick(&DAYS))
            .replace("{heure}", draw.pick(&HOURS))
    };
    let (subject, body) = (dress(subject), dress(&body));
    Mail {
        from: (
            name.to_owned(),
            format!(
                "{}@courrier.invalid",
                name.split(' ').next().unwrap_or("x").to_lowercase()
            ),
        ),
        subject,
        body,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_frozen_set_has_not_moved() {
        assert_eq!(corpus().len(), MESSAGES);
        assert_eq!(QUERIES.iter().filter(|q| q.kind.is_exact()).count(), 64);
        assert_eq!(fingerprint(), FROZEN, "le jeu gelé a changé");
    }

    /// L'empreinte relevée au gel.
    const FROZEN: &str = "ddbcfe3c95a52f46";

    #[test]
    fn no_ordinary_message_answers_a_query_word_for_word() {
        // Sans quoi la cible ne serait qu'une bonne réponse parmi d'autres, et son rang ne dirait
        // rien. **Une exception, vue après le gel** : une phrase ordinaire parle d'un concert, une
        // autre d'un billet. Le jeu reste tel quel, et cette requête compte comme ratée.
        let mails = corpus();
        for query in QUERIES.iter().filter(|q| q.text != "billet concert") {
            let wanted: Vec<String> = split(query.text).collect();
            for mail in &mails[2 * QUERIES.len()..] {
                let text = format!("{} {} {}", mail.from.0, mail.subject, mail.body);
                let present: HashSet<String> = split(&text).collect();
                assert!(
                    !wanted.iter().all(|word| present.contains(word)),
                    "« {} » : {text}",
                    query.text
                );
            }
        }
    }

    #[test]
    fn an_engine_that_changes_nothing_is_refused() {
        // Le contrôle négatif de la règle : deux relevés identiques ne la tiennent pas.
        let still = || Reading {
            answers: (0..QUERIES.len())
                .map(|query| {
                    if QUERIES[query].kind.is_exact() {
                        vec![(2 * query, 2.0), (2 * query + 1, 1.0)]
                    } else {
                        Vec::new()
                    }
                })
                .collect(),
            indexing: Duration::ZERO,
            bytes: 0,
            messages: 0,
        };
        assert!(verdict(&still(), &still(), &corpus()).is_err());

        // Et un moteur parfait la tient, sauf s'il dégrade une seule requête exacte.
        let perfect = || {
            let mut reading = still();
            for (query, answers) in reading.answers.iter_mut().enumerate() {
                *answers = vec![(2 * query, 2.0)];
            }
            reading
        };
        assert!(verdict(&still(), &perfect(), &corpus()).is_ok());
        let mut worse = perfect();
        worse.answers[0].push((500, 3.0));
        assert!(verdict(&still(), &worse, &corpus()).is_err());
    }
}
