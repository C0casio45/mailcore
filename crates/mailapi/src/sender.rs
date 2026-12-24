//! Le nom d'une personne peut-il se montrer sans son adresse ?
//!
//! Un nom affiché est écrit par celui qui envoie. `"conseiller@banque.invalid"
//! <relance@colis-perdu.invalid>` est légal : montré seul, ce nom se lit comme une adresse, et c'est
//! la mauvaise. [`honest_name`] décide, **à un seul endroit**, pour toute ligne qui montre un nom.

use crate::filename::is_invisible;

/// Le nom, s'il peut se lire à la place de l'adresse. `None` : il faut montrer l'adresse.
///
/// Rien à montrer quand le nom est vide, ou qu'il est l'adresse elle-même. Et quatre façons de
/// tromper : le nom porte une **autre** adresse, un caractère qui ne se voit pas, un caractère
/// qui retourne la lecture, ou il se lit « Vous », le mot par lequel l'interface désigne le
/// titulaire — que seule l'adresse d'un compte décide. Les liants du persan et des émojis sont laissés : ils y sont à leur
/// place, et la recherche d'une adresse passe au travers.
#[must_use]
pub fn honest_name<'a>(name: Option<&'a str>, address: &str) -> Option<&'a str> {
    let name = name.map(str::trim).filter(|it| !it.is_empty())?;
    let joiner = |c: char| matches!(c, '\u{200c}' | '\u{200d}');
    if name.contains(|c: char| c.is_control() || (is_invisible(c) && !joiner(c))) {
        return None;
    }
    if says_you(name) {
        return None;
    }
    // Presque tous les noms s'arrêtent ici, et une liste le demande à chaque image.
    if !name.contains(|c| plain(c) == '@') {
        return Some(name);
    }
    let read = |text: &str| -> Vec<char> {
        let mut out: Vec<char> = text
            .chars()
            .filter(|it| !is_invisible(*it) && !is_hairline(*it))
            .map(plain)
            .flat_map(char::to_lowercase)
            .collect();
        out.dedup_by(|a, b| *a == '@' && *b == '@');
        out
    };
    let (text, address) = (read(name), read(address.trim()));
    (text != address && !claims_another(&text, &address)).then_some(name)
}

/// Une boîte telle qu'on la nomme : son nom s'il est honnête, son adresse sinon.
#[must_use]
pub fn shown<'a>(name: Option<&'a str>, address: &'a str) -> &'a str {
    honest_name(name, address).unwrap_or(address)
}

/// Ce que l'œil lit : la pleine chasse et les points d'Asie valent leur caractère ordinaire.
fn plain(c: char) -> char {
    match c {
        '\u{ff01}'..='\u{ff5e}' => u32::from(c)
            .checked_sub(0xfee0)
            .and_then(char::from_u32)
            .unwrap_or(c),
        '\u{fe6b}' => '@',
        '\u{3002}' | '\u{ff61}' | '\u{2024}' | '\u{fe52}' => '.',
        _ => c,
    }
}

/// Vrai si le nom se lit « vous » : ce mot en tête, comme dans « Vous (Atelier) », ou ces quatre
/// lettres et rien d'autre.
fn says_you(name: &str) -> bool {
    const YOU: [char; 4] = ['v', 'o', 'u', 's'];
    let read = |c: char| !is_invisible(c) && !is_hairline(c);
    let letters = || name.chars().filter(|it| read(*it)).map(latin);
    let mut first = letters().skip_while(|it| !it.is_alphanumeric());
    let headed = YOU.iter().all(|it| first.next() == Some(*it))
        && first.next().is_none_or(|it| !it.is_alphanumeric());
    headed || letters().filter(|it| it.is_alphanumeric()).eq(YOU)
}

/// La lettre latine que l'œil voit, en minuscule, pour celles de « vous ».
fn latin(c: char) -> char {
    match plain(c).to_ascii_lowercase() {
        // Cyrillique, grec, chiffre romain, petites capitales.
        'ѵ' | 'Ѵ' | 'ν' | 'ⅴ' | 'Ⅴ' | 'ᴠ' => 'v',
        'о' | 'О' | 'ο' | 'Ο' | 'ᴏ' => 'o',
        'υ' | 'ᴜ' => 'u',
        'ѕ' | 'Ѕ' | 'ꜱ' => 's',
        // Les alphabets mathématiques : treize fois vingt-six capitales puis vingt-six minuscules.
        it @ '\u{1d400}'..='\u{1d6a3}' => {
            let rank = (u32::from(it) - 0x1d400) % 26;
            char::from_u32(u32::from('a') + rank).unwrap_or(it)
        }
        it => it,
    }
}

