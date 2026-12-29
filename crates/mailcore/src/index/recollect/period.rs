//! « L'an dernier », « en mars », « il y a deux ans » : des jours.
//!
//! Aucune horloge n'est lue ici : aujourd'hui et le décalage du fuseau sont donnés par [`Clock`].
//! `docs/design-recherche-souvenir.md`, § 2.2, dit ce que chaque tournure désigne.

use std::sync::Arc;

use mailcal::time::{days_from_civil, days_in_month};

/// Un jour, compté depuis le 1ᵉʳ janvier 1970.
pub type Day = i64;

/// Aujourd'hui, et de quoi savoir quand un jour commence chez l'utilisateur.
#[derive(Clone)]
pub struct Clock {
    today: Day,
    /// Le décalage à l'est de Greenwich, en secondes, au début d'un jour : il dépend du jour, à
    /// cause de l'heure d'été.
    offset: Arc<dyn Fn(Day) -> i64 + Send + Sync>,
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clock").finish_non_exhaustive()
    }
}

impl Clock {
    /// Une horloge arrêtée sur `today`.
    pub fn new(today: Day, offset: impl Fn(Day) -> i64 + Send + Sync + 'static) -> Self {
        Self {
            today,
            offset: Arc::new(offset),
        }
    }

    /// Sans fuseau : les jours de Greenwich.
    #[must_use]
    pub fn utc(today: Day) -> Self {
        Self::new(today, |_| 0)
    }

    /// Le jour où l'on demande.
    #[must_use]
    pub const fn today(&self) -> Day {
        self.today
    }

    /// L'instant où ce jour commence, en secondes Unix.
    #[must_use]
    pub fn start(&self, day: Day) -> i64 {
        day.saturating_mul(86_400)
            .saturating_sub((self.offset)(day))
    }
}

/// Des jours, fin exclue. Une borne absente n'est pas bornée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    /// Le premier jour.
    pub since: Option<Day>,
    /// Le lendemain du dernier.
    pub until: Option<Day>,
}

impl Period {
    const fn new(since: Day, until: Day) -> Self {
        Self {
            since: Some(since),
            until: Some(until),
        }
    }

    /// Un peu plus large : la mémoire des dates est mauvaise, et d'autant plus que la période est
    /// longue.
    pub(super) fn widened(self) -> Self {
        let margin = match (self.since, self.until) {
            (Some(since), Some(until)) => match until - since {
                ..=2 => 3,
                3..=8 => 7,
                9..=45 => 31,
                _ => 92,
            },
            _ => 31,
        };
        Self {
            since: self.since.map(|day| day - margin),
            until: self.until.map(|day| day + margin),
        }
    }
}

/// À quel point une tournure est une date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Weight {
    /// Un mot ordinaire, sauf si une préposition dit le contraire : « may », « fall ».
    Weak,
    /// Une date ou autre chose : « mars », « 2024 ».
    Doubtful,
    Clear,
}

/// Une date lue au début d'une suite de mots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Atom {
    /// Combien de mots elle prend.
    len: usize,
    period: Period,
    weight: Weight,
    /// L'année n'est pas dite : on a pris la plus récente.
    yearless: bool,
}

/// Une période lue au début de `words`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Read {
    /// Combien de mots elle prend, préposition comprise.
    pub(super) len: usize,
    pub(super) period: Period,
    /// Faux pour « mars » ou « 2024 » tout seuls.
    pub(super) clear: bool,
}

/// L'année, le mois et le jour d'un numéro de jour. L'inverse de [`days_from_civil`].
#[must_use]
pub fn civil(day: Day) -> (i32, u32, u32) {
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let date = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        i32::try_from(year).unwrap_or(1970),
        u32::try_from(month).unwrap_or(1),
        u32::try_from(date).unwrap_or(1),
    )
}

/// Le même jour, `months` mois plus tard ; le dernier du mois s'il n'existe pas.
fn shift(day: Day, months: i32) -> Day {
    let (year, month, date) = civil(day);
    let at = year * 12 + i32::try_from(month).unwrap_or(1) - 1 + months;
    let (year, month) = (
        at.div_euclid(12),
        u32::try_from(at.rem_euclid(12)).unwrap_or(0) + 1,
    );
    days_from_civil(year, month, date.min(days_in_month(year, month)))
}

