//! Le nom d'un compte, court et lisible : « Atelier », et pas « imap.atelier.invalid ».
//!
//! Le service rend le nom que le compte porte dans le store : ce que l'utilisateur a choisi, ou à
//! défaut l'identifiant du serveur, donc une adresse ou un nom d'hôte. Le premier s'affiche tel
//! quel. Les autres se raccourcissent ici, à l'écran seulement : rien n'est écrit nulle part, et
//! l'adresse entière reste au survol.
//!
//! **Deux comptes n'ont jamais le même nom** : une ligne qui dirait « Gmail » pour deux boîtes
//! ferait répondre avec la mauvaise.

use mailapi::dto;

/// Ce qui précède le domaine dans un nom d'hôte, et qui ne dit rien du compte.
const HOST_PREFIXES: [&str; 8] = [
    "imap", "imaps", "mail", "smtp", "pop", "pop3", "webmail", "mx",
];

/// Les seconds niveaux que tout le monde partage : `exemple.co.uk` se nomme par `exemple`.
const SHARED: [&str; 7] = ["co", "com", "org", "net", "gouv", "ac", "asso"];

/// Un compte et son nom à l'écran.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Named {
    id: Option<i64>,
    /// Le nom du store, qui désigne aussi le compte quand le service ne donne pas de numéro.
    name: String,
    address: Option<String>,
    short: String,
    /// Il a des dossiers : c'est lui qu'on voit dans la colonne.
    shown: bool,
}

/// Les comptes connus.
#[derive(Debug, Default, Clone)]
pub struct Names(Vec<Named>);

impl Names {
    pub fn of(folders: &[dto::Folder], accounts: &[dto::Account]) -> Self {
        let mut all: Vec<Named> = Vec::new();
        for folder in folders {
            let same = |it: &Named| it.id == folder.account_id && it.name == folder.account;
            if !all.iter().any(same) {
                all.push(Named {
                    id: folder.account_id,
                    name: folder.account.clone(),
                    address: None,
                    short: String::new(),
                    shown: true,
                });
            }
        }
        for account in accounts {
            let same = |it: &&mut Named| match it.id {
                Some(id) => id == account.id,
                None => it.name == account.name,
            };
            match all.iter_mut().find(same) {
                Some(it) => it.address.clone_from(&account.address),
                None => all.push(Named {
                    id: Some(account.id),
                    name: account.name.clone(),
                    address: account.address.clone(),
                    short: String::new(),
                    shown: false,
                }),
            }
        }
        name_apart(&mut all);
        Self(all)
    }

    /// Plusieurs comptes ont des dossiers : il faut dire duquel on parle.
    pub fn several(&self) -> bool {
        self.0.iter().filter(|it| it.shown).count() > 1
    }

    /// Les noms courts des comptes qui ont des dossiers.
    pub fn shown(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(|it| it.shown)
            .map(|it| it.short.as_str())
    }

    fn find(&self, id: Option<i64>, name: &str) -> Option<&Named> {
        self.0
            .iter()
            .find(|it| it.id == id && (id.is_some() || it.name == name))
    }

    /// Le nom court de ce compte.
    pub fn short<'a>(&'a self, id: Option<i64>, name: &'a str) -> &'a str {
        self.find(id, name).map_or(name, |it| it.short.as_str())
    }

    /// Ce que le nom court abrège : l'adresse, ou le nom du store. Rien quand c'est le même.
    pub fn full(&self, id: Option<i64>, name: &str) -> Option<&str> {
        let it = self.find(id, name)?;
        let full = it.address.as_deref().unwrap_or(&it.name);
        (full != it.short).then_some(full)
    }

    /// L'adresse de ce compte. Jamais le nom de son serveur.
    pub fn address(&self, id: i64) -> Option<&str> {
        self.find(Some(id), "")?.address.as_deref()
    }

    /// Le compte dont c'est l'adresse.
    pub fn own(&self, address: &str) -> Option<&str> {
        let mine = |it: &&Named| {
            it.address
                .as_deref()
                .is_some_and(|mine| mine.eq_ignore_ascii_case(address))
        };
        self.0.iter().find(mine).map(|it| it.short.as_str())
    }
}

/// Donne à chaque compte un nom que nul autre ne porte, du plus court au plus sûr.
fn name_apart(all: &mut [Named]) {
    let choices: Vec<Vec<String>> = all
        .iter()
        .enumerate()
        .map(|(rank, it)| {
            let address = it.address.as_deref().or(Some(&it.name));
            let local = address.and_then(|it| it.split_once('@')).map(|it| it.0);
            let mut out = vec![base(it)];
            out.extend(local.filter(|it| !it.is_empty()).map(ToOwned::to_owned));
            out.push(it.name.clone());
            out.push(format!("{} ({})", it.name, rank + 1));
            out
        })
        .collect();
    let mut at = vec![0_usize; all.len()];
    loop {
        let shown: Vec<String> = choices
            .iter()
            .zip(&at)
            .map(|(them, at)| them[*at].to_lowercase())
            .collect();
        let twice = |rank: usize| shown.iter().filter(|it| **it == shown[rank]).count() > 1;
        let mut moved = false;
        for rank in 0..all.len() {
            if twice(rank) && at[rank] + 1 < choices[rank].len() {
                at[rank] += 1;
                moved = true;
            }
        }
        // Chaque tour avance au moins un compte dans une liste finie.
        if !moved {
            break;
        }
    }
    for ((it, them), at) in all.iter_mut().zip(choices).zip(at) {
        it.short = them.into_iter().nth(at).unwrap_or_default();
    }
}