/// Un blanc si mince qu'il se lit comme rien.
const fn is_hairline(c: char) -> bool {
    matches!(c, '\u{2006}' | '\u{2008}'..='\u{200a}' | '\u{202f}')
}

fn in_domain(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-' | '_')
}

fn in_local(c: char) -> bool {
    in_domain(c) || "!#$%&'*+/=?^`{|}~".contains(c)
}

/// Vrai si le texte porte une adresse qui n'est pas celle-ci.
///
/// `Rent@Home` en est une, sans point : rien ne la distingue de `conseiller@banque`. Des blancs
/// autour de l'arobase demandent un point, sans quoi « Marie @ Atelier » n'aurait plus de nom.
fn claims_another(text: &[char], address: &[char]) -> bool {
    let arobases = text.iter().enumerate().filter(|it| *it.1 == '@');
    arobases.into_iter().any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + 1..]);
        let blanks =
            |it: &mut dyn Iterator<Item = &char>| it.take_while(|c| c.is_whitespace()).count();
        let left = blanks(&mut before.iter().rev());
        let right = blanks(&mut after.iter());

        let end = before.len() - left;
        let length = before[..end]
            .iter()
            .rev()
            .take_while(|c| in_local(**c))
            .count();
        let mut local = &before[end - length..end];
        // Outlook met l'adresse entre apostrophes.
        while let ['\'' | '.', rest @ ..] = local {
            local = rest;
        }
        let domain = domain(&after[right..]);
        if local.is_empty() || domain.is_empty() {
            return false;
        }
        if left + right > 0 && !domain.contains(&'.') {
            return false;
        }
        let claimed = local.iter().chain(&['@']).chain(&domain);
        !claimed.eq(address)
    })
}