fn year(year: i32) -> Period {
    Period::new(days_from_civil(year, 1, 1), days_from_civil(year + 1, 1, 1))
}

fn month(year: i32, month: u32) -> Period {
    let first = days_from_civil(year, month, 1);
    Period::new(first, shift(first, 1))
}

/// Ce qui revient chaque année.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Yearly {
    Month(u32),
    /// Le début, le milieu ou la fin d'un mois.
    Part(Third, u32),
    Date(u32, u32),
    Spring,
    Summer,
    Autumn,
    /// Désigné par l'année où il finit.
    Winter,
    Christmas,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Third {
    Early,
    Middle,
    Late,
}

impl Yearly {
    fn of(self, at: i32) -> Period {
        let day = |month, date| days_from_civil(at, month, date);
        match self {
            Self::Month(it) => month(at, it),
            Self::Part(third, it) => {
                let first = day(it, 1);
                match third {
                    Third::Early => Period::new(first, first + 15),
                    Third::Middle => Period::new(first + 7, first + 22),
                    Third::Late => Period::new(first + 15, shift(first, 1)),
                }
            }
            Self::Date(month, date) => {
                let day = day(month, date.min(days_in_month(at, month)));
                Period::new(day, day + 1)
            }
            Self::Spring => Period::new(day(3, 1), day(6, 22)),
            Self::Summer => Period::new(day(6, 1), day(9, 23)),
            Self::Autumn => Period::new(day(9, 1), day(12, 22)),
            Self::Winter => Period::new(days_from_civil(at - 1, 12, 1), day(3, 21)),
            Self::Christmas => Period::new(day(12, 1), days_from_civil(at + 1, 1, 7)),
        }
    }

    /// Quand l'année est dite. « Hiver 2023 » prend les deux hivers qui touchent 2023.
    fn named(self, at: i32) -> Period {
        match self {
            Self::Winter => Period {
                since: self.of(at).since,
                until: self.of(at + 1).until,
            },
            _ => self.of(at),
        }
    }

    /// Le plus récent déjà commencé, ou déjà fini.
    fn latest(self, today: Day, finished: bool) -> Period {
        let (now, _, _) = civil(today);
        (0..4)
            .map(|back| self.of(now + 1 - back))
            .find(|it| {
                if finished {
                    it.until.is_some_and(|until| until <= today)
                } else {
                    it.since.is_some_and(|since| since <= today)
                }
            })
            .unwrap_or_else(|| self.of(now - 1))
    }
}

/// Le mois, et s'il se dit en français et en toutes lettres.
fn month_named(word: &str) -> Option<(u32, Weight)> {
    let number = match word {
        "janvier" => 1,
        "fevrier" => 2,
        "mars" => 3,
        "avril" => 4,
        "mai" => 5,
        "juin" => 6,
        "juillet" => 7,
        "aout" => 8,
        "septembre" => 9,
        "octobre" => 10,
        "novembre" => 11,
        "decembre" => 12,
        _ => {
            // Des mots anglais, dont « may » et « march », et les abréviations.
            let number = match word {
                "january" | "janv" | "jan" => 1,
                "february" | "fevr" | "fev" | "feb" => 2,
                "march" => 3,
                "april" | "avr" | "apr" => 4,
                "may" => 5,
                "june" | "jun" => 6,
                "july" | "juil" | "jul" => 7,
                "august" | "aug" => 8,
                "september" | "sept" | "sep" => 9,
                "october" | "oct" => 10,
                "november" | "nov" => 11,
                "december" | "dec" => 12,
                _ => return None,
            };
            return Some((number, Weight::Weak));
        }
    };
    Some((number, Weight::Doubtful))
}

/// Vrai pour un nom de mois ou de saison : jamais une personne à lui tout seul.
pub(super) fn is_calendar_word(word: &str) -> bool {
    month_named(word).is_some() || season(word).is_some()
}

