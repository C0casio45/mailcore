//! Lecture de `prefs.js` : mettre une **adresse** sur chaque compte au lieu d'un nom de serveur.
//!
//! ## Pourquoi c'est nécessaire
//!
//! Thunderbird nomme les répertoires de comptes d'après le serveur IMAP, en dédupliquant :
//! `ImapMail/imap.gmail.com`, `imap.gmail-1.com`, `imap.gmail-2.com`… Sur le profil réel, ça
//! donne onze comptes dont quatre s'appellent une variation de `imap.gmail.com`, et chacun a
//! son `INBOX`. Le nom de répertoire ne permet donc **pas** de savoir de quelle boîte on
//! regarde la réception.
//!
//! L'adresse, elle, est dans la configuration du profil. Ce module va la chercher.
//!
//! ## La clé de jointure
//!
//! `mail.server.serverN.directory-rel` vaut `[ProfD]ImapMail/<répertoire>` : c'est exactement
//! le répertoire que le parcours de [`crate::tree`] rencontre. La clé garde les deux segments :
//! `Mail/hote` et `ImapMail/hote` sont deux comptes. La jointure est donc exacte,
//! pas heuristique — et elle survit aux suffixes de déduplication, contrairement à une
//! comparaison de noms d'hôtes.
//!
//! ## L'ordre des sources
//!
//! 1. `mail.identity.idN.useremail` — l'adresse déclarée de l'identité. Sémantiquement la
//!    bonne : c'est « l'adresse de ce compte ».
//! 2. `mail.server.serverN.userName` — souvent l'adresse elle aussi, mais pas toujours : sur
//!    un serveur personnel, l'identifiant peut être un simple `tom`.
//! 3. `mail.server.serverN.name` — le libellé que l'utilisateur a donné.
//! 4. Rien : l'appelant garde le nom de répertoire. `Local Folders` et les dossiers
//!    virtuels n'ont pas d'adresse, et leur inventer une serait pire que de ne rien changer.
//!
//! ## Ce qu'on ne lit pas
//!
//! `prefs.js` contient aussi des jetons OAuth, des identifiants clients et des réglages de
//! filtres. Ce module ne retient **que** les clés énumérées ci-dessus, et ne journalise jamais
//! une valeur : un fichier de préférences est une pièce sensible, et il n'y a aucune raison
//! d'en faire transiter plus que le strict nécessaire.
//!
//! Lecture seule, comme tout ce qui touche au profil (règle 1 du `CLAUDE.md`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Taille maximale lue de `prefs.js`.
///
/// 8 Mio : un `prefs.js` réel fait quelques dizaines de kilo-octets. Le plafond existe pour
/// qu'un fichier aberrant — corrompu, ou pas un `prefs.js` du tout — ne fasse pas allouer sans
/// borne.
const MAX_PREFS: u64 = 8 * 1024 * 1024;

/// Ce que `prefs.js` dit d'un compte.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Account {
    /// L'adresse, quand on a su la trouver.
    pub label: Option<String>,
    /// Le type de serveur déclaré : `imap`, `pop3`, `rss`, `none`…
    ///
    /// C'est l'information **autoritative** pour reconnaître un compte de flux RSS. Le nom
    /// du répertoire — `Mail/Feeds` — ne serait qu'une devinette, et une devinette sur le nom
    /// d'un répertoire est exactement ce que `docs/PHASE-1.md` interdit.
    pub kind: Option<String>,
}

impl Account {
    /// Vrai si ce compte est un agrégateur de flux et non une boîte mail.
    #[must_use]
    pub fn is_feed(&self) -> bool {
        self.kind.as_deref() == Some("rss")
    }
}

/// Les comptes que `prefs.js` déclare.
#[derive(Debug, Clone, Default)]
pub struct Accounts {
    /// Par chemin relatif au profil : `ImapMail/imap.exemple.fr`.
    by_path: HashMap<String, Account>,
    /// Combien de comptes de courrier rangent leurs dossiers ailleurs que dans le profil, où le
    /// parcours ne va pas.
    pub elsewhere: u64,
}