/// Le nom le plus court qui se lise.
fn base(it: &Named) -> String {
    let name = it.name.trim();
    let technical = name.contains('@') || (name.contains('.') && !name.contains(' '));
    if !name.is_empty() && !technical {
        return name.to_owned();
    }
    it.address
        .as_deref()
        .and_then(domain_word)
        .or_else(|| domain_word(name))
        .unwrap_or_else(|| name.to_owned())
}

/// Le mot d'un domaine : `imap.atelier.fr` et `contact@atelier.fr` donnent « Atelier ».
fn domain_word(text: &str) -> Option<String> {
    let host = text.rsplit('@').next()?.trim_end_matches('.');
    let mut labels: Vec<&str> = host.split('.').filter(|it| !it.is_empty()).collect();
    // Une adresse IP n'a pas de mot.
    if labels
        .iter()
        .all(|it| it.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    while labels.len() > 2 && HOST_PREFIXES.contains(&labels[0].to_lowercase().as_str()) {
        labels.remove(0);
    }
    let last = labels.len().checked_sub(1)?;
    let mut at = last.saturating_sub(1);
    if at > 0 && labels[last].len() == 2 && SHARED.contains(&labels[at].to_lowercase().as_str()) {
        at -= 1;
    }
    let word = labels[at];
    // « gmx », « sfr » : un sigle.
    if word.chars().count() <= 3 {
        return Some(word.to_uppercase());
    }
    let mut chars = word.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().chain(chars).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: i64, name: &str, address: Option<&str>) -> dto::Account {
        dto::Account {
            id,
            name: name.to_owned(),
            address: address.map(ToOwned::to_owned),
            can_send: true,
            enabled: true,
        }
    }

    fn shorts(accounts: &[(&str, Option<&str>)]) -> Vec<String> {
        let accounts: Vec<dto::Account> = accounts
            .iter()
            .zip(1..)
            .map(|((name, address), id)| account(id, name, *address))
            .collect();
        let names = Names::of(&[], &accounts);
        names.0.iter().map(|it| it.short.clone()).collect()
    }

    #[test]
    fn a_technical_name_is_shortened_and_a_chosen_one_is_kept() {
        for (name, address, short) in [
            ("imap.atelier.invalid", None, "Atelier"),
            ("contact@atelier.invalid", None, "Atelier"),
            ("contact@mail.atelier.co.uk", None, "Atelier"),
            ("ssl0.ovh.net", Some("moi@perso.invalid"), "Perso"),
            ("moi@gmx.fr", None, "GMX"),
            ("imap.mairie.asso.fr", None, "Mairie"),
            ("imap.asso.fr", None, "ASSO"),
            ("localhost", None, "localhost"),
            ("192.168.1.2", None, "192.168.1.2"),
            // Choisis : on n'y touche pas.
            ("Perso", Some("moi@gmail.com"), "Perso"),
            ("M. Dupont", Some("moi@gmail.com"), "M. Dupont"),
        ] {
            let found = shorts(&[(name, address)]);
            assert!(
                found[0].eq_ignore_ascii_case(short),
                "{name} : {} au lieu de {short}",
                found[0]
            );
        }
        assert_eq!(shorts(&[("imap.atelier.invalid", None)]), ["Atelier"]);
    }

    /// La propriété : jamais deux fois le même nom, quoi que le store contienne.
    #[test]
    fn two_accounts_never_share_a_name() {
        let cases: [&[(&str, Option<&str>)]; 5] = [
            &[("tom@gmail.com", None), ("contact@gmail.com", None)],
            &[
                ("imap.a.fr", Some("tom@a.fr")),
                ("mail.a.fr", Some("tom@a.fr")),
            ],
            &[("Perso", None), ("perso", None), ("PERSO", None)],
            &[("", None), ("", None)],
            &[("x@tom.fr", None), ("tom@a.fr", None), ("tom@b.a.fr", None)],
        ];
        for case in cases {
            let mut found: Vec<String> = shorts(case).iter().map(|it| it.to_lowercase()).collect();
            found.sort();
            let all = found.len();
            found.dedup();
            assert_eq!(found.len(), all, "{case:?} : {found:?}");
        }
        assert_eq!(shorts(cases[0]), ["tom", "contact"]);
        // Le contrôle : sans la règle, ces deux-là s'appelleraient pareil.
        assert_eq!(
            domain_word("tom@gmail.com"),
            domain_word("contact@gmail.com")
        );
    }

    #[test]
    fn a_folder_and_its_account_are_one() {
        let folder = |id: Option<i64>, name: &str| dto::Folder {
            id: 9,
            account: name.to_owned(),
            account_id: id,
            path: "INBOX".to_owned(),
            kind: "inbox".to_owned(),
            total: 0,
            unread: 0,
        };
        let accounts = [
            account(1, "imap.atelier.invalid", Some("moi@atelier.invalid")),
            account(2, "Perso", None),
        ];
        let names = Names::of(&[folder(Some(1), "imap.atelier.invalid")], &accounts);
        assert!(!names.several(), "un seul compte a des dossiers");
        assert_eq!(names.own("Moi@Atelier.invalid"), Some("Atelier"));
        assert_eq!(names.own("autre@atelier.invalid"), None);
        assert_eq!(
            names.full(Some(1), "imap.atelier.invalid"),
            Some("moi@atelier.invalid")
        );
        assert_eq!(names.full(Some(2), "Perso"), None);
        // Un service ancien : pas de numéro.
        let names = Names::of(&[folder(None, "imap.atelier.invalid")], &accounts);
        assert_eq!(names.short(None, "imap.atelier.invalid"), "Atelier");
        // Un compte inconnu garde son nom.
        assert_eq!(names.short(Some(7), "neuf"), "neuf");
    }
}