fn season(word: &str) -> Option<(Yearly, Weight)> {
    Some(match word {
        "printemps" => (Yearly::Spring, Weight::Doubtful),
        "ete" => (Yearly::Summer, Weight::Doubtful),
        "automne" => (Yearly::Autumn, Weight::Doubtful),
        "hiver" => (Yearly::Winter, Weight::Doubtful),
        "noel" => (Yearly::Christmas, Weight::Doubtful),
        "spring" => (Yearly::Spring, Weight::Weak),
        "summer" => (Yearly::Summer, Weight::Doubtful),
        "autumn" => (Yearly::Autumn, Weight::Doubtful),
        "fall" => (Yearly::Autumn, Weight::Weak),
        "winter" => (Yearly::Winter, Weight::Doubtful),
        "christmas" | "xmas" => (Yearly::Christmas, Weight::Doubtful),
        _ => return None,
    })
}

fn is_last(word: &str) -> bool {
    matches!(word, "dernier" | "derniere" | "passe" | "passee")
}

/// Une année passée ou en cours, écrite en quatre chiffres.
fn year_named(word: &str, today: Day) -> Option<i32> {
    if word.len() != 4 {
        return None;
    }
    let at: i32 = word.parse().ok()?;
    (1980..=civil(today).0).contains(&at).then_some(at)
}

/// Un nombre, en chiffres ou en lettres, jusqu'à 99.
fn number(word: &str) -> Option<i32> {
    if let Ok(it) = word.parse::<i32>() {
        return (1..=99).contains(&it).then_some(it);
    }
    Some(match word {
        "un" | "une" | "one" | "a" | "an" => 1,
        "deux" | "two" => 2,
        "trois" | "three" => 3,
        "quatre" | "four" => 4,
        "cinq" | "five" => 5,
        "six" => 6,
        "sept" | "seven" => 7,
        "huit" | "eight" => 8,
        "neuf" | "nine" => 9,
        "dix" | "ten" => 10,
        "douze" | "twelve" => 12,
        "quinze" => 15,
        "vingt" | "twenty" => 20,
        "trente" | "thirty" => 30,
        _ => return None,
    })
}

/// « Il y a N … ».
fn ago(count: i32, unit: &str, today: Day) -> Option<Period> {
    let around = |day: Day, before: i64, after: i64| Period::new(day - before, day + after + 1);
    Some(match unit {
        "an" | "ans" | "annee" | "annees" | "year" | "years" => {
            let then = shift(today, -12 * count);
            let whole = year(civil(then).0);
            Period {
                since: whole.since.min(Some(shift(then, -6))),
                until: whole.until.max(Some(shift(then, 6))),
            }
        }
        "mois" | "month" | "months" => {
            let then = shift(today, -count);
            let (at, number, _) = civil(then);
            let (whole, near) = (month(at, number), around(then, 15, 15));
            Period {
                since: whole.since.min(near.since),
                until: whole.until.max(near.until),
            }
        }
        "semaine" | "semaines" | "week" | "weeks" => around(today - 7 * i64::from(count), 4, 4),
        "jour" | "jours" | "day" | "days" => {
            let margin = if count < 7 { 1 } else { 3 };
            around(today - i64::from(count), margin, margin)
        }
        _ => return None,
    })
}

/// « La semaine dernière », « cette année ».
fn around_now(unit: &str, last: bool, today: Day) -> Option<Period> {
    let back = i32::from(last);
    Some(match unit {
        "semaine" | "week" => {
            // Le 1ᵉʳ janvier 1970 était un jeudi.
            let monday = today - (today + 3).rem_euclid(7) - 7 * i64::from(back);
            Period::new(monday, monday + 7)
        }
        "mois" | "month" => {
            let (at, number, _) = civil(shift(today, -back));
            month(at, number)
        }
        "an" | "annee" | "year" => year(civil(today).0 - back),
        _ => return None,
    })
}