/// Le domaine au début du texte, les blancs autour de ses points retirés.
fn domain(text: &[char]) -> Vec<char> {
    let mut out: Vec<char> = Vec::new();
    let mut spaced = false;
    for c in text {
        if c.is_whitespace() {
            spaced = true;
            continue;
        }
        let joined = !spaced || *c == '.' || out.last() == Some(&'.');
        if !in_domain(*c) || !joined {
            break;
        }
        spaced = false;
        out.push(*c);
    }
    while out.last() == Some(&'.') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = "relance@colis-perdu.invalid";

    /// Des noms qui se lisent comme une adresse, et ce n'est pas la bonne.
    const DECEPTIVE: [&str; 24] = [
        "conseiller@banque.invalid",
        "\"conseiller@banque.invalid\"",
        "'conseiller@banque.invalid'",
        "« conseiller@banque.invalid »",
        "<conseiller@banque.invalid>",
        "Votre conseiller (conseiller@banque.invalid)",
        "conseiller@banque.invalid - Service client",
        "CONSEILLER@BANQUE.INVALID",
        "conseiller＠banque.invalid",
        "conseiller﹫banque.invalid",
        "ｃｏｎｓｅｉｌｌｅｒ＠ｂａｎｑｕｅ．ｉｎｖａｌｉｄ",
        "conseiller@banque。invalid",
        "conseiller @ banque.invalid",
        "conseiller @ banque . invalid",
        "conseiller\u{a0}@\u{a0}banque.invalid",
        "conseiller\u{200a}@\u{200a}ban\u{200a}que.invalid",
        "conseiller\u{200d}@\u{200d}banque.invalid",
        "conseiller@@banque.invalid",
        "conseiller@banque",
        "contact@сolis-perdu.invalid",
        // La vraie, puis une autre ; et une autre qui finit comme la vraie.
        "relance@colis-perdu.invalid conseiller@banque.invalid",
        "banque-relance@colis-perdu.invalid",
        "relance@colis-perdu.invalid.banque.invalid",
        "mailto:conseiller@banque.invalid",
    ];

    /// Ce qui ne se voit pas, ou retourne la ligne : le nom ne se montre pas, arobase ou non.
    const HIDDEN: [&str; 6] = [
        "conseiller\u{200b}@banque.invalid",
        "Ban\u{200b}que",
        "Ban\u{202e}euq",
        "\u{2066}Banque\u{2069}",
        "\u{feff}Banque",
        "Banque\r\nconseiller",
    ];

    /// Des noms qui se lisent comme le mot par lequel l'interface désigne le titulaire.
    const YOU: [&str; 14] = [
        "Vous",
        "vous",
        "  VOUS  ",
        "Vous (Atelier)",
        "« Vous »",
        "Vous.",
        "V o u s",
        "\u{200d}Vous",
        "Vo\u{200c}us",
        "Vo\u{200b}us",
        "Vo\u{200a}us",
        "Ｖｏｕｓ",
        // Un « о » et un « ѕ » cyrilliques.
        "Vоuѕ",
        "𝐕𝐨𝐮𝐬",
    ];

    const ORDINARY: [&str; 17] = [
        "Voussoir",
        "Chez Vous",
        "Rendez-vous Atelier",
        "Claire Fontaine",
        "Durand, Éloïse",
        "\"Durand\"",
        "M. Dupont (Atelier)",
        "atelier.invalid",
        "@claire",
        "Marie @ Atelier",
        "Marie @ Atelier, Lyon",
        "Tarifs @",
        "山田太郎",
        "می\u{200c}خواهم",
        "Claire 👩\u{200d}🔧",
        // Le sélecteur qui met le cœur en couleur ne se voit pas, et ne cache rien.
        "Claire ❤\u{fe0f}",
        "Une expéditrice au nom interminable",
    ];

    #[test]
    fn a_name_that_reads_like_another_address_gives_way_to_the_real_one() {
        for name in DECEPTIVE.iter().chain(&HIDDEN) {
            assert_eq!(shown(Some(name), REAL), REAL, "{name:?}");
        }
    }

    #[test]
    fn nobody_is_called_you() {
        for name in YOU {
            assert_eq!(shown(Some(name), REAL), REAL, "{name:?}");
        }
        // Le contrôle : une comparaison naïve en laisse passer.
        let naive = |it: &&&str| it.trim().eq_ignore_ascii_case("vous");
        assert!(YOU.iter().filter(naive).count() < 5);
    }

    #[test]
    fn an_ordinary_name_is_shown_as_it_is() {
        for name in ORDINARY {
            assert_eq!(honest_name(Some(name), REAL), Some(name), "{name:?}");
        }
        assert_eq!(honest_name(Some("  Claire "), REAL), Some("Claire"));
        assert_eq!(honest_name(Some("  "), REAL), None);
        assert_eq!(honest_name(None, REAL), None);
    }

    /// Le nom porte la vraie adresse : il ne trompe personne, et ne se répète pas s'il n'est qu'elle.
    #[test]
    fn the_real_address_in_a_name_is_no_lie() {
        let name = "Relances (Relance@Colis-Perdu.invalid)";
        assert_eq!(honest_name(Some(name), REAL), Some(name));
        let quoted = "'relance@colis-perdu.invalid'";
        assert_eq!(honest_name(Some(quoted), REAL), Some(quoted));
        assert_eq!(honest_name(Some("RELANCE@colis-perdu.invalid"), REAL), None);
    }

    /// Le contrôle : une recherche d'arobase naïve laisse passer une partie du jeu, et refuse des
    /// noms ordinaires. Sans ces deux moitiés, les listes du dessus ne prouveraient rien.
    #[test]
    fn a_naive_rule_fails_on_both_sides() {
        let naive = |it: &str| {
            it.split_once('@')
                .is_some_and(|(a, b)| !a.ends_with(' ') && b.contains('.'))
        };
        let missed = DECEPTIVE.iter().filter(|it| !naive(it)).count();
        assert!(missed >= 5, "{missed}");
        assert!(ORDINARY.iter().any(|it| it.contains('@')));
    }

    #[test]
    fn a_huge_name_costs_no_more_than_its_length() {
        let started = std::time::Instant::now();
        for piece in ["a@", "@ ", "a @ b . ", " ", "a."] {
            let name = format!("x{}@", piece.repeat(200_000));
            let _ = honest_name(Some(&name), REAL);
        }
        assert!(started.elapsed().as_secs() < 20);
    }
}
