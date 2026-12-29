//! Les dates que la coquille écrit : une ligne de liste, un en-tête, une attribution.
//!
//! Sans dépendance de calendrier : [`civil`] fait le calcul, [`crate::clock`] donne le fuseau.

/// Les jours de la semaine, abrégés, dimanche en tête — l'ordre de [`weekday`].
const JOURS: [&str; 7] = ["dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam."];

/// Les mois, abrégés pour l'en-tête d'un message.
const MOIS_COURTS: [&str; 12] = [
    "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.",
    "déc.",
];

/// Les mois, en toutes lettres.
const MOIS: [&str; 12] = [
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

/// Les jours, en toutes lettres, dimanche en tête.
const JOURS_ENTIERS: [&str; 7] = [
    "dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi",
];

/// Le jour de la semaine d'un nombre de jours depuis l'époque : 0 pour dimanche. Le
/// 1er janvier 1970 était un jeudi.
fn weekday(days: i64) -> usize {
    usize::try_from((days + 4).rem_euclid(7)).unwrap_or(0)
}

/// Le jour local d'un instant, compté depuis l'époque : deux lignes du même jour ont le même.
pub(super) fn day_of(unix: i64) -> i64 {
    unix.saturating_add(crate::clock::offset(unix))
        .div_euclid(86_400)
}

/// La date d'une ligne de liste, en heure locale.
pub(super) fn list_date(unix: i64) -> String {
    list_date_at(unix, crate::clock::now(), crate::clock::offset)
}

/// [`list_date`], avec l'instant présent et le fuseau donnés — pour les tests, qui ne peuvent
/// dépendre ni de l'heure qu'il est ni du fuseau de la machine qui les lance.
///
/// Du plus proche au plus loin : l'heure pour aujourd'hui, « hier », le jour nommé pour les
/// cinq jours d'avant, puis la date — sans l'année quand c'est celle en cours. Une liste se
/// lit par proximité : « 09:42 » dit plus vite que « 09/10 » qu'un message vient d'arriver.
pub(super) fn list_date_at(unix: i64, now: i64, offset: impl Fn(i64) -> i64) -> String {
    if unix <= 0 {
        // 102 messages du corpus réel n'ont pas de date exploitable dans leur en-tête. Un
        // tiret est plus honnête qu'une date inventée à partir de zéro.
        return "—".to_owned();
    }
    let local = unix + offset(unix);
    let here = now + offset(now);
    let day = local.div_euclid(86_400);
    let today = here.div_euclid(86_400);
    let (year, month, date, hour, minute) = civil(local);
    match today - day {
        0 => format!("{hour:02}:{minute:02}"),
        1 => "hier".to_owned(),
        // Le quantième lève le doute : « mar. 15 », un mardi, est celui de la semaine d'avant.
        2..=7 => format!("{} {date}", JOURS[weekday(day)]),
        _ if year == civil(here).0 => format!("{date:02}/{month:02}"),
        _ => format!("{date:02}/{month:02}/{:02}", year.rem_euclid(100)),
    }
}

/// La date d'un résultat de recherche.
pub(super) fn result_date(unix: i64) -> String {
    result_date_at(unix, crate::clock::now(), crate::clock::offset)
}

/// [`result_date`], avec l'instant présent et le fuseau donnés. La semaine passée se dit comme dans la
/// liste ; au-delà, le mois en lettres et l'année entière quand ce n'est pas celle en cours : des
/// résultats mêlent les années, et « 14/11/23 » ne les fait pas voir.
fn result_date_at(unix: i64, now: i64, offset: impl Fn(i64) -> i64) -> String {
    let local = unix + offset(unix);
    let here = now + offset(now);
    if unix <= 0 || (0..=7).contains(&(here.div_euclid(86_400) - local.div_euclid(86_400))) {
        return list_date_at(unix, now, offset);
    }
    let (year, month, day, _, _) = civil(local);
    let mois = short_month(month);
    if year == civil(here).0 {
        format!("{day} {mois}")
    } else {
        format!("{day} {mois} {year}")
    }
}

/// L'année en cours, en heure locale.
pub(super) fn this_year() -> i16 {
    let now = crate::clock::now();
    let year = civil(now + crate::clock::offset(now)).0;
    i16::try_from(year).unwrap_or(1970)
}

/// Une période, telle qu'on la dirait : « 2023 », « mars 2023 », « Depuis mars 2023 ». `until` est le
/// lendemain du dernier jour, comme dans la réponse du service.
pub(super) fn period(since: Option<&str>, until: Option<&str>) -> String {
    let read = |it: Option<&str>| it.and_then(|it| it.parse::<jiff::civil::Date>().ok());
    let since = read(since);
    let last = read(until).and_then(|it| it.yesterday().ok());
    let month = |it: jiff::civil::Date| {
        let name = MOIS[usize::from(it.month().unsigned_abs())
            .saturating_sub(1)
            .min(11)];
        format!("{name} {}", it.year())
    };
    let day = |it: jiff::civil::Date| match it.day() {
        1 => format!("1er {}", month(it)),
        n => format!("{n} {}", month(it)),
    };
    // Du plus grand au plus petit : une année entière se dit par son chiffre.
    let from = |it: jiff::civil::Date| match (it.month(), it.day()) {
        (1, 1) => it.year().to_string(),
        (_, 1) => month(it),
        _ => day(it),
    };
    let to = |it: jiff::civil::Date| match (it.month(), it.day()) {
        (12, 31) => it.year().to_string(),
        _ if it == it.last_of_month() => month(it),
        _ => day(it),
    };
    match (since, last) {
        (None, None) => "Une période".to_owned(),
        (Some(since), None) => format!("Depuis {}", since_said(from(since))),
        (None, Some(last)) => {
            let text = to(last);
            if text.contains(' ') && text.starts_with(|it: char| it.is_ascii_digit()) {
                format!("Jusqu'au {text}")
            } else {
                format!("Jusqu'à {text}")
            }
        }
        (Some(since), Some(last)) if since == last => format!("Le {}", day(since)),
        (Some(since), Some(last)) => {
            let whole_years = (since.month(), since.day(), last.month(), last.day());
            match whole_years {
                (1, 1, 12, 31) if since.year() == last.year() => since.year().to_string(),
                (1, 1, 12, 31) => format!("{} à {}", since.year(), last.year()),
                _ if since.day() != 1 || last != last.last_of_month() => {
                    format!("Du {} au {}", day(since), day(last))
                }
                _ if since.first_of_month() == last.first_of_month() => month(since),
                _ => format!("{} à {}", month(since), month(last)),
            }
        }
    }
}

/// « Depuis le 3 mars », mais « Depuis mars ».
fn since_said(text: String) -> String {
    // Quatre chiffres sont une année.
    let day = text.contains(' ') && text.starts_with(|it: char| it.is_ascii_digit());
    if day { format!("le {text}") } else { text }
}

fn short_month(month: u32) -> &'static str {
    MOIS_COURTS
        .get(usize::try_from(month.saturating_sub(1)).unwrap_or(0))
        .copied()
        .unwrap_or("")
}