/// `2021-05-03`, `03/05/2021`, `2021-05`, `05/2021` : les séparateurs sont devenus des tirets.
fn numeric(word: &str) -> Option<Period> {
    let parts: Vec<&str> = word.split('-').collect();
    let value = |at: usize| parts[at].parse::<u32>().ok();
    let long = |at: usize| parts[at].len() == 4;
    let short = |at: usize| parts[at].len() <= 2;
    let (at, number, date) = match parts.len() {
        2 if long(0) && parts[1].len() == 2 => (value(0)?, value(1)?, None),
        2 if long(1) && short(0) => (value(1)?, value(0)?, None),
        3 if long(0) && short(1) && short(2) => (value(0)?, value(1)?, Some(value(2)?)),
        3 if long(2) && short(0) && short(1) => (value(2)?, value(1)?, Some(value(0)?)),
        _ => return None,
    };
    let at = i32::try_from(at).ok()?;
    if !(1980..=2200).contains(&at) || !(1..=12).contains(&number) {
        return None;
    }
    match date {
        None => Some(month(at, number)),
        Some(date) if (1..=days_in_month(at, number)).contains(&date) => {
            let day = days_from_civil(at, number, date);
            Some(Period::new(day, day + 1))
        }
        Some(_) => None,
    }
}

fn atom(words: &[&str], today: Day) -> Option<Atom> {
    let clear = |len: usize, period: Period| {
        Some(Atom {
            len,
            period,
            weight: Weight::Clear,
            yearless: false,
        })
    };
    let day = |back: i64| Period::new(today - back, today - back + 1);
    match words {
        ["avant-hier", ..] => return clear(1, day(2)),
        ["avant", "hier", ..] => return clear(2, day(2)),
        ["hier" | "yesterday", ..] => return clear(1, day(1)),
        ["aujourd", "hui", ..] => return clear(2, day(0)),
        ["today", ..] => return clear(1, day(0)),
        ["il", "y", "a", count, unit, ..] => return clear(5, ago(number(count)?, unit, today)?),
        [count, unit, "ago", ..] => return clear(3, ago(number(count)?, unit, today)?),
        ["ces", "derniers" | "dernieres", unit, ..] => {
            let back = match *unit {
                "jours" => 10,
                "semaines" => 45,
                "mois" => 186,
                "annees" => 1_096,
                _ => return None,
            };
            let since = Some(today - back);
            return clear(3, Period { since, until: None });
        }
        ["last", unit @ ("week" | "month" | "year"), ..] => {
            return clear(2, around_now(unit, true, today)?);
        }
        ["this", unit @ ("week" | "month" | "year"), ..] => {
            return clear(2, around_now(unit, false, today)?);
        }
        ["cette", unit @ ("semaine" | "annee"), ..] | ["ce", unit @ "mois", ..] => {
            return clear(2, around_now(unit, false, today)?);
        }
        ["ce", "mois-ci", ..] => return clear(2, around_now("mois", false, today)?),
        ["cette", "semaine-ci", ..] => return clear(2, around_now("semaine", false, today)?),
        [unit @ ("semaine" | "mois" | "an" | "annee"), last, ..] if is_last(last) => {
            return clear(2, around_now(unit, true, today)?);
        }
        ["an" | "annee", at, ..] => return clear(2, year(year_named(at, today)?)),
        _ => {}
    }
    // Un article devant, ou un démonstratif : « l'an dernier », « cet été », « le 3 mai ».
    match words {
        ["l" | "le" | "la" | "the", rest @ ..] => {
            return atom(rest, today).map(|it| Atom {
                len: it.len + 1,
                ..it
            });
        }
        ["cet" | "ce" | "this" | "last", rest @ ..] => {
            let it = yearly(rest, today)?;
            let (yearly, len) = (it.0, it.1);
            return Some(Atom {
                len: len + 1,
                period: yearly.latest(today, words[0] == "last"),
                weight: Weight::Clear,
                yearless: true,
            });
        }
        _ => {}
    }
    if let Some((yearly, len, weight)) = yearly(words, today) {
        return Some(match words.get(len) {
            Some(last) if is_last(last) => Atom {
                len: len + 1,
                period: yearly.latest(today, true),
                weight: Weight::Clear,
                yearless: true,
            },
            next => match next.and_then(|it| year_named(it, today)) {
                Some(at) => Atom {
                    len: len + 1,
                    period: yearly.named(at),
                    weight: Weight::Clear,
                    yearless: false,
                },
                None => Atom {
                    len,
                    period: yearly.latest(today, false),
                    weight,
                    yearless: true,
                },
            },
        });
    }
    // « Début 2023 », « fin 2023 » : quatre mois.
    if let Some((third, len)) = third(words)
        && let Some(at) = words.get(len).and_then(|it| year_named(it, today))
    {
        let first = match third {
            Third::Early => 1,
            Third::Middle => 5,
            Third::Late => 9,
        };
        let first = days_from_civil(at, first, 1);
        return clear(len + 1, Period::new(first, shift(first, 4)));
    }
    let first = words.first()?;
    if let Some(period) = numeric(first) {
        return clear(1, period);
    }
    year_named(first, today).map(|at| Atom {
        len: 1,
        period: year(at),
        weight: Weight::Doubtful,
        yearless: false,
    })
}

