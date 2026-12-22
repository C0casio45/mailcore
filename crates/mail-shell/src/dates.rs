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
            let mois = MOIS_COURTS
                .get(usize::try_from(month.saturating_sub(1)).unwrap_or(0))
                .copied()
                .unwrap_or("");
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