/// La date d'un message ouvert : « aujourd'hui, 09:42 », « hier, 14:05 », « ven. 18 déc., 14:05 ».
pub(super) fn header_date(unix: i64) -> String {
    header_date_at(unix, crate::clock::now(), crate::clock::offset)
}

/// [`header_date`], avec l'instant présent et le fuseau donnés. L'année ne s'écrit que si ce n'est
/// pas celle en cours.
pub(super) fn header_date_at(unix: i64, now: i64, offset: impl Fn(i64) -> i64) -> String {
    if unix <= 0 {
        return "date inconnue".to_owned();
    }
    let local = unix + offset(unix);
    let here = now + offset(now);
    let (year, month, day, hour, minute) = civil(local);
    let date = match here.div_euclid(86_400) - local.div_euclid(86_400) {
        0 => "aujourd'hui".to_owned(),
        1 => "hier".to_owned(),
        _ => {
            let mois = short_month(month);
            let year = if year == civil(here).0 {
                String::new()
            } else {
                format!(" {year}")
            };
            format!(
                "{} {day} {mois}{year}",
                JOURS[weekday(local.div_euclid(86_400))]
            )
        }
    };
    format!("{date}, {hour:02}:{minute:02}")
}

/// Une date lisible pour une ligne d'attribution : « 10 septembre 2026 à 14:05 ».
///
/// En français et écrite à la main, comme le reste des dates de la coquille : aucune
/// dépendance de calendrier, et [`civil`] fait déjà le calcul grégorien.
pub(super) fn full_date(unix: i64) -> String {
    full_date_at(unix, crate::clock::offset(unix))
}