/// « Début », « mi », « fin de ».
fn third(words: &[&str]) -> Option<(Third, usize)> {
    let third = match *words.first()? {
        "debut" | "early" => Third::Early,
        "mi" | "mid" => Third::Middle,
        "fin" | "late" => Third::Late,
        _ => return None,
    };
    let linked = matches!(words.get(1), Some(&("de" | "d" | "du" | "of")));
    Some((third, 1 + usize::from(linked)))
}

/// Ce qui revient chaque année, sans son année : « mars », « le 3 mai », « fin juin », « été ».
fn yearly(words: &[&str], _today: Day) -> Option<(Yearly, usize, Weight)> {
    let first = *words.first()?;
    if let Some(name) = first.strip_prefix("mi-").or(first.strip_prefix("mid-"))
        && let Some((number, _)) = month_named(name)
    {
        return Some((Yearly::Part(Third::Middle, number), 1, Weight::Clear));
    }
    if let Some((third, len)) = third(words)
        && let Some((number, _)) = words.get(len).and_then(|it| month_named(it))
    {
        return Some((Yearly::Part(third, number), len + 1, Weight::Clear));
    }
    let date = |word: &str| {
        let digits = word
            .strip_suffix("er")
            .or(word.strip_suffix("th"))
            .unwrap_or(word);
        digits
            .parse::<u32>()
            .ok()
            .filter(|it| (1..=31).contains(it))
    };
    if let Some(day) = date(first)
        && let Some((number, _)) = words.get(1).and_then(|it| month_named(it))
    {
        return Some((Yearly::Date(number, day), 2, Weight::Clear));
    }
    if let Some((number, weight)) = month_named(first) {
        // « March 3 » ; en français, un nombre après le mois n'est pas un jour.
        if weight == Weight::Weak
            && let Some(day) = words.get(1).and_then(|it| date(it))
        {
            return Some((Yearly::Date(number, day), 2, Weight::Clear));
        }
        return Some((Yearly::Month(number), 1, weight));
    }
    season(first).map(|(it, weight)| (it, 1, weight))
}

/// Lit une période au début de `words`, préposition comprise. `before` est le mot d'avant.
pub(super) fn read(words: &[&str], before: Option<&str>, today: Day) -> Option<Read> {
    let found = |len, period, clear| Some(Read { len, period, clear });
    if let ["entre" | "between" | "de" | "du" | "from", rest @ ..] = words
        && let Some((len, period)) = both(rest, today)
    {
        return found(len + 1, period, true);
    }
    // Une borne ouverte.
    let bound = match words {
        ["a", "partir", "de" | "du" | "d", ..] => Some((3, true, false)),
        ["depuis" | "since", ..] => Some((1, true, false)),
        ["apres" | "after", ..] => Some((1, true, true)),
        ["avant" | "before", next, ..] if *next != "hier" => Some((1, false, false)),
        ["jusqu" | "until", "a" | "en" | "au", ..] => Some((2, false, true)),
        _ => None,
    };
    if let Some((skip, since, whole)) = bound
        && let Some(it) = atom(&words[skip..], today)
    {
        let period = match (since, whole) {
            (true, false) => (it.period.since, None),
            (true, true) => (it.period.until, None),
            (false, false) => (None, it.period.since),
            (false, true) => (None, it.period.until),
        };
        let (since, until) = period;
        return found(skip + it.len, Period { since, until }, true);
    }
    // Une préposition devant : « en mars », « au printemps », « à Noël ».
    let skip = match words {
        ["au", "mois", "de" | "d", ..] | ["in", "the", "month", ..] => 3,
        [
            "en" | "in" | "au" | "pendant" | "durant" | "during" | "courant" | "dans" | "on",
            ..,
        ] => 1,
        ["a", "noel", ..] => 1,
        _ => 0,
    };
    if skip > 0
        && let Some(it) = atom(&words[skip..], today)
    {
        return found(skip + it.len, it.period, true);
    }
    // « De mars » : la date d'une chose, pas forcément celle du message.
    let skip = usize::from(matches!(words, ["de" | "du" | "d" | "of", ..]));
    let it = atom(&words[skip..], today)?;
    let first = words[skip];
    let bare = it.weight < Weight::Clear;
    if it.weight == Weight::Weak
        || (bare && first == "ete" && before.is_some_and(is_auxiliary))
        || (bare && before.is_some_and(is_reference))
        || (bare && words.get(skip + it.len).is_some_and(|it| is_unit(it)))
    {
        return None;
    }
    found(skip + it.len, it.period, !bare)
}