impl Accounts {
    /// Le compte dont les dossiers sont dans `directory`, sous la racine `root` du profil.
    #[must_use]
    pub fn get(&self, root: &str, directory: &str) -> Option<&Account> {
        self.by_path.get(&format!("{root}/{directory}"))
    }

    /// Vrai si aucun compte du profil n'est déclaré.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty()
    }
}

/// Les comptes déclarés du profil.
///
/// Vide si `prefs.js` est absent ou illisible : ce n'est pas une erreur. Un profil sans
/// préférences lisibles s'importe très bien, avec des comptes nommés d'après leur répertoire —
/// ce qui était le comportement avant ce module.
#[must_use]
pub fn accounts(profile: &Path) -> Accounts {
    read(profile).map_or_else(Accounts::default, |it| accounts_from(&it))
}

/// Le contenu de `prefs.js`, borné et en lecture seule.
fn read(profile: &Path) -> Option<String> {
    let path = profile.join("prefs.js");
    let Ok(meta) = std::fs::metadata(&path) else {
        tracing::debug!("prefs.js absent : les comptes garderont leur nom de répertoire");
        return None;
    };
    if meta.len() > MAX_PREFS {
        tracing::warn!(octets = meta.len(), "prefs.js anormalement gros, ignoré");
        return None;
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        // Encodage inattendu, verrou, permissions : on continue sans.
        tracing::debug!("prefs.js illisible : les comptes garderont leur nom de répertoire");
        return None;
    };
    Some(text)
}