/// [`full_date`], avec le décalage donné. **En heure locale** : la ligne d'attribution part
/// chez le destinataire, et « à 12:00 » pour un message reçu à 14:00 heure de Paris l'aurait
/// trompé autant que l'utilisateur.
pub(super) fn full_date_at(unix: i64, offset: i64) -> String {
    if unix <= 0 {
        // 102 messages du corpus n'ont pas de date exploitable. Un tiret est plus honnête
        // qu'une date inventée à partir de zéro.
        return "—".to_owned();
    }
    let (year, month, day, hour, minute) = civil(unix + offset);
    let mois = MOIS
        .get(usize::try_from(month.saturating_sub(1)).unwrap_or(0))
        .copied()
        .unwrap_or("");
    format!("{day} {mois} {year} à {hour:02}:{minute:02}")
}

/// Une heure murale d'invitation, telle que le service la rend : `AAAA-MM-JJ`, ou suivie de
/// `HH:MM`. Rend les secondes qu'elle ferait en UTC, et si elle a une heure.
///
/// `None` pour tout ce qui n'est pas une date du calendrier : l'appelant montre alors le texte reçu.
fn wall(text: &str) -> Option<(i64, bool)> {
    let number = |it: &str, length: usize| {
        let digits = it.len() == length && it.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| it.parse::<i64>().ok()).flatten()
    };
    let (date, time) = match text.split_once(' ') {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    let year = number(parts.next()?, 4)?;
    let month = number(parts.next()?, 2)?;
    let day = number(parts.next()?, 2)?;
    if parts.next().is_some() {
        return None;
    }
    // Algorithme de Howard Hinnant, `days_from_civil`.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let yoe = shifted.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let mut unix = days * 86_400;
    // Le 31 février se relit « 3 mars » : ce n'est pas une date.
    let (y, m, d, ..) = civil(unix);
    if (y, i64::from(m), i64::from(d)) != (year, month, day) {
        return None;
    }
    if let Some(time) = time {
        let (hour, minute) = time.split_once(':')?;
        let (hour, minute) = (number(hour, 2)?, number(minute, 2)?);
        if hour > 23 || minute > 59 {
            return None;
        }
        unix += hour * 3_600 + minute * 60;
    }
    Some((unix, time.is_some()))
}

/// L'écart à l'UTC d'une heure murale, en secondes : l'instant que le service a calculé avec la
/// `VTIMEZONE` du fichier le donne. Aucune base de fuseaux n'est consultée.
pub(super) fn wall_offset(text: &str, unix: Option<i64>) -> Option<i64> {
    let (wall, timed) = wall(text)?;
    let offset = wall.checked_sub(unix?)?;
    // Le service rend les minutes, l'instant porte les secondes.
    let offset = offset.div_euclid(60) * 60 + if offset.rem_euclid(60) == 0 { 0 } else { 60 };
    (timed && offset.abs() <= 16 * 3_600).then_some(offset)
}

/// `UTC`, `UTC+1`, `UTC−3:30`.
fn offset_said(offset: i64) -> String {
    let sign = if offset < 0 { '−' } else { '+' };
    let minutes = offset.abs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, 0) => "UTC".to_owned(),
        (hours, 0) => format!("UTC{sign}{hours}"),
        (hours, rest) => format!("UTC{sign}{hours}:{rest:02}"),
    }
}

/// Quand un rendez-vous a lieu : « mercredi 30 décembre 2026, de 14:00 à 15:30 ».
///
/// Les heures sont celles du fichier, jamais converties. Quand la fin n'a pas le même écart à l'UTC
/// que le début — un vol —, chaque heure porte le sien. Une date illisible est rendue telle quelle.
pub(super) fn appointment_span(
    start: &str,
    end: Option<&str>,
    instants: (Option<i64>, Option<i64>),
) -> String {
    let raw = || end.map_or_else(|| start.to_owned(), |end| format!("{start} → {end}"));
    let Some((from, timed)) = wall(start) else {
        return raw();
    };
    let day = |unix: i64| {
        let (year, month, day, ..) = civil(unix);
        let mois = usize::try_from(month.saturating_sub(1)).unwrap_or(0);
        format!(
            "{} {day} {} {year}",
            JOURS_ENTIERS[weekday(unix.div_euclid(86_400))],
            MOIS.get(mois).copied().unwrap_or("")
        )
    };
    let offsets = (
        wall_offset(start, instants.0),
        end.and_then(|it| wall_offset(it, instants.1)),
    );
    let apart = matches!(offsets, (Some(a), Some(b)) if a != b);
    let hour = |unix: i64, offset: Option<i64>| {
        let (.., hour, minute) = civil(unix);
        let zone = offset.filter(|_| apart).map(offset_said);
        let zone = zone.map(|it| format!(" ({it})")).unwrap_or_default();
        format!("{hour:02}:{minute:02}{zone}")
    };
    let until = match end.map(wall) {
        None => None,
        Some(Some((until, same))) if same == timed => Some(until),
        Some(_) => return raw(),
    };
    match (until.filter(|it| *it != from || apart), timed) {
        (None, false) => day(from),
        (None, true) => format!("{} à {}", day(from), hour(from, offsets.0)),
        (Some(until), false) => format!("du {} au {}", day(from), day(until)),
        (Some(until), true) if from.div_euclid(86_400) == until.div_euclid(86_400) => format!(
            "{}, de {} à {}",
            day(from),
            hour(from, offsets.0),
            hour(until, offsets.1)
        ),
        (Some(until), true) => format!(
            "du {} à {} au {} à {}",
            day(from),
            hour(from, offsets.0),
            day(until),
            hour(until, offsets.1)
        ),
    }
}