/// « Mars et mai 2022 », « 2019 à 2021 ».
fn both(words: &[&str], today: Day) -> Option<(usize, Period)> {
    let mut first = atom(words, today)?;
    if !matches!(
        words.get(first.len),
        Some(&("et" | "and" | "a" | "au" | "to"))
    ) {
        return None;
    }
    let mut last = atom(&words[first.len + 1..], today)?;
    // Une année dite d'un côté vaut pour l'autre.
    if first.yearless {
        while first.period.since > last.period.since {
            first.period = moved(first.period, -12);
        }
        while moved(first.period, 12).since <= last.period.since {
            first.period = moved(first.period, 12);
        }
    } else if last.yearless {
        while last.period.since < first.period.since {
            last.period = moved(last.period, 12);
        }
        while moved(last.period, -12).since >= first.period.since {
            last.period = moved(last.period, -12);
        }
    }
    let period = Period {
        since: first.period.since,
        until: last.period.until,
    };
    (period.since < period.until).then_some((first.len + 1 + last.len, period))
}

fn moved(period: Period, months: i32) -> Period {
    Period {
        since: period.since.map(|day| shift(day, months)),
        until: period.until.map(|day| shift(day, months)),
    }
}

/// « A été » n'est pas une saison.
fn is_auxiliary(word: &str) -> bool {
    matches!(
        word,
        "a" | "ai"
            | "as"
            | "avons"
            | "avez"
            | "ont"
            | "avait"
            | "avais"
            | "avaient"
            | "aura"
            | "aurait"
            | "ayant"
            | "avoir"
            | "pas"
            | "deja"
            | "jamais"
            | "bien"
            | "toujours"
            | "aussi"
    )
}

/// « Référence 2024 » n'est pas une année.
fn is_reference(word: &str) -> bool {
    matches!(
        word,
        "reference" | "ref" | "numero" | "num" | "no" | "n" | "number"
    )
}