/// Extrait les comptes d'un contenu de `prefs.js`.
///
/// Séparé de la lecture du fichier pour être testable sur des cas tordus sans toucher au
/// disque — et il y en a, voir les tests.
#[must_use]
pub fn accounts_from(text: &str) -> Accounts {
    let prefs = parse(text);

    // `mail.accountmanager.accounts` est l'ordre d'affichage de Thunderbird. On le suit quand
    // il est là, mais on ne s'y fie pas : un compte absent de cette liste existe quand même
    // sur le disque, et il vaut mieux le nommer correctement que pas du tout.
    let declared: Vec<String> = prefs
        .get("mail.accountmanager.accounts")
        .map(|list| {
            list.split(',')
                .map(str::trim)
                .filter(|it| !it.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let discovered: Vec<String> = prefs
        .keys()
        .filter_map(|key| {
            key.strip_prefix("mail.account.")
                .and_then(|rest| rest.strip_suffix(".server"))
                .map(str::to_owned)
        })
        .collect();

    let mut out = Accounts::default();
    let mut seen = HashSet::new();
    for account in declared.iter().chain(discovered.iter()) {
        if !seen.insert(account) {
            continue;
        }
        let Some(server) = prefs.get(&format!("mail.account.{account}.server")) else {
            continue;
        };
        let kind = prefs
            .get(&format!("mail.server.{server}.type"))
            .map(String::as_str)
            .map(str::trim)
            .filter(|it| !it.is_empty())
            .map(str::to_lowercase);

        let Some(directory) = prefs.get(&format!("mail.server.{server}.directory-rel")) else {
            continue;
        };
        let Some(path) = in_profile(directory) else {
            // Ni les forums ni la messagerie instantanée, qui ne sont pas du courrier.
            if matches!(kind.as_deref(), Some("imap" | "pop3" | "none")) {
                out.elsewhere += 1;
            }
            continue;
        };

        // La première source qui répond gagne, et on ne réécrit pas une entrée déjà posée :
        // `declared` passe avant `discovered`, donc l'ordre de Thunderbird est respecté.
        if out.by_path.contains_key(&path) {
            continue;
        }

        let identity = prefs
            .get(&format!("mail.account.{account}.identities"))
            .and_then(|list| list.split(',').map(str::trim).find(|it| !it.is_empty()));

        // Les replis sur le serveur ne valent que pour un compte qui parle à un serveur de
        // courrier. Découvert sur le profil réel : `Local Folders` porte
        // `userName = "nobody"` — la valeur factice de Thunderbird — et le compte s'est
        // affiché « nobody » pendant un temps. Une adresse n'existe que là où il y a une
        // boîte distante ; ailleurs, le nom de répertoire est plus honnête.
        let talks_to_a_server = matches!(kind.as_deref(), Some("imap" | "pop3"));

        let label = identity
            .and_then(|id| prefs.get(&format!("mail.identity.{id}.useremail")))
            .or_else(|| {
                talks_to_a_server.then(|| {
                    prefs
                        .get(&format!("mail.server.{server}.userName"))
                        .or_else(|| prefs.get(&format!("mail.server.{server}.name")))
                })?
            })
            .map(String::as_str)
            .map(str::trim)
            .filter(|it| !it.is_empty())
            .map(str::to_owned);

        // Une entrée est posée même sans adresse : le **type** vaut à lui seul le détour,
        // puisque c'est lui qui dit qu'un compte est un agrégateur de flux.
        if label.is_some() || kind.is_some() {
            out.by_path.insert(path, Account { label, kind });
        }
    }

    tracing::debug!(comptes = out.by_path.len(), "comptes lus depuis prefs.js");
    out
}

/// Un serveur, tel que Thunderbird le décrit. **`security` est à `None` quand il n'est pas chiffré** :
/// ce mode-là n'est pas repris.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Le nom d'hôte.
    pub host: String,
    /// Le port, quand il n'est pas celui d'usage.
    pub port: Option<u16>,
    /// `tls` ou `starttls`.
    pub security: Option<&'static str>,
}

/// De quoi redéclarer un compte IMAP sans rien retaper que son mot de passe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    /// L'adresse.
    pub address: String,
    /// L'identifiant présenté au serveur.
    pub username: String,
    /// Connexion par le navigateur, et non par mot de passe.
    pub oauth: bool,
    /// Le serveur de réception.
    pub reading: Endpoint,
    /// Le serveur d'envoi **que Thunderbird nomme** pour cette adresse, jamais déduit de l'autre.
    /// `None` aussi quand il n'est pas chiffré, ou qu'il demande un autre identifiant.
    pub sending: Option<Endpoint>,
}

/// Les comptes IMAP d'un profil. Vide si `prefs.js` ne se lit pas, comme [`accounts`].
#[must_use]
pub fn mailboxes(profile: &Path) -> Vec<Mailbox> {
    read(profile).map_or_else(Vec::new, |it| mailboxes_from(&it))
}

/// Les comptes IMAP d'un contenu de `prefs.js`, dans l'ordre de Thunderbird. Rien d'autre n'en sort :
/// ni mot de passe, ni jeton.
#[must_use]
pub fn mailboxes_from(text: &str) -> Vec<Mailbox> {
    let prefs = pairs(text, true);
    let get = |key: String| {
        prefs
            .get(&key)
            .map(|it| it.trim())
            .filter(|it| !it.is_empty())
    };
    // Une valeur va dans une adresse, un nom d'hôte ou une ligne d'écran.
    let clean = |it: &str| !it.contains(|c: char| c.is_control() || c.is_whitespace());
    let port = |key: String| {
        get(key)
            .and_then(|it| it.parse().ok())
            .filter(|it| *it != 0)
    };

    let mut out: Vec<Mailbox> = Vec::new();
    let declared = prefs.get("mail.accountmanager.accounts");
    for account in declared.iter().flat_map(|it| it.split(',')).map(str::trim) {
        let Some(server) = get(format!("mail.account.{account}.server")) else {
            continue;
        };
        let of = |key: &str| get(format!("mail.server.{server}.{key}"));
        if of("type") != Some("imap") {
            continue;
        }
        let Some((host, username)) = of("hostname").zip(of("userName")) else {
            continue;
        };
        let identity = get(format!("mail.account.{account}.identities"))
            .and_then(|it| it.split(',').map(str::trim).find(|it| !it.is_empty()));
        let address = identity
            .and_then(|it| get(format!("mail.identity.{it}.useremail")))
            .unwrap_or(username);
        if ![host, username, address].into_iter().all(clean) || !address.contains('@') {
            continue;
        }

        let smtp = identity
            .and_then(|it| get(format!("mail.identity.{it}.smtpServer")))
            .or_else(|| get("mail.smtp.defaultserver".to_owned()));
        let sending = smtp.and_then(|smtp| {
            let of = |key: &str| get(format!("mail.smtpserver.{smtp}.{key}"));
            let security = match of("try_ssl") {
                Some("3") => "tls",
                Some("2") => "starttls",
                _ => return None,
            };
            let same = of("username").is_none_or(|it| it == username);
            let host = of("hostname").filter(|it| same && clean(it))?;
            Some(Endpoint {
                host: host.to_owned(),
                port: port(format!("mail.smtpserver.{smtp}.port")),
                security: Some(security),
            })
        });
        let found = Mailbox {
            address: address.to_owned(),
            username: username.to_owned(),
            oauth: of("authMethod") == Some("10"),
            reading: Endpoint {
                host: host.to_owned(),
                port: port(format!("mail.server.{server}.port")),
                security: match of("socketType") {
                    Some("3") => Some("tls"),
                    Some("2") => Some("starttls"),
                    _ => None,
                },
            },
            sending,
        };
        if !out.contains(&found) {
            out.push(found);
        }
    }
    out
}

/// La clé d'un `directory-rel` : `[ProfD]ImapMail/hote` donne `ImapMail/hote`, quel que soit le
/// séparateur. `None` quand le compte n'est pas à un endroit que [`crate::tree`] parcourt.
fn in_profile(directory: &str) -> Option<String> {
    let mut segments = directory
        .trim()
        .strip_prefix("[ProfD]")?
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|it| !it.is_empty());
    let (first, name) = (segments.next()?, segments.next()?);
    let root = crate::tree::ACCOUNT_ROOTS
        .iter()
        .find(|it| it.eq_ignore_ascii_case(first))?;
    segments.next().is_none().then(|| format!("{root}/{name}"))
}

