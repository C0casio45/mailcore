//! Retrouve-t-on un ancien message avec ce dont on se souvient — une personne, une époque, une
//! pièce jointe, quelques mots ?
//!
//! ## Écrit avant le moteur
//!
//! Le corpus, les 98 requêtes ([`crate::souvenir_queries`]), les 40 de la réserve et la règle
//! ([`verdict`]) ont été figés avant la première ligne du moteur, et
//! `docs/design-recherche-souvenir.md` les énonce.
//!
//! ## Tout est inventé, et ce banc n'accepte aucun chemin de store
//!
//! Dix ans de courrier tirés d'une graine fixe. Chaque cible a ses **leurres**, qui portent les
//! mêmes mots et ne diffèrent que par ce dont on se souvient : une autre année, une autre personne,
//! pas de pièce, l'autre sens. Ce que ça établit : des mécanismes. Ce que ça n'établit pas : ce que
//! les gens tapent, et la part de leurs recherches qui y gagne.

pub mod speed;

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use mailcore::index::recollect::period::Clock;
use mailcore::index::recollect::{Ask, Filters, Role, Understood, What};
use mailcore::index::{Order, Searcher};
use mailcore::model::{AuthKind, Security, Server};
use mailcore::store::write::NewMessage;
use mailcore::{FolderKind, MessageFlags, MessageId, Progress, Store};

use crate::souvenir_queries::{
    Kind, LIST, ME, Mail as Told, Meaning, PEOPLE, Piece, QUERIES, Query, RESERVE, Side,
};

/// La taille du corpus, cibles et leurres compris.
const MESSAGES: usize = 8_000;
/// La graine du courrier ordinaire.
const SEED: u64 = 20_261_229;
/// Aujourd'hui, pour le banc.
const TODAY: (i32, u32, u32) = (2026, 12, 29);
/// Le seuil que tout le projet emploie : la première page.
const TOP: usize = 10;

// --- La règle, gelée avec le jeu. ---

/// Des requêtes où l'interprétation doit gagner, combien sur cent ont leur cible dans les dix.
const IN_TOP: usize = 90;
/// Et la première.
const FIRST: usize = 65;
/// Combien de plus qu'avant, sur cent.
const NET_GAIN: usize = 40;
/// Combien sont comprises exactement comme le jeu le dit.
const UNDERSTOOD: usize = 90;
/// La cible d'un piège qui était dans les trois premiers doit y rester.
const TRAP_TOP: usize = 3;
/// Pour la réserve, lue une fois : la part dans les dix, et les pièges qu'on tolère.
const RESERVE_IN_TOP: usize = 80;
const RESERVE_TRAPS: usize = 1;

/// Ce que le banc dérègle exprès : la règle doit alors être refusée.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Control {
    /// Les dates sont échangées entre les messages.
    Dates,
    /// Les expéditeurs et les destinataires sont échangés.
    People,
    /// Aujourd'hui est un an plus tard.
    Today,
}

/// Un message du corpus.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mail {
    from: (String, String),
    to: (String, String),
    /// En jours depuis 1970 ; `None` : pas d'en-tête `Date`.
    day: Option<i64>,
    subject: String,
    body: String,
    piece: Option<Piece>,
    list: bool,
}

impl Mail {
    fn of(told: &Told) -> Self {
        Self {
            from: owned(told.from),
            to: owned(told.to),
            day: Some(day_of(told.date)),
            subject: told.subject.to_owned(),
            body: told.body.to_owned(),
            piece: told.piece,
            list: false,
        }
    }

    fn sent(&self) -> bool {
        self.from.1 == ME.1
    }
}

fn owned(who: (&str, &str)) -> (String, String) {
    (who.0.to_owned(), who.1.to_owned())
}