/// « 2024 euros » non plus.
fn is_unit(word: &str) -> bool {
    matches!(
        word,
        "euros" | "euro" | "eur" | "dollars" | "km" | "kg" | "m2"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const TODAY: Day = days_from_civil(2026, 12, 29);

    fn text(day: Option<Day>) -> String {
        day.map_or_else(String::new, |day| {
            let (year, month, date) = civil(day);
            format!("{year}-{month:02}-{date:02}")
        })
    }

    /// Ce que le début de la phrase désigne : bornes, mots pris, et clair ou non.
    fn told_on(said: &str, today: Day) -> Option<(String, usize, bool)> {
        let words: Vec<&str> = said.split(' ').collect();
        read(&words, None, today).map(|it| {
            let days = format!("{}..{}", text(it.period.since), text(it.period.until));
            (days, it.len, it.clear)
        })
    }

    #[test]
    fn the_usual_ways_to_say_when() {
        for (said, days) in [
            ("en 2024", "2024-01-01..2025-01-01"),
            ("en mars", "2026-03-01..2026-04-01"),
            ("en fevrier 2023", "2023-02-01..2023-03-01"),
            ("mars dernier", "2026-03-01..2026-04-01"),
            ("decembre dernier", "2025-12-01..2026-01-01"),
            ("le 3 mai 2021", "2021-05-03..2021-05-04"),
            ("2021-05-03", "2021-05-03..2021-05-04"),
            ("03-05-2021", "2021-05-03..2021-05-04"),
            ("debut mars 2022", "2022-03-01..2022-03-16"),
            ("mi-mars 2022", "2022-03-08..2022-03-23"),
            ("fin 2023", "2023-09-01..2024-01-01"),
            ("l an dernier", "2025-01-01..2026-01-01"),
            ("cette annee", "2026-01-01..2027-01-01"),
            ("cet ete", "2026-06-01..2026-09-23"),
            ("l ete dernier", "2026-06-01..2026-09-23"),
            ("hiver dernier", "2025-12-01..2026-03-21"),
            ("hiver 2023", "2022-12-01..2024-03-21"),
            ("noel 2023", "2023-12-01..2024-01-07"),
            ("la semaine derniere", "2026-12-21..2026-12-28"),
            ("le mois dernier", "2026-11-01..2026-12-01"),
            ("hier", "2026-12-28..2026-12-29"),
            ("avant hier", "2026-12-27..2026-12-28"),
            ("il y a deux ans", "2024-01-01..2025-06-29"),
            ("il y a 3 mois", "2026-09-01..2026-10-15"),
            ("il y a quinze jours", "2026-12-11..2026-12-18"),
            ("depuis septembre", "2026-09-01.."),
            ("apres 2023", "2024-01-01.."),
            ("avant l ete 2024", "..2024-06-01"),
            ("jusqu a mars 2022", "..2022-04-01"),
            ("entre mars et mai 2022", "2022-03-01..2022-06-01"),
            ("entre octobre et fevrier 2022", "2021-10-01..2022-03-01"),
            ("de 2019 a 2021", "2019-01-01..2022-01-01"),
            ("last year", "2025-01-01..2026-01-01"),
            ("in may", "2026-05-01..2026-06-01"),
            ("two years ago", "2024-01-01..2025-06-29"),
        ] {
            let words = said.split(' ').count();
            assert_eq!(
                told_on(said, TODAY),
                Some((days.to_owned(), words, true)),
                "{said}"
            );
        }
    }

    #[test]
    fn a_bare_month_or_year_is_doubtful() {
        for said in ["mars", "2024", "ete", "de mars", "mai"] {
            assert!(!told_on(said, TODAY).unwrap().2, "{said}");
        }
    }

    #[test]
    fn what_is_not_a_date() {
        for said in [
            "mais",
            "may",
            "march",
            "2024-118",
            "2031",
            "derniere annee",
            "fall",
            "sept",
            "32 mars",
            "a ete",
            "2024 euros",
            "semaine",
            "entre nous",
            "avant tout",
            "de travail",
        ] {
            let first = told_on(said, TODAY);
            assert_eq!(first, None, "{said}");
        }
        assert_eq!(read(&["ete"], Some("a"), TODAY), None);
        assert_eq!(read(&["2024"], Some("reference"), TODAY), None);
    }

    /// Le même mot un autre jour : janvier regarde l'an passé, et le 29 février existe ou pas.
    #[test]
    fn the_day_it_is_asked_changes_the_answer() {
        let january = days_from_civil(2027, 1, 4);
        assert_eq!(
            told_on("en decembre", january).unwrap().0,
            "2026-12-01..2027-01-01"
        );
        assert_eq!(
            told_on("cet hiver", january).unwrap().0,
            "2026-12-01..2027-03-21"
        );
        assert_eq!(
            told_on("la semaine derniere", january).unwrap().0,
            "2026-12-28..2027-01-04"
        );
        let leap = days_from_civil(2024, 2, 29);
        assert_eq!(
            told_on("il y a un an", leap).unwrap().0,
            "2022-08-28..2024-01-01"
        );
        assert_eq!(
            told_on("il y a un mois", days_from_civil(2026, 3, 31))
                .unwrap()
                .0,
            "2026-02-01..2026-03-16"
        );
    }

    #[test]
    fn a_day_starts_at_midnight_where_the_user_is() {
        let clock = Clock::new(TODAY, |day| if day < 100 { 3_600 } else { 7_200 });
        assert_eq!(clock.start(1), 82_800);
        assert_eq!(clock.start(100), 100 * 86_400 - 7_200);
    }
}