/// D'où les heures tiennent leur sens, sous elles : « UTC+1, fuseau Romance Standard Time ».
///
/// Le nom est celui du fichier, tel quel : c'est ce que l'organisateur a choisi, et aucune table ne
/// le traduit ici. L'écart, lui, se lit sans la connaître.
pub(super) fn zone_said(zone: &str, all_day: bool, offset: Option<i64>) -> String {
    match (zone, offset) {
        ("UTC", _) => "heure UTC".to_owned(),
        _ if all_day || zone == "heure locale" => zone.to_owned(),
        (_, Some(offset)) => format!("{}, fuseau {zone}", offset_said(offset)),
        (_, None) => format!("fuseau {zone}"),
    }
}

/// Convertit des secondes Unix en date civile, **sans fuseau** : l'appelant ajoute le décalage
/// local avant — voir [`crate::clock`].
///
/// Algorithme de Howard Hinnant, `days_from_civil` inversé. Le calcul reste écrit ici plutôt que
/// demandé à `jiff` : il est vérifié sur des instants connus, et le fuseau était la seule chose
/// qu'on ne pouvait pas faire à la main.
pub(super) fn civil(unix: i64) -> (i64, u32, u32, u32, u32) {
    let days = unix.div_euclid(86_400);
    let seconds = unix.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = if month <= 2 { year + 1 } else { year };
    let hour = u32::try_from(seconds / 3600).unwrap_or(0);
    let minute = u32::try_from((seconds % 3600) / 60).unwrap_or(0);
    (year, month, day, hour, minute)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// La fin est exclue : une année finit le 1er janvier de la suivante.
    #[test]
    fn a_period_reads_as_one_would_say_it() {
        for (since, until, said) in [
            (Some("2023-01-01"), Some("2024-01-01"), "2023"),
            (Some("2021-01-01"), Some("2024-01-01"), "2021 à 2023"),
            (Some("2023-03-01"), Some("2023-04-01"), "mars 2023"),
            (Some("2023-12-01"), Some("2024-01-01"), "décembre 2023"),
            (
                Some("2023-12-01"),
                Some("2024-03-01"),
                "décembre 2023 à février 2024",
            ),
            (Some("2024-02-29"), Some("2024-03-01"), "Le 29 février 2024"),
            (
                Some("2023-03-03"),
                Some("2023-04-06"),
                "Du 3 mars 2023 au 5 avril 2023",
            ),
            (Some("2023-03-01"), None, "Depuis mars 2023"),
            (Some("2023-03-03"), None, "Depuis le 3 mars 2023"),
            (Some("2023-01-01"), None, "Depuis 2023"),
            (None, Some("2021-01-01"), "Jusqu'à 2020"),
            (None, Some("2023-04-01"), "Jusqu'à mars 2023"),
            (None, Some("2023-04-06"), "Jusqu'au 5 avril 2023"),
            (Some("illisible"), None, "Une période"),
        ] {
            assert_eq!(period(since, until), said, "{since:?} {until:?}");
        }
    }

    #[test]
    fn a_date_without_a_value_is_a_dash_and_not_the_epoch() {
        // 102 messages du corpus n'ont pas de date exploitable. « 1 janvier 1970 » serait une
        // date inventée.
        assert_eq!(full_date_at(0, 0), "—");
        assert_eq!(full_date_at(-1, 0), "—");
        // 2026-09-10T12:00:00Z, soit 20 706 jours depuis l'époque plus douze heures.
        assert_eq!(full_date_at(1_789_041_600, 0), "10 septembre 2026 à 12:00");
        // Le décalage d'été de Paris : la même date, deux heures plus tard.
        assert_eq!(
            full_date_at(1_789_041_600, 7_200),
            "10 septembre 2026 à 14:00"
        );
    }

    /// Mercredi 30 décembre 2026, 13:00 UTC.
    const VISIT: i64 = 1_798_635_600;

    #[test]
    fn an_appointment_is_said_in_words() {
        let none = (None, None);
        let paris = (Some(VISIT), Some(VISIT + 5_400));
        for (start, end, instants, said) in [
            (
                "2026-12-30 14:00",
                Some("2026-12-30 15:30"),
                paris,
                "mercredi 30 décembre 2026, de 14:00 à 15:30",
            ),
            (
                "2026-12-30 14:00",
                None,
                none,
                "mercredi 30 décembre 2026 à 14:00",
            ),
            (
                "2026-12-30 14:00",
                Some("2026-12-30 14:00"),
                none,
                "mercredi 30 décembre 2026 à 14:00",
            ),
            (
                "2026-12-31 22:00",
                Some("2027-01-01 02:00"),
                none,
                "du jeudi 31 décembre 2026 à 22:00 au vendredi 1 janvier 2027 à 02:00",
            ),
            ("2028-02-29", None, none, "mardi 29 février 2028"),
            (
                "2026-12-30",
                Some("2026-12-31"),
                none,
                "du mercredi 30 décembre 2026 au jeudi 31 décembre 2026",
            ),
            // Un vol : parti de Paris à 14:00, arrivé à Londres à 14:15, une heure et quart après.
            (
                "2026-12-30 14:00",
                Some("2026-12-30 14:15"),
                (Some(VISIT), Some(VISIT + 4_500)),
                "mercredi 30 décembre 2026, de 14:00 (UTC+1) à 14:15 (UTC)",
            ),
        ] {
            assert_eq!(appointment_span(start, end, instants), said);
        }
    }

    /// Le fichier vient d'un tiers, et le service peut être d'une autre version.
    #[test]
    fn a_date_that_is_none_is_shown_as_it_came() {
        for text in [
            "",
            "demain",
            "2026-02-31",
            "2026-13-01 10:00",
            "2026-00-10",
            "2026-12-30 24:00",
            "2026-12-30 9:00",
            "2026-12-30T14:00",
            "2026-12-30-01",
            "+026-12-30",
            "9999999999999999999-01-01",
        ] {
            assert_eq!(appointment_span(text, None, (None, None)), text);
            assert_eq!(wall_offset(text, Some(0)), None);
        }
        let mixed = appointment_span("2026-12-30 14:00", Some("demain"), (None, None));
        assert_eq!(mixed, "2026-12-30 14:00 → demain");
    }

    #[test]
    fn the_zone_is_said_with_the_offset_the_file_gives() {
        let offset = |text, unix| wall_offset(text, Some(unix));
        assert_eq!(offset("2026-12-30 14:00", VISIT), Some(3_600));
        // L'instant porte des secondes que l'heure murale n'a pas.
        assert_eq!(offset("2026-12-30 14:00", VISIT + 30), Some(3_600));
        assert_eq!(offset("2026-12-30 09:30", VISIT), Some(-12_600));
        assert_eq!(offset("2026-12-30 14:00", 0), None);
        assert_eq!(offset("2026-12-30 14:00", i64::MIN), None);
        for (zone, all_day, offset, said) in [
            (
                "Romance Standard Time",
                false,
                Some(3_600),
                "UTC+1, fuseau Romance Standard Time",
            ),
            (
                "Terre-Neuve",
                false,
                Some(-12_600),
                "UTC−3:30, fuseau Terre-Neuve",
            ),
            ("Maison", false, None, "fuseau Maison"),
            ("UTC", false, Some(0), "heure UTC"),
            ("heure locale", false, None, "heure locale"),
            ("journée entière", true, None, "journée entière"),
        ] {
            assert_eq!(zone_said(zone, all_day, offset), said);
        }
    }

    #[test]
    fn civil_dates_match_known_instants() {
        // Époque Unix.
        assert_eq!(civil(0), (1970, 1, 1, 0, 0));
        // 2026-09-02T10:38:39Z, l'instant d'un relevé de `docs/PHASE-1.md`. Valeur vérifiée
        // avec `date -u -d @…` plutôt que calculée de tête : la première écrite ici était
        // fausse d'un jour, et c'est le test qui l'a dit.
        assert_eq!(civil(1_788_345_519), (2026, 9, 2, 10, 38));
        // Le lendemain, pour verrouiller le passage de jour.
        assert_eq!(civil(1_788_431_919), (2026, 9, 3, 10, 38));
        // Une date avant l'époque : le corpus en contient, mal formées.
        assert_eq!(civil(-86_400), (1969, 12, 31, 0, 0));
    }

    #[test]
    fn a_missing_date_is_a_dash() {
        assert_eq!(list_date_at(0, 1_789_041_600, |_| 0), "—");
        assert_eq!(header_date_at(0, NOW, |_| 0), "date inconnue");
    }

    /// Jeudi 10 septembre 2026, 12:00 UTC : l'instant « présent » des tests de date.
    const NOW: i64 = 1_789_041_600;

    #[test]
    fn a_list_date_reads_by_proximity() {
        let utc = |_: i64| 0;
        // Le jour même : l'heure.
        assert_eq!(list_date_at(NOW - 8_280, NOW, utc), "09:42");
        assert_eq!(list_date_at(NOW - 86_400, NOW, utc), "hier");
        // Trois jours avant un jeudi : lundi.
        assert_eq!(list_date_at(NOW - 3 * 86_400, NOW, utc), "lun. 7");
        // Le même jour de la semaine d'avant : le quantième les sépare. Au-delà, la date.
        assert_eq!(list_date_at(NOW - 7 * 86_400, NOW, utc), "jeu. 3");
        assert_eq!(list_date_at(NOW - 8 * 86_400, NOW, utc), "02/09");
        // Une autre année porte la sienne.
        assert_eq!(list_date_at(NOW - 400 * 86_400, NOW, utc), "06/08/25");
    }

    #[test]
    fn a_result_names_its_month_and_its_whole_year() {
        let utc = |_| 0;
        for (days, said) in [
            (1, "hier"),
            (7, "jeu. 3"),
            (8, "2 sept."),
            (400, "6 août 2025"),
        ] {
            assert_eq!(result_date_at(NOW - days * 86_400, NOW, utc), said);
        }
        assert_eq!(result_date_at(0, NOW, utc), "—");
        // Une horloge en avance chez l'expéditeur : la date, pas une heure d'aujourd'hui.
        assert_eq!(result_date_at(NOW + 400 * 86_400, NOW, utc), "15 oct. 2027");
    }

    #[test]
    fn an_open_message_says_its_day_and_its_hour() {
        let paris = |_: i64| 7_200;
        for (unix, said) in [
            (NOW, "aujourd'hui, 14:00"),
            // 23:00 UTC la veille : déjà aujourd'hui à Paris.
            (NOW - 13 * 3_600, "aujourd'hui, 01:00"),
            (NOW - 86_400, "hier, 14:00"),
            (NOW - 3 * 86_400, "lun. 7 sept., 14:00"),
            (NOW - 400 * 86_400, "mer. 6 août 2025, 14:00"),
            // Une horloge en avance ne fait pas dire « hier ».
            (NOW + 86_400, "ven. 11 sept., 14:00"),
        ] {
            assert_eq!(header_date_at(unix, NOW, paris), said);
        }
    }

    #[test]
    fn the_local_offset_moves_a_message_across_midnight() {
        // 23:30 UTC la veille. Sans décalage, c'est hier ; à Paris en été, c'est 01:30 le jour
        // même — le cas exact que l'affichage en UTC faisait mentir.
        let late = NOW - 45_000;
        assert_eq!(list_date_at(late, NOW, |_| 0), "hier");
        assert_eq!(list_date_at(late, NOW, |_| 7_200), "01:30");
    }

    #[test]
    fn the_system_zone_gives_a_plausible_offset() {
        // Pas de valeur attendue — elle dépend de la machine —, mais une borne : aucun fuseau
        // terrestre ne s'écarte de plus de quatorze heures, et un décalage aberrant viendrait
        // d'une confusion d'unités.
        let offset = crate::clock::offset(NOW);
        assert!(offset.abs() <= 14 * 3_600, "{offset}");
        // Et un instant hors de ce que la base représente ne panique pas.
        assert_eq!(crate::clock::offset(i64::MAX), 0);
    }
}
