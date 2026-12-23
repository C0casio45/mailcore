//! Les champs de destinataires : une seule façon de les écrire, une seule de les relire.
//!
//! ## Le nom affiché vient d'un tiers
//!
//! `Paul, pirate@exemple.invalid` est un nom d'affichage légal, choisi par celui qui écrit. Recopié
//! tel quel dans « Copie » puis découpé sur les virgules, il ajoute un destinataire. Deux moitiés
//! ferment ce piège, et il faut les deux : [`write`] cite le nom (RFC 5322 §3.2.4), et [`split`]
//! respecte les guillemets et les chevrons.
//!
//! [`one`] est pour ce qu'on sait être **une** boîte — une ligne de `messages.get`, une proposition du
//! carnet — y compris rendue par un démon d'avant la citation : elle ne découpe jamais.
//!
//! Rien ici ne valide une adresse : c'est `mailsmtp::compose::Address`, au moment de partir.

/// Ce qui oblige à citer un nom, ou à enfermer une adresse douteuse entre chevrons.
const SPECIAL: [char; 14] = [
    ',', ';', '<', '>', '"', '@', '\\', ':', '(', ')', '[', ']', '\r', '\n',
];

/// Où sont les séparateurs du champ, hors guillemets et chevrons.
fn separators(field: &str) -> impl Iterator<Item = usize> + '_ {
    let (mut quoted, mut escaped, mut bracketed) = (false, false, false);
    field.char_indices().filter_map(move |(at, c)| {
        if std::mem::take(&mut escaped) {
            return None;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '<' if !quoted => bracketed = true,
            '>' if !quoted => bracketed = false,
            ',' | ';' if !quoted && !bracketed => return Some(at),
            _ => {}
        }
        None
    })
}

/// Le dernier séparateur du champ : ce qui suit est ce que l'utilisateur est en train de taper.
#[must_use]
pub fn last_separator(field: &str) -> Option<usize> {
    separators(field).last()
}

/// Les destinataires d'un champ, tels qu'écrits, sans les vides.
#[must_use]
pub fn split(field: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    // Un séparateur fait un octet : `,` ou `;`.
    for at in separators(field) {
        out.push(&field[from..at]);
        from = at + 1;
    }
    out.push(&field[from..]);
    out.retain(|it| !it.trim().is_empty());
    out.iter_mut().for_each(|it| *it = it.trim());
    out
}

/// Le nom et l'adresse d'**une** boîte.
///
/// Le dernier chevron ouvrant fait foi : un nom peut en porter, une adresse non. Une forme qu'on ne
/// reconnaît pas est rendue entière comme adresse, et sera refusée au moment de partir.
#[must_use]
pub fn one(mailbox: &str) -> (Option<String>, String) {
    let mailbox = mailbox.trim();
    let Some((name, address)) = mailbox.strip_suffix('>').and_then(|it| it.rsplit_once('<')) else {
        return (None, mailbox.to_owned());
    };
    let name = unquoted(name.trim());
    (
        (!name.is_empty()).then_some(name),
        address.trim().to_owned(),
    )
}

/// Vrai si deux adresses nues sont la **même boîte** : la casse ne compte que dans le domaine.
///
/// RFC 5321 §2.4 : ce qui précède l'arobase appartient au serveur qui reçoit. L'enveloppe d'un envoi
/// et le brouillon qu'une annulation rend posent la même question, ici : un destinataire que l'une
/// compte et que l'autre confond disparaîtrait du message réécrit.
#[must_use]
pub fn same_mailbox(a: &str, b: &str) -> bool {
    let split = |it: &str| it.rfind('@').unwrap_or(0);
    let (local_a, domain_a) = a.split_at(split(a));
    let (local_b, domain_b) = b.split_at(split(b));
    local_a == local_b && domain_a.eq_ignore_ascii_case(domain_b)
}