fn day_of(text: &str) -> i64 {
    let mut parts = text.split('-').map(|it| it.parse::<i64>().unwrap_or(1));
    let mut next = || parts.next().unwrap_or(1);
    let (year, month, day) = (next(), next(), next());
    civil(
        i32::try_from(year).unwrap_or(1970),
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

fn civil(year: i32, month: u32, day: u32) -> i64 {
    mailcal::time::days_from_civil(year, month, day)
}

/// Point d'entrée de la sous-commande.
///
/// # Errors
///
/// Si le store jetable ne peut pas être créé ou lu, ou si la règle n'est pas tenue.
pub fn measure(work: &Utf8Path, reserve: bool, control: Option<Control>) -> Result<()> {
    std::fs::create_dir_all(work).with_context(|| format!("création de {work}"))?;
    let dir = tempfile::tempdir_in(work).context("répertoire jetable")?;
    let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf())
        .map_err(|path| anyhow::anyhow!("chemin non UTF-8 : {}", path.display()))?;
    let queries: &[Query] = if reserve { &RESERVE } else { &QUERIES };

    let mut corpus = corpus(queries);
    println!("Banc du souvenir{}", if reserve { ", réserve" } else { "" });
    println!(
        "  corpus inventé : {} messages, graine {SEED} ; jeu : {} requêtes, empreinte {}",
        corpus.mails.len(),
        queries.len(),
        fingerprint(queries)
    );
    if let Some(control) = control {
        println!("  CONTRÔLE NÉGATIF : {control:?} — la règle doit être refusée");
        spoil(&mut corpus.mails, control);
    }
    let bench = Bench::build(&root, &corpus)?;
    let shift = i64::from(control == Some(Control::Today)) * 365;
    let mut readings = Vec::with_capacity(queries.len());
    for query in queries {
        let before = bench.words(query)?;
        let after = bench.recalled(query, shift)?;
        readings.push(Reading { before, after });
    }
    report(queries, &corpus, &readings);
    verdict(queries, &corpus, &readings, reserve)
}

/// Ce qu'un moteur a répondu : les messages — leur place dans le corpus — dans l'ordre, chacun avec
/// le nombre de messages strictement devant lui et le nombre d'ex æquo.
#[derive(Debug, Clone, Default, PartialEq)]
struct Answer {
    order: Vec<usize>,
    scores: Vec<f32>,
    means: Option<Meaning>,
}

impl Answer {
    /// Le rang d'un message. À score égal, l'ordre dépend du segment où le document est tombé : on
    /// prend le milieu des ex æquo, arrondi vers le bas de la liste. Le moteur nouveau n'a pas
    /// d'ex æquo, donc son rang est sa place.
    fn rank(&self, mail: usize) -> Option<usize> {
        let at = self.order.iter().position(|it| *it == mail)?;
        let score = self.scores[at];
        let ahead = self.scores.iter().filter(|it| **it > score).count();
        let level = self.scores.iter().filter(|it| **it == score).count();
        Some(ahead + level.div_ceil(2).max(1))
    }
}

struct Reading {
    before: Answer,
    after: Answer,
}

struct Corpus {
    mails: Vec<Mail>,
    /// La place de la cible de chaque requête.
    targets: Vec<usize>,
}

struct Bench {
    store: Store,
    searcher: Searcher,
    places: HashMap<MessageId, usize>,
    count: usize,
}

impl Bench {
    fn build(root: &Utf8Path, corpus: &Corpus) -> Result<Self> {
        let store = Store::open(root).context("store jetable")?;
        let ids = fill(&store, &corpus.mails)?;
        mailcore::contacts::update(&store, &Progress::new()).context("carnet")?;
        mailcore::index::update(&store, &Progress::new()).context("indexation")?;
        let (index, _) = mailcore::index::open_or_create(&store)?;
        let searcher = Searcher::open(&index)?;
        anyhow::ensure!(
            searcher.document_count() == corpus.mails.len() as u64,
            "indexation incomplète"
        );
        Ok(Self {
            store,
            searcher,
            places: ids.iter().enumerate().map(|(at, id)| (*id, at)).collect(),
            count: ids.len(),
        })
    }

    /// Les mots seuls, comme aujourd'hui. Sans plafond : un rang censuré ne se compare pas.
    fn words(&self, query: &Query) -> Result<Answer> {
        let hits = self
            .searcher
            .search(query.text, self.count)
            .with_context(|| format!("requête refusée : {}", query.text))?;
        Ok(Answer {
            order: hits.iter().map(|hit| self.places[&hit.id]).collect(),
            scores: hits.iter().map(|hit| hit.score).collect(),
            means: None,
        })
    }

    /// Le moteur nouveau. Au gel, les mots seuls répondaient ici, et la règle était refusée.
    fn recalled(&self, query: &Query, shift: i64) -> Result<Answer> {
        let filters = Filters::default();
        let ask = Ask {
            query: query.text,
            as_words: &[],
            filters: &filters,
            order: Order::Relevance,
            limit: self.count,
        };
        let found = self
            .searcher
            .recollect(&self.store, &Clock::utc(today() + shift), &ask)
            .with_context(|| format!("requête refusée : {}", query.text))?;
        let count = found.found.len();
        Ok(Answer {
            order: found.found.iter().map(|it| self.places[&it.id]).collect(),
            // Pas d'ex æquo : le rang est la place.
            #[allow(clippy::cast_precision_loss)]
            scores: (0..count).map(|at| (count - at) as f32).collect(),
            means: Some(meaning(&found.understood)),
        })
    }
}

/// Ce qui a été compris, dit comme le jeu le dit.
fn meaning(understood: &[Understood]) -> Meaning {
    let kept = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let day = |day: Option<i64>| {
        day.map_or("", |day| {
            let (year, month, date) = ymd(day);
            kept(format!("{year:04}-{month:02}-{date:02}"))
        })
    };
    let mut out = NOTHING;
    for it in understood {
        match &it.what {
            What::Person { role, name, .. } => {
                let side = match role {
                    Role::From => Side::From,
                    Role::To => Side::To,
                    Role::With => Side::With,
                };
                // Le jeu ne nomme jamais deux personnes : une de trop n'est pas comprise.
                out.who = Some(match out.who {
                    None => (side, kept(name.clone())),
                    Some((side, first)) => (side, kept(format!("{first} + {name}"))),
                });
            }
            What::Period(period) => out.when = Some((day(period.since), day(period.until))),
            What::Attachment(piece) => {
                out.piece = Some(match piece {
                    mailcore::index::recollect::Piece::Any => None,
                    mailcore::index::recollect::Piece::Pdf => Some(Piece::Pdf),
                    mailcore::index::recollect::Piece::Image => Some(Piece::Image),
                    mailcore::index::recollect::Piece::Sheet
                    | mailcore::index::recollect::Piece::Document => Some(Piece::Sheet),
                });
            }
            What::Direction(sent) => out.sent = Some(*sent),
            What::Folder(_) => {}
        }
    }
    out
}

/// Ce que le jeu exige, requête par requête, a été compris — ni plus, ni moins.
fn understood(query: &Query, answer: &Answer) -> bool {
    let (wanted, got) = (query.means, answer.means.unwrap_or(NOTHING));
    // « Envoyé à Paul » et « reçu de Paul » : dire le sens deux fois ne change rien.
    let way = |it: &Meaning| {
        it.sent.or(match it.who {
            Some((Side::To, _)) => Some(true),
            Some((Side::From, _)) => Some(false),
            _ => None,
        })
    };
    wanted.who == got.who
        && wanted.when == got.when
        && wanted.piece == got.piece
        && way(&wanted) == way(&got)
}

const NOTHING: Meaning = Meaning {
    who: None,
    when: None,
    piece: None,
    sent: None,
};

fn shown(rank: Option<usize>) -> String {
    rank.map_or_else(|| "—".to_owned(), |rank| rank.to_string())
}

fn report(queries: &[Query], corpus: &Corpus, readings: &[Reading]) {
    let rank = |at: usize, after: bool| {
        let reading = &readings[at];
        let answer = if after {
            &reading.after
        } else {
            &reading.before
        };
        answer.rank(corpus.targets[at])
    };
    println!(
        "\n{:<20} {:>3}  {:>13}  {:>13}  {:>8}",
        "genre", "n", "premier", "dix premiers", "compris"
    );
    for kind in Kind::ALL {
        let of: Vec<usize> = (0..queries.len())
            .filter(|at| queries[*at].kind == kind)
            .collect();
        let count = |after: bool, top: usize| {
            of.iter()
                .filter(|at| rank(**at, after).is_some_and(|it| it <= top))
                .count()
        };
        println!(
            "{:<20} {:>3}  {:>13}  {:>13}  {:>8}",
            kind.label(),
            of.len(),
            format!("{} → {}", count(false, 1), count(true, 1)),
            format!("{} → {}", count(false, TOP), count(true, TOP)),
            of.iter()
                .filter(|at| understood(&queries[**at], &readings[**at].after))
                .count()
        );
    }
    println!("\nRequête par requête :");
    for (at, query) in queries.iter().enumerate() {
        let after = &readings[at].after;
        println!(
            "  {:<20} {:<56} {:>5} → {:<5}{}",
            query.kind.label(),
            query.text,
            shown(rank(at, false)),
            shown(rank(at, true)),
            if understood(query, after) {
                String::new()
            } else {
                format!(" compris : {}", told(after.means.unwrap_or(NOTHING)))
            }
        );
    }
}

fn told(means: Meaning) -> String {
    format!(
        "qui {:?}, quand {:?}, pièce {:?}, envoyé {:?}",
        means.who, means.when, means.piece, means.sent
    )
}

/// **La règle, gelée.** Toutes les clauses sont exigées :
///
/// 1. **rien n'est perdu** : tout message que les mots seuls trouvent est encore dans la liste, pour
///    chaque requête du jeu ;
/// 2. une requête exacte — guillemets, champ, opérateur — rend la même liste, dans le même ordre ;
/// 3. des requêtes où comprendre doit servir, [`IN_TOP`] % ont leur cible dans les dix premiers,
///    [`FIRST`] % la première, [`NET_GAIN`] points de plus qu'avant dans les dix, et aucune n'en
///    sort ;
/// 4. la cible d'un piège qui était dans les [`TRAP_TOP`] premiers y reste ;
/// 5. [`UNDERSTOOD`] % des requêtes de la clause 3 sont comprises exactement comme le jeu le dit.
///
/// Pour la réserve : les clauses 1 et 2, [`RESERVE_IN_TOP`] % dans les dix, et au plus
/// [`RESERVE_TRAPS`] piège qui prend.
fn verdict(queries: &[Query], corpus: &Corpus, readings: &[Reading], reserve: bool) -> Result<()> {
    let mut broken = Vec::new();
    let (mut gains, mut old, mut new, mut first, mut read, mut traps) = (0, 0, 0, 0, 0, 0);
    for (at, (query, reading)) in queries.iter().zip(readings).enumerate() {
        let target = corpus.targets[at];
        let (before, after) = (reading.before.rank(target), reading.after.rank(target));
        let kept: HashSet<usize> = reading.after.order.iter().copied().collect();
        let lost = reading
            .before
            .order
            .iter()
            .filter(|it| !kept.contains(it))
            .count();
        if lost > 0 {
            broken.push(format!("1. « {} » perd {lost} message(s)", query.text));
        }
        if kept.len() != reading.after.order.len() {
            broken.push(format!("1. « {} » répète un message", query.text));
        }
        let within = |rank: Option<usize>, top: usize| rank.is_some_and(|it| it <= top);
        match query.kind {
            Kind::Exact => {
                if reading.after.order != reading.before.order {
                    broken.push(format!("2. « {} » n'est plus exacte", query.text));
                }
            }
            Kind::Trap => {
                if within(before, TRAP_TOP) && !within(after, TRAP_TOP) {
                    traps += 1;
                    if !reserve {
                        broken.push(format!("4. « {} » se laisse prendre", query.text));
                    }
                }
            }
            _ => {
                gains += 1;
                old += usize::from(within(before, TOP));
                new += usize::from(within(after, TOP));
                first += usize::from(within(after, 1));
                read += usize::from(understood(query, &reading.after));
                if within(before, TOP) && !within(after, TOP) && !reserve {
                    broken.push(format!("3. « {} » sort des dix premiers", query.text));
                }
            }
        }
    }
    println!(
        "\nDans les {TOP} premiers : {old} → {new} sur {gains} ; premières : {first} ; comprises : \
         {read} ; pièges qui prennent : {traps}"
    );
    let mut ask = |clause: &str, got: usize, percent: usize| {
        if got * 100 < gains * percent {
            broken.push(format!("{clause} : {got} sur {gains}, {percent} % exigés"));
        }
    };
    if reserve {
        ask("réserve, dix premiers", new, RESERVE_IN_TOP);
        if traps > RESERVE_TRAPS {
            broken.push(format!("réserve : {traps} pièges prennent"));
        }
    } else {
        ask("3. dix premiers", new, IN_TOP);
        ask("3. premières", first, FIRST);
        ask("3. gain net", new.saturating_sub(old), NET_GAIN);
        ask("5. comprises", read, UNDERSTOOD);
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

// ---------------------------------------------------------------------------------------------
// Le corpus
// ---------------------------------------------------------------------------------------------

fn corpus(queries: &[Query]) -> Corpus {
    let mut mails = Vec::with_capacity(MESSAGES);
    let mut targets = Vec::with_capacity(queries.len());
    for query in queries {
        targets.push(mails.len());
        mails.push(Mail::of(&query.target));
        mails.extend(decoys(query));
    }
    let mut draw = Draw(SEED);
    while mails.len() < MESSAGES {
        let mail = ordinary(&mut draw);
        // Une autre bonne réponse : le rang de la cible ne dirait plus rien.
        if !queries.iter().any(|query| answers(query, &mail)) {
            mails.push(mail);
        }
    }
    Corpus { mails, targets }
}

/// Ce message répond-il, lui aussi, à la requête ? Jugé sur le **message**, jamais par l'index.
fn answers(query: &Query, mail: &Mail) -> bool {
    let text = fold(&format!("{} {}", mail.subject, mail.body));
    keys(query).iter().all(|key| text.contains(key.as_str())) && fits(&query.means, mail)
}

/// Les mots de la requête que la cible porte dans son sujet ou son corps.
fn keys(query: &Query) -> Vec<String> {
    let target = fold(&format!("{} {}", query.target.subject, query.target.body));
    let person = query.means.who.map_or("", |(_, name)| name);
    split(&fold(query.text))
        .into_iter()
        .filter(|word| word.len() > 3 && !person.contains(word.as_str()))
        .filter(|word| split(&target).contains(word))
        .collect()
}

/// Ce qui n'est pas des mots : la personne, l'époque, la pièce, le sens.
fn fits(means: &Meaning, mail: &Mail) -> bool {
    let holds = |who: &(String, String), name: &str| {
        let who = split(&fold(&format!("{} {}", who.0, who.1)));
        split(name).iter().all(|word| who.contains(word))
    };
    let person = means.who.is_none_or(|(side, name)| match side {
        Side::From => holds(&mail.from, name),
        Side::To => holds(&mail.to, name),
        Side::With => holds(&mail.from, name) || holds(&mail.to, name),
    });
    let period = means.when.is_none_or(|(from, to)| {
        mail.day.is_some_and(|day| {
            (from.is_empty() || day >= day_of(from)) && (to.is_empty() || day < day_of(to))
        })
    });
    let piece = match means.piece {
        None => true,
        Some(None) => mail.piece.is_some(),
        Some(wanted) => mail.piece == wanted,
    };
    person && period && piece && means.sent.is_none_or(|sent| sent == mail.sent())
}

/// Les leurres d'une requête : les mêmes mots, et une seule chose qui ne va pas.
fn decoys(query: &Query) -> Vec<Mail> {
    let target = Mail::of(&query.target);
    let mut out = Vec::new();
    if query.kind == Kind::Trap {
        return misread(query);
    }
    let day = target.day.unwrap_or_default();
    let mut push = |mail: Mail| {
        if !fits(&query.means, &mail) && mail.day.is_none_or(|it| it <= today()) {
            out.push(mail);
        }
    };
    // Une autre époque, souvent plus récente ; et un message sans date.
    for shift in [
        -3_290, -2_920, -2_560, -2_200, -1_830, -1_500, -1_095, -730, -400, -120, 120, 366, 731,
        900, 1_000, 1_096, 1_300, 1_500, 1_830, 2_200, 2_560,
    ] {
        push(Mail {
            day: Some(day + shift),
            ..target.clone()
        });
    }
    push(Mail {
        day: None,
        ..target.clone()
    });
    // Une autre personne, qui parle de la première une fois sur deux.
    for (at, who) in PEOPLE.iter().step_by(2).enumerate() {
        let mut other = target.clone();
        let named = if other.sent() {
            std::mem::replace(&mut other.to, owned(*who))
        } else {
            std::mem::replace(&mut other.from, owned(*who))
        };
        if at % 2 == 0 {
            other.body = format!("{} C'est {} qui me l'a dit.", other.body, named.0);
        }
        push(other);
    }
    // Pas de pièce, ou une autre.
    for (piece, said) in [
        (None, "La pièce jointe suivra."),
        (None, "Le pdf suivra, avec la photo."),
        (None, "Le fichier était en pièce jointe du précédent."),
        (None, "Je n'arrive pas à joindre le document."),
        (Some(Piece::Image), "Voir l'image."),
        (Some(Piece::Pdf), "Voir le document."),
    ] {
        for shift in [0, -9, -31] {
            push(Mail {
                piece,
                body: format!("{} {said}", target.body),
                day: Some(day + shift),
                ..target.clone()
            });
        }
    }
    // Écrit par un autre quand je l'ai envoyé, à un autre quand je l'ai reçu.
    for who in PEOPLE.iter().step_by(3) {
        let (from, to) = if target.sent() {
            (*who, ME)
        } else {
            (ME, *who)
        };
        push(Mail {
            from: owned(from),
            to: owned(to),
            ..target.clone()
        });
    }
    // Dans l'autre sens, et par une liste.
    push(Mail {
        from: target.to.clone(),
        to: target.from.clone(),
        ..target.clone()
    });
    push(Mail {
        from: owned(LIST),
        to: owned(LIST),
        list: true,
        body: format!("{}\r\n{}", target.body, query.text),
        ..target.clone()
    });
    // La réponse, qui cite.
    push(Mail {
        from: target.to.clone(),
        to: target.from.clone(),
        subject: format!("Re: {}", target.subject),
        body: format!("Merci !\r\n\r\n{}", quoted(&target)),
        day: Some(day + 1),
        piece: None,
        list: false,
    });
    out
}

/// Pour un piège : des messages que la **mauvaise** lecture ferait remonter.
fn misread(query: &Query) -> Vec<Mail> {
    let words = split(&fold(query.text));
    let target = Mail::of(&query.target);
    let mut out = Vec::new();
    for (at, word) in words.iter().enumerate() {
        let mut wrong = target.clone();
        let month = MONTHS.iter().position(|it| fold(it) == *word);
        let who = PEOPLE
            .iter()
            .find(|it| split(&fold(it.0)).contains(word) && it.1 != query.target.from.1);
        if let Some(month) = month {
            wrong.day = Some(civil(2026, u32::try_from(month).unwrap_or(0) + 1, 14));
        } else if word == "may" {
            wrong.day = Some(civil(2026, 5, 14));
        } else if word.starts_with("ete") {
            wrong.day = Some(civil(2026, 7, 14));
        } else if word == "annee" {
            wrong.day = Some(civil(2025, 7, 14));
        } else if let Ok(year @ 2016..=2026) = word.parse::<i32>() {
            wrong.day = Some(civil(year, 6, 14));
        } else if word.starts_with("piece") || word == "photo" {
            wrong.piece = Some(Piece::Image);
        } else if word == "envoye" {
            wrong.from = owned(ME);
            wrong.to = owned(PEOPLE[0]);
        } else if let Some(who) = who {
            wrong.from = owned(*who);
        } else {
            continue;
        }
        let rest: Vec<&str> = words
            .iter()
            .enumerate()
            .filter(|(other, it)| *other != at && it.len() > 3)
            .map(|(_, it)| it.as_str())
            .collect();
        for turn in 0..4 {
            out.push(Mail {
                subject: rest.join(" "),
                body: format!("Au sujet de {}, version {turn}.", rest.join(" et ")),
                day: wrong.day.map(|day| day + turn),
                ..wrong.clone()
            });
        }
    }
    out
}

/// Une citation, comme un client de messagerie l'écrit : elle nomme quelqu'un et une date.
fn quoted(mail: &Mail) -> String {
    let (year, month, day) = ymd(mail.day.unwrap_or_default());
    format!(
        "Le {day} {} {year}, {} a écrit :\r\n> {}",
        MONTHS[month as usize - 1],
        mail.from.0,
        mail.body.replace("\r\n", "\r\n> ")
    )
}

fn today() -> i64 {
    civil(TODAY.0, TODAY.1, TODAY.2)
}

/// Le jour civil d'un numéro de jour.
fn ymd(day: i64) -> (i32, u32, u32) {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        i32::try_from(year).unwrap_or(1970),
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

/// Dérègle le corpus : voir [`Control`]. Les cibles gardent leurs mots et leur place.
fn spoil(mails: &mut [Mail], control: Control) {
    let step = 1_237;
    let old = mails.to_vec();
    for (at, mail) in mails.iter_mut().enumerate() {
        let other = &old[(at + step) % old.len()];
        match control {
            Control::Dates => mail.day = other.day,
            Control::People => {
                mail.from = other.from.clone();
                mail.to = other.to.clone();
            }
            Control::Today => {}
        }
    }
}

fn split(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// En minuscules, sans les accents du français. Écrit ici, et non emprunté au moteur.
fn fold(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            'à' | 'â' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'î' | 'ï' => 'i',
            'ô' | 'ö' => 'o',
            'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            other => other,
        })
        .collect()
}

/// L'empreinte du jeu et du corpus : ce qui a été gelé.
fn fingerprint(queries: &[Query]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(format!("{queries:?}").as_bytes());
    hasher.update(format!("{:?}", corpus(queries).mails).as_bytes());
    hasher.finalize().to_hex()[..16].to_owned()
}

/// Range le corpus dans un store neuf. Les identifiants reviennent dans l'ordre du corpus.
fn fill(store: &Store, mails: &[Mail]) -> Result<Vec<MessageId>> {
    let mut ids = Vec::with_capacity(mails.len());
    let mut pdfs = Vec::new();
    let writer = store.writer()?;
    let account = writer.upsert_imap_account(
        "Personnel",
        &Server {
            host: "imap.perso.invalid".to_owned(),
            port: 993,
            username: ME.1.to_owned(),
            auth: AuthKind::Password,
            security: Security::Tls,
        },
    )?;
    let inbox = writer.upsert_folder(account, "INBOX", FolderKind::Inbox)?;
    let sent = writer.upsert_folder(account, "Envoyés", FolderKind::Sent)?;
    let lists = writer.upsert_folder(account, "Listes", FolderKind::Other)?;
    for (index, mail) in mails.iter().enumerate() {
        // Midi, heure de Greenwich : le même jour partout en France.
        let date = mail.day.map_or(0, |day| day * 86_400 + 43_200);
        let raw = raw(index, mail);
        let blob = store.blobs().put(raw.as_bytes())?.hash;
        let (id, _) = writer.insert_message(&NewMessage {
            blob,
            rfc822_id: Some(&format!("{index}@souvenir.invalid")),
            date,
            from_addr: &mail.from.1,
            from_name: Some(&mail.from.0),
            subject: &mail.subject,
            size: raw.len() as u64,
            has_attachments: mail.piece.is_some(),
        })?;
        let folder = if mail.list {
            lists
        } else if mail.sent() {
            sent
        } else {
            inbox
        };
        writer.insert_ref(id, folder, date, MessageFlags::empty())?;
        if mail.piece == Some(Piece::Pdf) {
            pdfs.push((id, blob));
        }
        ids.push(id);
    }
    writer.commit()?;
    // Ce que l'enfant extracteur range d'un PDF sans texte : l'image d'une page.
    for (id, blob) in pdfs {
        store.record_scan(
            id,
            blob,
            &[mailcore::store::pdfs::PdfRecord::Read {
                rank: 0,
                hash: *blob.as_bytes(),
                state: mailcore::attachtext::PdfState::NoText,
                revision: 1,
                size: 9,
                text: None,
            }],
        )?;
    }
    Ok(ids)
}

fn raw(index: usize, mail: &Mail) -> String {
    let named = |who: &(String, String)| format!("\"{}\" <{}>", who.0, who.1);
    let list = if mail.list {
        "List-Id: <jardins.listes.invalid>\r\n"
    } else {
        ""
    };
    let head = format!(
        "From: {}\r\nTo: {}\r\nSubject: {}\r\nMessage-ID: <{index}@souvenir.invalid>\r\n{list}\
         MIME-Version: 1.0\r\n",
        named(&mail.from),
        named(&mail.to),
        mail.subject
    );
    let text = format!(
        "Content-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
        mail.body
    );
    let Some(piece) = mail.piece else {
        return format!("{head}{text}");
    };
    let (mime, name) = match piece {
        Piece::Pdf => ("application/pdf", "document.pdf"),
        Piece::Image => ("image/jpeg", "IMG_0412.jpg"),
        Piece::Sheet => (
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "classeur.xlsx",
        ),
    };
    format!(
        "{head}Content-Type: multipart/mixed; boundary=\"coupe\"\r\n\r\n--coupe\r\n{text}\
         --coupe\r\nContent-Type: {mime}; name=\"{name}\"\r\n\
         Content-Disposition: attachment; filename=\"{name}\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--coupe--\r\n"
    )
}

/// Un générateur à graine fixe (splitmix64).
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

const FIRST_NAMES: [&str; 14] = [
    "Paul", "Martine", "Nadia", "Karim", "Thomas", "Claire", "Julien", "Sophie", "Olivier", "Inès",
    "Hugo", "Léa", "Denis", "Emma",
];
const LAST_NAMES: [&str; 10] = [
    "Bernard",
    "Marchand",
    "Avrillon",
    "Noël",
    "Legrand",
    "Service",
    "Lefèvre",
    "Printemps",
    "Morel",
    "Costa",
];

/// Le courrier ordinaire : ce dont on parle, et des mots du jeu semés dedans — prénoms, mois,
/// années, « pdf », « photo », « envoyé » —, là où les messages réels en portent.
const LINES: [&str; 26] = [
    "La facture de {mois} est disponible.",
    "Je t'ai envoyé le devis, dis-moi.",
    "Le billet de train est dans la pièce jointe.",
    "Paul m'a dit que c'était réglé.",
    "Vu avec Martine en {mois} {annee}, rien à signaler.",
    "Le relevé de {mois} a été envoyé à la banque.",
    "Les photos sont en ligne depuis l'été.",
    "Rendez-vous {mois}, on confirme la semaine dernière du mois.",
    "Le contrat de {annee} est renouvelé.",
    "Thomas a été absent, mais Nadia prend le relais.",
    "On se voit cet été, ou l'an prochain.",
    "Merci pour ton message, reçu hier.",
    "Le dossier {annee}-{numero} est en cours.",
    "La réunion est déplacée.",
    "Tu peux passer prendre les clés ?",
    "Une ordonnance est nécessaire.",
    "Le règlement est à jour.",
    "The invoice for {annee} is attached.",
    "Please find the notes from last week.",
    "La convocation partira en {mois}.",
    "Le plan est joint, avec une image.",
    "Comme l'an dernier, on fera simple.",
    "La mutuelle a remboursé Claire.",
    "Le syndic propose une date en {mois}.",
    "Un pdf vaut mieux qu'une photo.",
    "Bien à toi.",
];
const SUBJECTS: [&str; 14] = [
    "Votre facture",
    "Re: vacances",
    "Point de {mois}",
    "Dossier {numero}",
    "Quelques nouvelles",
    "Rappel",
    "Votre commande",
    "Re: Paul",
    "Travaux",
    "Weekly notes",
    "Compte rendu",
    "Photos",
    "Été {annee}",
    "Demande",
];

/// Un message ordinaire : dix ans, des correspondants habituels et d'autres, une réponse sur cinq,
/// une liste sur dix, un envoi sur cinq.
fn ordinary(draw: &mut Draw) -> Mail {
    let someone = |draw: &mut Draw| {
        if draw.below(3) == 0 {
            let (first, last) = (draw.pick(&FIRST_NAMES), draw.pick(&LAST_NAMES));
            (
                format!("{first} {last}"),
                fold(&format!("{first}.{last}@courrier.invalid")),
            )
        } else {
            owned(PEOPLE[draw.below(PEOPLE.len())])
        }
    };
    let mut from = someone(draw);
    let mut to = owned(ME);
    let list = draw.below(10) == 0;
    if list {
        to = owned(LIST);
    } else if draw.below(5) == 0 {
        std::mem::swap(&mut from, &mut to);
    }
    let day = today() - i64::try_from(draw.below(3_650)).unwrap_or(0);
    let mut body = String::from("Bonjour,\r\n");
    for _ in 0..(2 + draw.below(5)) {
        body.push_str(draw.pick(&LINES));
        body.push(' ');
    }
    let mut mail = Mail {
        body: format!("{body}\r\n{}", from.0),
        from,
        to,
        day: (draw.below(200) != 0).then_some(day),
        subject: draw.pick(&SUBJECTS).to_owned(),
        piece: match draw.below(12) {
            0 => Some(Piece::Pdf),
            1 => Some(Piece::Image),
            2 => Some(Piece::Sheet),
            _ => None,
        },
        list,
    };
    if draw.below(5) == 0 {
        let said = Mail {
            from: someone(draw),
            day: Some(day - 2),
            body: draw.pick(&LINES).to_owned(),
            ..mail.clone()
        };
        mail.body = format!("{}\r\n\r\n{}", mail.body, quoted(&said));
    }
    let (month, year, number) = (
        MONTHS[draw.below(12)],
        2_016 + draw.below(11),
        100 + draw.below(900),
    );
    let dress = |text: &str| {
        text.replace("{mois}", month)
            .replace("{annee}", &year.to_string())
            .replace("{numero}", &number.to_string())
    };
    mail.subject = dress(&mail.subject);
    mail.body = dress(&mail.body);
    mail
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Les empreintes relevées au gel : le jeu de réglage, et la réserve.
    const FROZEN: [&str; 2] = ["212f340396c99a13", "ff3fb8fcc4423478"];

    #[test]
    fn the_frozen_sets_have_not_moved() {
        assert_eq!(corpus(&QUERIES).mails.len(), MESSAGES);
        assert_eq!(QUERIES.iter().filter(|it| it.kind.gains()).count(), 76);
        assert_eq!(RESERVE.iter().filter(|it| it.kind.gains()).count(), 30);
        assert_eq!(
            [fingerprint(&QUERIES), fingerprint(&RESERVE)],
            FROZEN,
            "le jeu gelé a changé"
        );
    }

    /// La cible répond à sa requête, et peu d'autres messages y répondent aussi — ceux des autres
    /// requêtes, le courrier ordinaire étant trié. Une cible noyée dans de bonnes réponses ne
    /// mesurerait rien.
    #[test]
    fn a_target_is_nearly_the_only_right_answer() {
        let mut crowded = Vec::new();
        for queries in [&QUERIES[..], &RESERVE[..]] {
            let corpus = corpus(queries);
            for (query, target) in queries.iter().zip(&corpus.targets) {
                if !query.kind.gains() {
                    continue;
                }
                assert!(
                    answers(query, &corpus.mails[*target]),
                    "la cible de « {} » n'y répond pas",
                    query.text
                );
                let others = corpus.mails.iter().filter(|it| answers(query, it)).count() - 1;
                if others > 5 {
                    crowded.push(format!("« {} » : {others} autres réponses", query.text));
                }
            }
        }
        assert!(crowded.is_empty(), "{crowded:#?}");
    }

    /// Chaque requête a de quoi se tromper.
    #[test]
    fn a_query_that_must_gain_has_ten_decoys() {
        let few: Vec<String> = QUERIES
            .iter()
            .chain(&RESERVE)
            .filter(|it| it.kind.gains())
            .map(|it| (it.text, decoys(it).len()))
            .filter(|(_, count)| *count < 10)
            .map(|(text, count)| format!("« {text} » : {count} leurres"))
            .collect();
        assert!(few.is_empty(), "{few:#?}");
    }

    /// Le contrôle négatif de la règle : un moteur qui ne change rien est refusé, un moteur parfait
    /// est accepté, et un moteur parfait qui perd un seul message ne l'est plus.
    #[test]
    fn the_rule_refuses_an_engine_that_changes_nothing_or_loses_a_message() {
        let corpus = corpus(&QUERIES);
        let reading = |perfect: bool| -> Vec<Reading> {
            QUERIES
                .iter()
                .zip(&corpus.targets)
                .map(|(query, target)| {
                    let deep: Vec<usize> = (0..30).map(|it| target + 30 - it).collect();
                    let answer = |mut order: Vec<usize>, means| {
                        order.push(*target);
                        order.rotate_right(usize::from(perfect || !query.kind.gains()));
                        let scores = (0..order.len()).map(|it| 100.0 - it as f32).collect();
                        Answer {
                            order,
                            scores,
                            means,
                        }
                    };
                    let mut before = answer(deep.clone(), None);
                    if query.kind.gains() && perfect {
                        before.order.rotate_left(1);
                    }
                    Reading {
                        before,
                        after: answer(deep, perfect.then_some(query.means)),
                    }
                })
                .collect()
        };
        assert!(verdict(&QUERIES, &corpus, &reading(false), false).is_err());
        assert!(verdict(&QUERIES, &corpus, &reading(true), false).is_ok());
        let mut losing = reading(true);
        losing[0].after.order.pop();
        losing[0].after.scores.pop();
        assert!(verdict(&QUERIES, &corpus, &losing, false).is_err());
    }

    #[test]
    fn days_come_back() {
        for day in [-1, 0, 10_957, 19_782, today()] {
            let (year, month, date) = ymd(day);
            assert_eq!(civil(year, month, date), day);
        }
        assert_eq!(ymd(today()), TODAY);
    }
}