/// Les paires `user_pref("clé", "valeur")` d'un `prefs.js`, valeurs de chaîne seulement : rien de ce
/// que [`accounts_from`] cherche n'est un nombre.
fn parse(text: &str) -> HashMap<String, String> {
    pairs(text, false)
}

/// Les mêmes, avec les nombres tels qu'écrits — un port, un mode de chiffrement. Les booléens restent
/// ignorés.
fn pairs(text: &str, numbers: bool) -> HashMap<String, String> {
    let mut out = HashMap::new();

    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("user_pref(") else {
            continue;
        };
        let Some((key, rest)) = quoted(rest) else {
            continue;
        };
        // Entre la clé et la valeur : `, `. Tolérer l'absence d'espace et les espaces en trop.
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(',') else {
            continue;
        };
        let rest = rest.trim_start();
        let digits = rest.find(|it: char| !it.is_ascii_digit()).unwrap_or(0);
        if digits > 0 {
            if numbers {
                out.insert(key, rest[..digits].to_owned());
            }
        } else if let Some((value, _)) = quoted(rest) {
            out.insert(key, value);
        }
    }

    out
}

/// Lit une chaîne entre guillemets doubles au début de `input`, et rend le reste.
///
/// Gère les échappements `\\` et `\"` que Thunderbird écrit dans les chemins Windows. Une
/// chaîne non terminée rend `None` plutôt que d'avaler la fin du fichier.
fn quoted(input: &str) -> Option<(String, &str)> {
    let mut chars = input.char_indices();
    if chars.next()?.1 != '"' {
        return None;
    }

    let mut value = String::new();
    let mut escaped = false;
    for (offset, character) in chars {
        if escaped {
            // Seuls les échappements qu'on rencontre réellement sont traduits ; les autres
            // sont rendus tels quels, antislash compris, plutôt que perdus en silence.
            match character {
                '\\' => value.push('\\'),
                '"' => value.push('"'),
                'n' => value.push('\n'),
                't' => value.push('\t'),
                other => {
                    value.push('\\');
                    value.push(other);
                }
            }
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => return Some((value, &input[offset + 1..])),
            other => value.push(other),
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Un extrait fidèle au profil réel, adresses changées.
    const REAL: &str = r#"
user_pref("mail.accountmanager.accounts", "account1,account2,account3");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.account.account1.identities", "id1");
user_pref("mail.server.server1.directory", "C:\\Users\\x\\Thunderbird\\ImapMail\\outlook.office365.com");
user_pref("mail.server.server1.directory-rel", "[ProfD]ImapMail/outlook.office365.com");
user_pref("mail.server.server1.hostname", "outlook.office365.com");
user_pref("mail.server.server1.userName", "etudiant@ecole.invalid");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.identity.id1.useremail", "etudiant@ecole.invalid");
user_pref("mail.account.account2.server", "server2");
user_pref("mail.account.account2.identities", "id2");
user_pref("mail.server.server2.directory-rel", "[ProfD]ImapMail/imap.gmail-1.com");
user_pref("mail.server.server2.userName", "autre@gmail.com");
user_pref("mail.identity.id2.useremail", "autre@gmail.com");
user_pref("mail.account.account3.server", "server3");
user_pref("mail.server.server3.directory-rel", "[ProfD]Mail/Local Folders");
user_pref("mail.server.server3.type", "none");
user_pref("mail.server.server1.port", 993);
user_pref("mail.server.server1.login_at_startup", true);
"#;

    /// Tout sauf le mot de passe se reprend, et seulement ce qui est chiffré et écrit en toutes
    /// lettres.
    #[test]
    fn a_mailbox_comes_with_its_two_servers_and_never_in_the_clear() {
        let text = |ssl: &str, socket: &str| {
            format!(
                r#"
user_pref("mail.accountmanager.accounts", "account1,account2,account3");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.account.account1.identities", "id1");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.hostname", "imap.chorale.invalid");
user_pref("mail.server.server1.userName", "dominique@chorale.invalid");
user_pref("mail.server.server1.port", 993);
user_pref("mail.server.server1.socketType", {socket});
user_pref("mail.server.server1.authMethod", 3);
user_pref("mail.identity.id1.useremail", "dominique@chorale.invalid");
user_pref("mail.identity.id1.smtpServer", "smtp1");
user_pref("mail.smtpserver.smtp1.hostname", "envoi.chorale.invalid");
user_pref("mail.smtpserver.smtp1.port", 587);
user_pref("mail.smtpserver.smtp1.try_ssl", {ssl});
user_pref("mail.account.account2.server", "server2");
user_pref("mail.server.server2.type", "none");
user_pref("mail.server.server2.hostname", "Local Folders");
user_pref("mail.server.server2.userName", "nobody");
user_pref("mail.account.account3.server", "server3");
user_pref("mail.server.server3.type", "imap");
user_pref("mail.server.server3.hostname", "imap.piege.invalid\nautre");
user_pref("mail.server.server3.userName", "x@piege.invalid");
"#
            )
        };
        let found = mailboxes_from(&text("2", "3"));
        let expected = Mailbox {
            address: "dominique@chorale.invalid".to_owned(),
            username: "dominique@chorale.invalid".to_owned(),
            oauth: false,
            reading: Endpoint {
                host: "imap.chorale.invalid".to_owned(),
                port: Some(993),
                security: Some("tls"),
            },
            sending: Some(Endpoint {
                host: "envoi.chorale.invalid".to_owned(),
                port: Some(587),
                security: Some("starttls"),
            }),
        };
        assert_eq!(found, [expected]);
        // En clair, ou « si possible » : l'envoi n'est pas repris, et la réception dit qu'elle ne
        // sait pas.
        for clear in ["0", "1"] {
            let found = mailboxes_from(&text(clear, clear));
            assert_eq!(found[0].sending, None);
            assert_eq!(found[0].reading.security, None);
        }
        // Un envoi qui demande un autre identifiant ne marcherait pas avec le nôtre.
        let other = text("2", "3") + "user_pref(\"mail.smtpserver.smtp1.username\", \"relais\");\n";
        assert_eq!(mailboxes_from(&other)[0].sending, None);
        assert!(mailboxes_from("user_pref(\"mail.server.s.port\", ").is_empty());
    }

    #[test]
    fn the_address_replaces_the_server_directory_name() {
        // Le point de tout le module : `imap.gmail-1.com` devient une adresse.
        let accounts = accounts_from(REAL);
        assert_eq!(
            accounts
                .get("ImapMail", "outlook.office365.com")
                .and_then(|it| it.label.as_deref()),
            Some("etudiant@ecole.invalid")
        );
        assert_eq!(
            accounts
                .get("ImapMail", "imap.gmail-1.com")
                .and_then(|it| it.label.as_deref()),
            Some("autre@gmail.com")
        );
    }

    #[test]
    fn an_account_without_an_address_gets_no_label_but_keeps_its_type() {
        // `Local Folders` n'a pas d'adresse. Lui en inventer une serait pire que de laisser
        // l'appelant garder le nom de répertoire — mais son **type** vaut le détour, puisque
        // c'est ce champ qui distingue un agrégateur de flux d'une boîte mail.
        let accounts = accounts_from(REAL);
        let local = accounts
            .get("Mail", "Local Folders")
            .expect("le type est connu");
        assert_eq!(local.label, None);
        assert_eq!(local.kind.as_deref(), Some("none"));
        assert!(!local.is_feed());
    }

    #[test]
    fn two_accounts_with_the_same_directory_name_stay_two() {
        let accounts = accounts_from(
            r#"
user_pref("mail.accountmanager.accounts", "account1,account2");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.directory-rel", "[ProfD]Mail/hote.invalid");
user_pref("mail.server.server1.type", "pop3");
user_pref("mail.server.server1.userName", "un@hote.invalid");
user_pref("mail.account.account2.server", "server2");
user_pref("mail.server.server2.directory-rel", "[ProfD]ImapMail/hote.invalid");
user_pref("mail.server.server2.type", "imap");
user_pref("mail.server.server2.userName", "deux@hote.invalid");
"#,
        );
        for (root, address) in [
            ("Mail", "un@hote.invalid"),
            ("ImapMail", "deux@hote.invalid"),
        ] {
            let account = accounts.get(root, "hote.invalid").unwrap();
            assert_eq!(account.label.as_deref(), Some(address));
        }
        assert_eq!(accounts.elsewhere, 0);
    }

    #[test]
    fn a_mail_account_kept_outside_the_profile_is_counted_once() {
        let accounts = accounts_from(
            r#"
user_pref("mail.accountmanager.accounts", "account1,account2,account3");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.directory-rel", "[ProfD]../../courrier/hote.invalid");
user_pref("mail.server.server1.type", "pop3");
user_pref("mail.account.account2.server", "server2");
user_pref("mail.server.server2.directory-rel", "[ProfD]News/forum.invalid");
user_pref("mail.server.server2.type", "nntp");
user_pref("mail.account.account3.server", "server3");
user_pref("mail.server.server3.directory-rel", "[ProfD]Mail/hote.invalid");
user_pref("mail.server.server3.type", "none");
"#,
        );
        assert_eq!(accounts.elsewhere, 1);
        assert!(accounts.get("Mail", "hote.invalid").is_some());
    }

    #[test]
    fn a_feed_account_is_recognised_by_its_declared_type() {
        // Jamais par le nom du répertoire : `docs/PHASE-1.md` interdit de supposer quoi que ce
        // soit sur un nom de fichier, et rien n'oblige Thunderbird à l'appeler `Feeds`.
        let accounts = accounts_from(
            r#"
user_pref("mail.accountmanager.accounts", "account9");
user_pref("mail.account.account9.server", "server9");
user_pref("mail.server.server9.directory-rel", "[ProfD]Mail/un nom quelconque");
user_pref("mail.server.server9.type", "rss");
"#,
        );
        let feeds = accounts
            .get("Mail", "un nom quelconque")
            .expect("compte trouvé");
        assert!(feeds.is_feed());
        assert_eq!(feeds.label, None);
    }

    #[test]
    fn a_directory_named_feeds_is_not_a_feed_account_by_itself() {
        // L'inverse du test précédent : le nom ne décide de rien. Un compte IMAP que
        // quelqu'un aurait appelé « Feeds » reste du courrier.
        let accounts = accounts_from(
            r#"
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.directory-rel", "[ProfD]ImapMail/Feeds");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.userName", "boite@exemple.fr");
"#,
        );
        let account = accounts.get("ImapMail", "Feeds").expect("compte trouvé");
        assert!(!account.is_feed());
        assert_eq!(account.label.as_deref(), Some("boite@exemple.fr"));
    }

    #[test]
    fn the_identity_wins_over_the_login_name() {
        // Sur un serveur personnel, l'identifiant peut être un simple `tom` : c'est l'adresse
        // de l'identité qui est la bonne réponse.
        let accounts = accounts_from(
            r#"
user_pref("mail.accountmanager.accounts", "account1");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.account.account1.identities", "id1");
user_pref("mail.server.server1.directory-rel", "[ProfD]ImapMail/mail.exemple.fr");
user_pref("mail.server.server1.userName", "tom");
user_pref("mail.identity.id1.useremail", "tom@exemple.fr");
"#,
        );
        assert_eq!(
            accounts
                .get("ImapMail", "mail.exemple.fr")
                .and_then(|it| it.label.as_deref()),
            Some("tom@exemple.fr")
        );
    }

    #[test]
    fn the_placeholder_login_of_local_folders_is_not_taken_for_an_address() {
        // Vu sur le profil réel : `Local Folders` porte `userName = "nobody"`, la valeur
        // factice de Thunderbird, et le compte s'affichait « nobody ». Une adresse n'existe
        // que là où il y a une boîte distante — ailleurs, le nom de répertoire est plus
        // honnête que le premier champ qui traîne.
        let accounts = accounts_from(
            r#"
user_pref("mail.accountmanager.accounts", "account1");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.directory-rel", "[ProfD]Mail/Local Folders");
user_pref("mail.server.server1.userName", "nobody");
user_pref("mail.server.server1.name", "Local Folders");
user_pref("mail.server.server1.type", "none");
"#,
        );
        let local = accounts
            .get("Mail", "Local Folders")
            .expect("compte trouvé");
        assert_eq!(local.label, None, "un libellé factice a été retenu");
        assert_eq!(local.kind.as_deref(), Some("none"));
    }

    #[test]
    fn an_identity_address_is_accepted_even_without_a_mail_server() {
        // L'inverse : une adresse **déclarée par une identité** est une vraie adresse, quel
        // que soit le type de serveur. C'est un choix explicite de l'utilisateur, pas un
        // champ technique qu'on interprète.
        let accounts = accounts_from(
            r#"
user_pref("mail.account.account1.server", "server1");
user_pref("mail.account.account1.identities", "id1");
user_pref("mail.server.server1.directory-rel", "[ProfD]Mail/Sauvegardes");
user_pref("mail.server.server1.type", "none");
user_pref("mail.identity.id1.useremail", "archives@exemple.fr");
"#,
        );
        assert_eq!(
            accounts
                .get("Mail", "Sauvegardes")
                .and_then(|it| it.label.as_deref()),
            Some("archives@exemple.fr")
        );
    }

    #[test]
    fn the_login_name_is_used_when_there_is_no_identity() {
        let accounts = accounts_from(
            r#"
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.directory-rel", "[ProfD]ImapMail/vieux.serveur.fr");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.userName", "boite@vieux.serveur.fr");
"#,
        );
        assert_eq!(
            accounts
                .get("ImapMail", "vieux.serveur.fr")
                .and_then(|it| it.label.as_deref()),
            Some("boite@vieux.serveur.fr")
        );
    }

    #[test]
    fn a_server_without_a_declared_type_gets_no_fallback_label() {
        // Choix conservateur, et il mérite d'être écrit : Thunderbird écrit toujours le type
        // d'un compte réel. Son absence veut dire qu'on regarde une déclaration incomplète,
        // et adopter un `userName` qu'on ne sait pas interpréter est ce qui a produit
        // « nobody ».
        let accounts = accounts_from(
            r#"
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.directory-rel", "[ProfD]Mail/quelque-chose");
user_pref("mail.server.server1.userName", "peut-etre-pas-une-adresse");
"#,
        );
        // Le compte n'apparaît pas du tout : ni libellé, ni type à retenir.
        assert!(accounts.get("Mail", "quelque-chose").is_none());
    }

    #[test]
    fn an_account_missing_from_the_manager_list_is_still_named() {
        // Un compte présent sur le disque mais absent de `mail.accountmanager.accounts` — ça
        // arrive après une suppression incomplète. Mieux vaut le nommer que l'ignorer.
        let accounts = accounts_from(
            r#"
user_pref("mail.accountmanager.accounts", "account1");
user_pref("mail.account.account2.server", "server2");
user_pref("mail.server.server2.directory-rel", "[ProfD]ImapMail/orphelin.fr");
user_pref("mail.identity.id2.useremail", "vieux@orphelin.fr");
user_pref("mail.account.account2.identities", "id2");
"#,
        );
        assert_eq!(
            accounts
                .get("ImapMail", "orphelin.fr")
                .and_then(|it| it.label.as_deref()),
            Some("vieux@orphelin.fr")
        );
    }

    #[test]
    fn windows_path_escapes_are_decoded() {
        let (value, rest) = quoted(r#""C:\\Users\\x\\Mail", true);"#).unwrap();
        assert_eq!(value, r"C:\Users\x\Mail");
        assert!(rest.starts_with(','));
    }

    #[test]
    fn numbers_and_booleans_are_ignored_rather_than_guessed() {
        let prefs = parse(REAL);
        assert!(!prefs.contains_key("mail.server.server1.port"));
        assert!(!prefs.contains_key("mail.server.server1.login_at_startup"));
    }

    // --- Entrée hostile et malformée : la règle du CLAUDE.md ---

    #[test]
    fn malformed_input_yields_no_labels_rather_than_panicking() {
        for broken in [
            "",
            "user_pref(",
            "user_pref(\"",
            "user_pref(\"clé\"",
            "user_pref(\"clé\",",
            "user_pref(\"clé\", \"valeur non terminée",
            "user_pref(\"clé\\\", \"valeur\");",
            "pas du tout du javascript",
            "user_pref(\"mail.account.a.server\", \"s\");", // sans directory-rel
            "user_pref(\"mail.accountmanager.accounts\", \",,,\");",
            "\u{feff}user_pref(\"a\", \"b\");",
        ] {
            let accounts = accounts_from(broken);
            // Ce qui compte : ça termine, ça ne panique pas, et ça ne fabrique pas de libellé.
            assert!(accounts.is_empty(), "libellé inventé depuis {broken:?}");
        }
    }

    #[test]
    fn a_directory_ending_in_a_separator_still_yields_its_name() {
        assert_eq!(
            in_profile("[ProfD]ImapMail/compte/").as_deref(),
            Some("ImapMail/compte")
        );
        assert_eq!(
            in_profile("[ProfD]ImapMail\\compte").as_deref(),
            Some("ImapMail/compte")
        );
        for elsewhere in ["/", "", "[ProfD]", "[ProfD]Mail", "[ProfD]../Mail/compte"] {
            assert_eq!(in_profile(elsewhere), None, "{elsewhere}");
        }
    }

    #[test]
    fn a_pathological_file_terminates() {
        // Un `prefs.js` d'un million de lignes tronquées : le lecteur n'avance que vers
        // l'avant, ligne par ligne, donc il termine.
        let hostile = "user_pref(\"a\", \"b".repeat(50_000);
        let _ = accounts_from(&hostile);
        let deep = "\\".repeat(100_000);
        let _ = accounts_from(&format!("user_pref(\"a\", \"{deep}\");"));
    }
}