/// Retire les guillemets d'un nom entièrement cité, et rien d'un autre.
fn unquoted(name: &str) -> String {
    let Some(inner) = name.strip_prefix('"').and_then(|it| it.strip_suffix('"')) else {
        return name.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for c in inner.chars() {
        if c == '\\' && !escaped {
            escaped = true;
            continue;
        }
        escaped = false;
        out.push(c);
    }
    out
}

/// Écrit une boîte pour un champ : `Marie <marie@exemple.fr>`, `"Dupont, Marie" <marie@exemple.fr>`,
/// ou l'adresse seule.
///
/// [`split`] y trouve toujours **une** boîte, et [`one`] y relit la même adresse. Une adresse qui
/// contient elle-même un séparateur reste entre chevrons : elle sera refusée, pas découpée.
#[must_use]
pub fn write(name: Option<&str>, address: &str) -> String {
    let clean = |it: &str| -> String {
        let spaced = it.chars().map(|c| if c.is_control() { ' ' } else { c });
        spaced.collect::<String>().trim().to_owned()
    };
    let address = clean(&address.replace(['<', '>', '"'], ""));
    let name = name.map(clean).unwrap_or_default();
    if name.is_empty() || name.eq_ignore_ascii_case(&address) {
        if address.contains([',', ';', '\\']) {
            return format!("<{address}>");
        }
        return address;
    }
    if name.contains(SPECIAL) {
        let name = name.replace('\\', r"\\").replace('"', "\\\"");
        return format!("\"{name}\" <{address}>");
    }
    format!("{name} <{address}>")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ce qu'un expéditeur peut mettre dans son nom pour s'ajouter un destinataire.
    const HOSTILE: [&str; 13] = [
        "Paul, pirate@exemple.invalid",
        "pirate@exemple.invalid, Paul",
        "Paul; pirate@exemple.invalid",
        "Paul <pirate@exemple.invalid>",
        "<pirate@exemple.invalid>, Paul",
        "Paul>, pirate@exemple.invalid, <x",
        "Paul \"le grand\", pirate@exemple.invalid",
        "Paul\", pirate@exemple.invalid, \"",
        "Paul\\\", pirate@exemple.invalid, \\",
        "\\",
        "\"",
        "Paul\r\nBcc: pirate@exemple.invalid",
        "pirate@exemple.invalid",
    ];

    fn addresses(field: &str) -> Vec<String> {
        split(field).into_iter().map(|it| one(it).1).collect()
    }

    #[test]
    fn a_hostile_name_makes_one_mailbox_and_the_right_one() {
        for name in HOSTILE {
            let written = write(Some(name), "paul@y.fr");
            assert_eq!(addresses(&written), ["paul@y.fr"], "{name:?} : {written}");
            assert!(!written.contains(['\r', '\n']), "{written:?}");
            // Au milieu d'autres, et relu deux fois.
            let field = format!("jean@x.fr, {written}; marie@z.fr, ");
            assert_eq!(
                addresses(&field),
                ["jean@x.fr", "paul@y.fr", "marie@z.fr"],
                "{field}"
            );
            let (read, address) = one(&written);
            assert_eq!(write(read.as_deref(), &address), written);
            // Rendu par un service qui ne citait pas : c'est une boîte, elle ne se découpe pas.
            assert_eq!(one(&format!("{name} <paul@y.fr>")).1, "paul@y.fr");
        }
    }

    /// Le contrôle : sans la citation, le même découpage trouve bien le pirate.
    #[test]
    fn the_same_names_unquoted_do_add_a_recipient() {
        let caught = HOSTILE
            .iter()
            .filter(|name| addresses(&format!("{name} <paul@y.fr>")) != ["paul@y.fr"])
            .count();
        assert!(
            caught >= 4,
            "{caught} noms seulement : le jeu ne prouve rien"
        );
        // Et la citation ne suffit pas à un découpage naïf.
        let written = write(Some(HOSTILE[0]), "paul@y.fr");
        assert_eq!(written.split([',', ';']).count(), 2);
    }

    #[test]
    fn ordinary_names_stay_readable() {
        for (name, address, written) in [
            (Some("Éloïse Durand"), "e@x.fr", "Éloïse Durand <e@x.fr>"),
            (
                Some("Durand, Éloïse"),
                "e@x.fr",
                "\"Durand, Éloïse\" <e@x.fr>",
            ),
            (Some("E@x.fr"), "e@x.fr", "e@x.fr"),
            (Some("  "), "e@x.fr", "e@x.fr"),
            (None, "e@x.fr", "e@x.fr"),
        ] {
            assert_eq!(write(name, address), written);
        }
        assert_eq!(
            one("\"Durand, Éloïse\" <e@x.fr>"),
            (Some("Durand, Éloïse".to_owned()), "e@x.fr".to_owned())
        );
    }

    #[test]
    fn a_broken_address_is_never_cut_into_good_ones() {
        // L'adresse vient d'un en-tête, donc d'un tiers elle aussi.
        for address in [
            "a@x.fr, pirate@z.fr",
            "a@x.fr>, pirate@z.fr",
            "a@x.fr;b@z.fr",
        ] {
            for name in [None, Some("Paul")] {
                let written = write(name, address);
                assert_eq!(split(&written).len(), 1, "{written}");
                assert!(one(&written).1.contains([',', ';']), "{written}");
            }
        }
    }

    #[test]
    fn a_field_being_typed_is_cut_where_the_eye_cuts_it() {
        assert_eq!(
            split("jean@x.fr; marie@y.fr ,, "),
            ["jean@x.fr", "marie@y.fr"]
        );
        assert!(split(" ; , ").is_empty());
        assert_eq!(last_separator("\"Durand, Luc\" <l@x.fr>, mar"), Some(22));
        assert_eq!(last_separator("\"Durand, Luc\" <l@x.fr>"), None);
        // Un guillemet jamais refermé garde tout ensemble : refusé, pas deviné.
        assert_eq!(split("\"Durand, l@x.fr").len(), 1);
    }
}
