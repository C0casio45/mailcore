//! Aucune pièce reçue ne fait paniquer la lecture d'une invitation.
//!
//! Une propriété à la fois, dans un fichier par ailleurs valable : une pièce entièrement
//! quelconque s'arrête aux premières lignes et n'atteint ni les fuseaux ni les durées. Les cas sont
//! fabriqués, toujours les mêmes d'une exécution à l'autre.

#![allow(clippy::expect_used)]

/// Un fichier dont chaque propriété sert : deux observances — une seule rendrait son décalage sans
/// calcul —, un début dans ce fuseau, et une durée sans fin écrite.
const LINES: &[&str] = &[
    "BEGIN:VCALENDAR",
    "METHOD:REQUEST",
    "BEGIN:VTIMEZONE",
    "TZID:Heure de Paris",
    "BEGIN:STANDARD",
    "DTSTART:16011028T030000",
    "TZOFFSETFROM:+0200",
    "TZOFFSETTO:+0100",
    "RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10",
    "END:STANDARD",
    "BEGIN:DAYLIGHT",
    "DTSTART:16010325T020000",
    "TZOFFSETFROM:+0100",
    "TZOFFSETTO:+0200",
    "RRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3",
    "END:DAYLIGHT",
    "END:VTIMEZONE",
    "BEGIN:VEVENT",
    "UID:1234",
    "SUMMARY:Réunion\\, suite",
    "LOCATION:Salle 12",
    "DESCRIPTION:Voir https://exemple.invalid/salle\\nMerci",
    "DTSTART;TZID=Heure de Paris:20260910T140000",
    "DURATION:P1DT1H30M",
    "RECURRENCE-ID;VALUE=DATE:20260910",
    "RRULE:FREQ=WEEKLY;BYDAY=MO",
    "ORGANIZER;CN=\"Durand, Éloïse\":mailto:eloise@exemple.invalid",
    "ATTENDEE;CN=Jean;PARTSTAT=ACCEPTED;ROLE=REQ-PARTICIPANT:mailto:jean@exemple.invalid",
    "URL:https://exemple.invalid/reunion",
    "SEQUENCE:3",
    "STATUS:CONFIRMED",
    "END:VEVENT",
    "END:VCALENDAR",
];

/// Le rang d'une ligne du modèle.
fn rank_of(line: &str) -> usize {
    LINES
        .iter()
        .position(|it| it.starts_with(line))
        .expect("une ligne du modèle")
}

/// Des caractères d'un à quatre octets, dont ceux qui changent de longueur en changeant de casse.
const TEXTS: &[&str] = &[
    "é", "€", "😀", "İ", "ſ", "\u{301}", "\u{0}", "\u{a0}", "\u{feff}", ":", ";", "=", ",", "\"",
    "\\", "-", "+", "\r", "\n ", "",
];

/// Des nombres au bord de chaque type.
const NUMBERS: &[&str] = &[
    "0",
    "-1",
    "2147483647",
    "-2147483648",
    "4294967295",
    "9223372036854775807",
    "99999999999999999999",
];

/// Lit le fichier dont la ligne `at` est remplacée, et relit ce qu'il rend.
fn read_with(at: usize, line: &str) {
    let mut lines = LINES.to_vec();
    lines[at] = line;
    let read = mailcal::read(&lines.join("\r\n"));
    // Une date qui n'existe pas ne doit pas être rendue comme une vraie.
    for moment in [&read.start, &read.end, &read.recurrence_id]
        .into_iter()
        .flatten()
    {
        assert!(moment.wall.is_valid(), "{line:?} : {:?}", moment.wall);
        assert!(moment.wall.year <= 9_999, "{line:?} : {:?}", moment.wall);
    }
    let _ = read.gaps.iter().map(ToString::to_string).count();
}

/// Les suites de chiffres d'une ligne.
fn numbers_in(line: &str) -> Vec<std::ops::Range<usize>> {
    let mut found: Vec<std::ops::Range<usize>> = Vec::new();
    for (at, _) in line.match_indices(|it: char| it.is_ascii_digit()) {
        match found.last_mut() {
            Some(last) if last.end == at => last.end = at + 1,
            _ => found.push(at..at + 1),
        }
    }
    found
}

#[test]
fn every_property_accepts_any_text_at_any_place() {
    for (at, line) in LINES.iter().enumerate() {
        let edges: Vec<usize> = (0..=line.len())
            .filter(|it| line.is_char_boundary(*it))
            .collect();
        for text in TEXTS {
            for (rank, &from) in edges.iter().enumerate() {
                // Inséré, à la place d'un, de deux ou de trois caractères, puis de tout le reste.
                for &to in edges[rank..].iter().take(4).chain(edges.last()) {
                    read_with(at, &format!("{}{text}{}", &line[..from], &line[to..]));
                }
            }
        }
    }
}

#[test]
fn every_number_accepts_the_edges_of_its_type() {
    for (at, line) in LINES.iter().enumerate() {
        for range in numbers_in(line) {
            for number in NUMBERS {
                read_with(
                    at,
                    &format!("{}{number}{}", &line[..range.start], &line[range.end..]),
                );
            }
        }
    }
    // Un rang signé et chaque unité de durée, que le modèle ne porte pas tous.
    let (rule, duration) = (rank_of("RRULE:FREQ=YEARLY"), rank_of("DURATION"));
    for number in NUMBERS {
        read_with(
            rule,
            &format!("RRULE:FREQ=YEARLY;BYDAY={number}SU;BYMONTH=10"),
        );
        for unit in ["W", "D", "TH", "TM", "TS"] {
            let (time, unit) = unit.strip_prefix('T').map_or(("", unit), |it| ("T", it));
            read_with(duration, &format!("DURATION:P{time}{number}{unit}"));
            read_with(duration, &format!("DURATION:-P{time}{number}{unit}"));
        }
    }
}

#[test]
fn any_bytes_are_read() {
    // Un générateur congruentiel : la même suite partout, sans dépendance.
    let mut state = 0x2026_1222_u64;
    let mut next = |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).unwrap_or(0) % below
    };
    let whole = LINES.join("\r\n").into_bytes();
    for _ in 0..20_000 {
        let mut bytes = whole.clone();
        for _ in 0..=next(6) {
            let at = next(bytes.len());
            bytes[at] = u8::try_from(next(256)).unwrap_or(0);
        }
        // Une pièce coupée en route, une fois sur quatre.
        if next(4) == 0 {
            bytes.truncate(next(bytes.len()));
        }
        // La conversion que l'indexation applique aux pièces reçues.
        let _ = mailcal::read(&String::from_utf8_lossy(&bytes));
    }
}
