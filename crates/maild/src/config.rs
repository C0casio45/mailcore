//! Configuration du démon.
//!
//! Rien ici ne touche à des identifiants. Les mots de passe et jetons OAuth vont dans le
//! trousseau du système (Credential Manager sur Windows), jamais dans un fichier du profil
//! — `docs/PRIVACY.md`, section 7.
//!
//! Le **jeton d'API** suit la même règle côté client. Côté démon, il est lu depuis
//! l'environnement au démarrage et n'est jamais écrit sur le disque : un démon qui persiste
//! son propre secret crée un fichier de plus à protéger.

use std::net::SocketAddr;

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};

/// La variable d'environnement qui porte le jeton porteur.
pub const TOKEN_VAR: &str = "MAILCORE_TOKEN";

/// La variable du **second jeton**, facultatif : il n'ouvre que `/mcp`.
///
/// Pour un modèle, qui n'a besoin que de lire : le jeton de [`TOKEN_VAR`] ouvre aussi `/api`, donc
/// l'envoi et le déplacement. Absente ou vide, rien ne change.
pub const MCP_TOKEN_VAR: &str = "MAILCORE_MCP_TOKEN";

/// Les variables qui portent un secret : aucun processus enfant n'en hérite.
pub const SECRET_VARS: [&str; 2] = [TOKEN_VAR, MCP_TOKEN_VAR];

/// Longueur minimale acceptée pour un jeton.
///
/// 32 caractères : un secret plus court se devine. Le démon en génère un de cette taille
/// quand on le lui demande, mais rien n'empêche d'en fournir un autre — sauf s'il est trop
/// court, auquel cas le démon refuse plutôt que d'accepter une protection illusoire.
pub const MIN_TOKEN_LEN: usize = 32;

/// Où le démon écoute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    /// Socket locale : named pipe sur Windows, socket Unix ailleurs.
    ///
    /// Protégée par les permissions du système de fichiers. Pas de jeton, pas de TLS :
    /// quelqu'un qui peut ouvrir cette socket peut déjà lire le store.
    Local,
    /// TCP. Exige un jeton, et TLS hors interface de bouclage.
    Tcp(SocketAddr),
}

impl Listen {
    /// Vrai si l'adresse n'est joignable que depuis la machine.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        match self {
            Self::Local => true,
            Self::Tcp(address) => address.ip().is_loopback(),
        }
    }
}

/// Configuration résolue du démon.
///
/// `Debug` est écrit à la main : dérivé, il afficherait les jetons.
#[derive(Clone)]
pub struct Config {
    /// Racine du store.
    pub store: Utf8PathBuf,
    /// Où écouter.
    pub listen: Listen,
    /// Le jeton porteur, si un a été fourni.
    pub token: Option<String>,
    /// Le jeton qui n'ouvre que `/mcp`, si un a été fourni. Voir [`MCP_TOKEN_VAR`].
    pub mcp_token: Option<String>,
    /// Certificat TLS, au format PEM.
    pub tls_cert: Option<Utf8PathBuf>,
    /// Clé privée TLS, au format PEM.
    pub tls_key: Option<Utf8PathBuf>,
    /// L'opérateur affirme qu'une barrière extérieure au démon assure le confinement.
    ///
    /// Existe pour un cas précis et réel : **dans un conteneur, `0.0.0.0` n'est pas
    /// « public »**. C'est la seule adresse que le processus puisse y atteindre, et ce qui
    /// décide de l'exposition est la publication de port de l'hôte — `127.0.0.1:7847:7847`
    /// — que le démon ne peut pas observer. Refuser ce cas rendrait le conteneur
    /// inutilisable sans apporter de sécurité ; l'accepter en silence rendrait la règle
    /// creuse.
    ///
    /// Le compromis est donc de l'exiger **explicite**. L'opérateur écrit le drapeau, il
    /// apparaît dans le `compose.yaml`, et le démon le rappelle à chaque démarrage. Le
    /// jeton, lui, reste obligatoire quoi qu'il arrive.
    pub allow_plaintext: bool,
    /// Les profils que l'opérateur autorise un client à importer.
    ///
    /// **Vide par défaut, et c'est un fail closed.** `jobs.start` est la première méthode de
    /// l'API qui écrit ; sans cette liste, aucun import ne peut être déclenché à distance.
    /// Un client désigne un profil par son rang ici et ne nomme jamais de chemin — sinon
    /// quiconque détient le jeton pourrait faire lire n'importe quel fichier de la machine
    /// du démon, le ranger dans le store, puis le relire par `search.query`.
    ///
    /// L'opérateur, lui, sait ce qui est légitime : il le déclare avec `--profile`.
    pub profiles: Vec<Utf8PathBuf>,
    /// Répertoire du front à servir, s'il y en a un.
    ///
    /// Servi **hors de la couche de jeton** : un navigateur ne peut pas authentifier sa
    /// première requête. Ce qui sort par là est notre propre JavaScript, jamais du courrier.
    pub ui_dir: Option<Utf8PathBuf>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Démonté sans `..` : un champ de plus ne se tait pas, il ne compile pas.
        let Self {
            store,
            listen,
            token,
            mcp_token,
            tls_cert,
            tls_key,
            allow_plaintext,
            profiles,
            ui_dir,
        } = self;
        let shown = |it: &Option<String>| if it.is_some() { "présent" } else { "absent" };
        f.debug_struct("Config")
            .field("store", store)
            .field("listen", listen)
            .field("token", &shown(token))
            .field("mcp_token", &shown(mcp_token))
            .field("tls_cert", tls_cert)
            .field("tls_key", tls_key)
            .field("allow_plaintext", allow_plaintext)
            .field("profiles", profiles)
            .field("ui_dir", ui_dir)
            .finish()
    }
}

impl Config {
    /// Vérifie que la configuration est sûre, ou refuse de démarrer.
    ///
    /// **C'est le critère 10 de `docs/PHASE-1.md`, et c'est un fail closed.** Une mauvaise
    /// configuration doit empêcher le service de tourner, pas exposer une boîte mail en
    /// clair sur un réseau. Un avertissement dans un journal que personne ne lit ne compte
    /// pas comme une protection.
    ///
    /// # Errors
    ///
    /// Si l'écoute est non locale sans jeton, si le jeton est trop court, ou si TLS est
    /// incomplet.
    pub fn validate(&self) -> Result<()> {
        // **En tête, avant l'adresse et avant `--insecure-no-tls`.** Une moitié de paire est une
        // faute de frappe dans un déploiement : qui l'a écrite croit être en HTTPS. Le drapeau dit
        // « je n'ai pas de TLS », pas « devine ce que je voulais ».
        if self.tls_cert.is_some() != self.tls_key.is_some() {
            let (given, missing) = if self.tls_cert.is_some() {
                ("--tls-cert", "--tls-key")
            } else {
                ("--tls-key", "--tls-cert")
            };
            bail!(
                "{given} sans {missing} : le service tournerait en clair alors que TLS est \
                 demandé. Fournir les deux, ou retirer {given} pour servir sans TLS."
            );
        }

        let Listen::Tcp(address) = &self.listen else {
            return Ok(());
        };

        if let Some(token) = &self.token {
            if token.len() < MIN_TOKEN_LEN {
                bail!(
                    "jeton trop court : {} caractères, minimum {MIN_TOKEN_LEN}. \
                     Un secret devinable ne protège rien.",
                    token.len()
                );
            }
        } else {
            bail!(
                "écoute TCP sur {address} sans jeton. Poser {TOKEN_VAR} dans \
                 l'environnement, ou écouter sur la socket locale."
            );
        }

        if let Some(mcp) = &self.mcp_token {
            if mcp.len() < MIN_TOKEN_LEN {
                bail!(
                    "{MCP_TOKEN_VAR} trop court : {} caractères, minimum {MIN_TOKEN_LEN}. \
                     Un secret devinable ne protège rien.",
                    mcp.len()
                );
            }
            // Le même des deux côtés ouvrirait tout en laissant croire le contraire.
            if self.token.as_ref() == Some(mcp) {
                bail!(
                    "{MCP_TOKEN_VAR} et {TOKEN_VAR} portent le même jeton : celui du modèle \
                     ouvrirait toute l'API. Générer un second jeton avec `maild token`."
                );
            }
        }

        // Le bouclage reste joignable par tout processus local, y compris un onglet de
        // navigateur ou un logiciel malveillant : le jeton y est donc exigé. TLS n'y ajoute
        // rien, puisque le trafic ne quitte pas la machine.
        if self.listen.is_loopback() {
            return Ok(());
        }

        match self.tls() {
            Some(_) => Ok(()),
            None if self.allow_plaintext => Ok(()),
            None => bail!(
                "écoute sur {address}, hors bouclage, sans TLS. Trois issues : fournir \
                 --tls-cert et --tls-key ; écouter sur 127.0.0.1 derrière un tunnel déjà \
                 chiffré ; ou, si une barrière extérieure au démon assure le confinement — \
                 la publication de port d'un conteneur, par exemple — l'affirmer avec \
                 --insecure-no-tls."
            ),
        }
    }

    /// Le certificat et la clé, si le service parle TLS.
    ///
    /// **La seule réponse à « est-ce chiffré ? »** : la validation, le journal, le rappel du
    /// démarrage et le montage du serveur la posent tous ici. Chacun regardait son champ, et un
    /// certificat sans clé servait en clair pendant que le journal annonçait `https://`.
    #[must_use]
    pub fn tls(&self) -> Option<(&Utf8Path, &Utf8Path)> {
        self.tls_cert.as_deref().zip(self.tls_key.as_deref())
    }

    /// Vrai si le trafic circulera en clair sur une interface non locale.
    ///
    /// À rappeler bruyamment au démarrage : un drapeau posé une fois dans un fichier de
    /// déploiement se fait oublier, et l'oubli porte ici sur le contenu d'une boîte mail.
    #[must_use]
    pub fn serves_plaintext_off_loopback(&self) -> bool {
        !self.listen.is_loopback() && self.tls().is_none()
    }

    /// Le jeton lu depuis l'environnement, s'il y en a un.
    #[must_use]
    pub fn token_from_env() -> Option<String> {
        std::env::var(TOKEN_VAR).ok().filter(|t| !t.is_empty())
    }

    /// Le jeton de `/mcp` lu depuis l'environnement. Vide vaut absent : c'est ce que rend un
    /// `compose.yaml` dont la variable n'est pas posée.
    #[must_use]
    pub fn mcp_token_from_env() -> Option<String> {
        std::env::var(MCP_TOKEN_VAR).ok().filter(|t| !t.is_empty())
    }
}

/// Génère un jeton porteur.
///
/// Le démon le génère, l'utilisateur ne le choisit pas : un secret que quelqu'un a tapé est
/// un secret devinable. 32 caractères en base 32 lisible, soit 160 bits d'entropie — assez
/// pour qu'une attaque par force brute soit hors de question, et recopiable à la main sans
/// confondre `0` et `O`.
///
/// # Errors
///
/// Si le système ne peut pas fournir d'aléa cryptographique. Rendre une erreur plutôt que de
/// paniquer, et surtout plutôt que de se rabattre sur une source prévisible : un jeton
/// devinable serait pire que pas de jeton du tout, parce qu'il donnerait l'illusion d'une
/// protection.
pub fn generate_token() -> Result<String> {
    // Alphabet Crockford, sans I, L, O ni U : pas de confusion visuelle à la recopie, et pas
    // de mot formé par hasard.
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    let mut bytes = [0u8; MIN_TOKEN_LEN];
    // Le générateur du système, et lui seul — `BCryptGenRandom` sur Windows, `getrandom(2)`
    // sur Linux. Pas de générateur ensemencé sur l'horloge.
    getrandom::fill(&mut bytes).context("le système ne fournit pas d'aléa cryptographique")?;

    Ok(bytes
        .iter()
        // 256 = 8 × 32 : le modulo ne biaise pas la distribution.
        .map(|byte| char::from(ALPHABET[(*byte % 32) as usize]))
        .collect())
}

/// Les profils Thunderbird plausibles sur cette machine.
///
/// Découverts, pas devinés : `<données de l'utilisateur>/Thunderbird/Profiles/*` sur Windows et
/// macOS, `~/.thunderbird/*` ailleurs. Rien n'est ouvert ici, seulement listé.
///
/// ## Pourquoi cette fonction vit dans `maild` et pas dans une coquille
///
/// C'est le démon qui décide ce qui est importable — `jobs::Sources` — et **un client ne nomme
/// jamais un chemin** : il choisit un rang dans la liste que `jobs.sources` lui rend. La
/// découverte appartient donc au côté service, quelle que soit la coquille qui le monte.
///
/// Elle a d'abord été écrite dans la coquille Tauri, puis la coquille native en a eu besoin.
/// Deux copies d'une règle de sécurité — « `prefs.js` marque un profil » — sont une copie de
/// trop.
#[must_use]
pub fn discover_profiles() -> Vec<Utf8PathBuf> {
    let Some(dirs) = directories::BaseDirs::new() else {
        return Vec::new();
    };
    // Sur Windows, Thunderbird vit dans `Roaming` ; ailleurs, dans le répertoire de données.
    let roots = [
        dirs.data_dir().join("Thunderbird").join("Profiles"),
        dirs.home_dir().join(".thunderbird"),
    ];

    let mut found = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // Un profil contient `prefs.js`. C'est le marqueur le moins ambigu, et il évite de
            // proposer un répertoire de cache pour un profil.
            if path.join("prefs.js").is_file()
                && let Ok(utf8) = Utf8PathBuf::from_path_buf(path)
            {
                found.push(utf8);
            }
        }
    }
    found.sort();
    found
}

pub use mailimport::prefs::{Endpoint, Mailbox};

/// Les comptes que ces profils Thunderbird connaissent, pour ne pas les faire retaper. Lecture
/// seule, et aucun secret n'en sort.
#[must_use]
pub fn thunderbird_mailboxes(profiles: &[Utf8PathBuf]) -> Vec<Mailbox> {
    let mut found = Vec::new();
    for profile in profiles {
        for it in mailimport::prefs::mailboxes(profile.as_std_path()) {
            if !found.contains(&it) {
                found.push(it);
            }
        }
    }
    found
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Deux profils qui nomment le même compte n'en proposent qu'un, et un profil illisible n'en cache
    /// aucun.
    #[test]
    fn the_same_mailbox_in_two_profiles_is_offered_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let prefs = r#"
user_pref("mail.accountmanager.accounts", "account1");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.hostname", "imap.chorale.invalid");
user_pref("mail.server.server1.userName", "dominique@chorale.invalid");
"#;
        let profiles = ["un", "absent", "deux"].map(|it| root.join(it));
        for it in [&profiles[0], &profiles[2]] {
            std::fs::create_dir(it).unwrap();
            std::fs::write(it.join("prefs.js"), prefs).unwrap();
        }
        let found = thunderbird_mailboxes(&profiles);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].address, "dominique@chorale.invalid");
        assert!(thunderbird_mailboxes(&[]).is_empty());
    }

    type Seen = (Utf8PathBuf, Option<(Vec<u8>, std::time::SystemTime)>);

    /// Ce que contient un répertoire : chaque chemin, et pour un fichier ses octets et sa date.
    ///
    /// Pas la date d'un répertoire, que Windows met à jour en retard : ce qui s'y crée se voit à son
    /// chemin.
    fn contents(root: &Utf8Path) -> Vec<Seen> {
        let mut out = Vec::new();
        for entry in root.read_dir_utf8().unwrap().flatten() {
            let path = entry.path().to_owned();
            if path.is_dir() {
                out.extend(contents(&path));
                out.push((path, None));
            } else {
                let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
                let bytes = std::fs::read(&path).unwrap();
                out.push((path, Some((bytes, modified))));
            }
        }
        out.sort();
        out
    }

    /// `docs/PRIVACY.md` : « Ajouter un compte » n'écrit rien dans le profil Thunderbird, et n'en sort
    /// ni mot de passe ni jeton.
    #[test]
    fn reading_the_profile_writes_nothing_and_brings_back_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Utf8PathBuf::from_path_buf(dir.path().join("profil")).unwrap();
        std::fs::create_dir_all(profile.join("ImapMail/imap.chorale.invalid")).unwrap();
        let prefs = r#"
user_pref("mail.accountmanager.accounts", "account1");
user_pref("mail.account.account1.server", "server1");
user_pref("mail.server.server1.type", "imap");
user_pref("mail.server.server1.hostname", "imap.chorale.invalid");
user_pref("mail.server.server1.userName", "dominique@chorale.invalid");
user_pref("mail.server.server1.password", "Fougere-72");
user_pref("mail.server.server1.oauth2.refreshToken", "Fougere-73");
"#;
        for (name, text) in [
            ("prefs.js", prefs),
            ("logins.json", r#"{"logins": "Fougere-74"}"#),
            ("ImapMail/imap.chorale.invalid/INBOX", "From - \n"),
        ] {
            std::fs::write(profile.join(name), text).unwrap();
        }
        let before = contents(&profile);
        assert_eq!(before.len(), 5);

        let found = thunderbird_mailboxes(std::slice::from_ref(&profile));
        assert_eq!(found.len(), 1, "rien n'a été lu");
        assert!(!format!("{found:?}").contains("Fougere"), "{found:?}");
        assert_eq!(contents(&profile), before);

        // Le contrôle : un fichier de plus, ou le même récrit, se verrait.
        std::fs::write(profile.join("parent.lock"), "").unwrap();
        assert_ne!(contents(&profile), before);
        std::fs::remove_file(profile.join("parent.lock")).unwrap();
        std::fs::write(profile.join("prefs.js"), prefs.replace("72", "75")).unwrap();
        assert_ne!(contents(&profile), before);
    }

    use std::net::{IpAddr, Ipv4Addr};

    fn config(listen: Listen, token: Option<&str>) -> Config {
        Config {
            store: Utf8PathBuf::from("store"),
            listen,
            token: token.map(str::to_owned),
            mcp_token: None,
            tls_cert: None,
            tls_key: None,
            allow_plaintext: false,
            profiles: Vec::new(),
            ui_dir: None,
        }
    }

    fn tcp(ip: [u8; 4], port: u16) -> Listen {
        Listen::Tcp(std::net::SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3])),
            port,
        ))
    }

    const GOOD_TOKEN: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    // ------------------------------------------------------- critère 10 : fail closed

    #[test]
    fn refuses_a_non_loopback_listener_without_a_token() {
        // Le critère 10, dans sa forme la plus directe.
        let config = config(tcp([0, 0, 0, 0], 8080), None);
        assert!(config.validate().is_err());
    }

    #[test]
    fn the_second_token_is_optional_and_never_a_weak_or_a_shared_one() {
        let with = |mcp: Option<&str>| Config {
            mcp_token: mcp.map(str::to_owned),
            ..config(tcp([127, 0, 0, 1], 8080), Some(GOOD_TOKEN))
        };
        let other = "ZYXWVTSRQPNMKJHGFEDCBA9876543210";
        assert!(with(None).validate().is_ok());
        assert!(with(Some(other)).validate().is_ok());
        for refused in ["court-et-secret", GOOD_TOKEN] {
            let said = format!("{:?}", with(Some(refused)).validate().unwrap_err());
            assert!(said.contains(MCP_TOKEN_VAR), "{said}");
            assert!(!said.contains(refused), "l'erreur porte le jeton");
        }
        // Il ne remplace pas le jeton du démon.
        let alone = Config {
            token: None,
            ..with(Some(other))
        };
        assert!(alone.validate().is_err());
    }

    #[test]
    fn the_configuration_never_prints_a_token() {
        let config = Config {
            mcp_token: Some("SECOND-SECRET".to_owned()),
            ..config(tcp([127, 0, 0, 1], 8080), Some(GOOD_TOKEN))
        };
        for said in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(!said.contains(GOOD_TOKEN) && !said.contains("SECOND-SECRET"));
            assert!(
                said.contains("mcp_token") && said.contains("présent"),
                "{said}"
            );
        }
    }

    #[test]
    fn refuses_loopback_tcp_without_a_token_too() {
        // Le bouclage est joignable par n'importe quel processus local, y compris un onglet
        // de navigateur. Le jeton y est exigé aussi.
        assert!(config(tcp([127, 0, 0, 1], 8080), None).validate().is_err());
    }

    #[test]
    fn refuses_a_token_that_is_too_short() {
        for short in ["", "abc", "0123456789ABCDEF"] {
            let config = config(tcp([127, 0, 0, 1], 8080), Some(short));
            assert!(config.validate().is_err(), "accepté : {short:?}");
        }
    }

    #[test]
    fn refuses_a_public_listener_without_tls() {
        let config = config(tcp([192, 168, 1, 10], 8080), Some(GOOD_TOKEN));
        assert!(config.validate().is_err());
    }

    #[test]
    fn refuses_tls_with_only_half_the_pair() {
        let mut config = config(tcp([192, 168, 1, 10], 8080), Some(GOOD_TOKEN));
        config.tls_cert = Some(Utf8PathBuf::from("cert.pem"));
        assert!(config.validate().is_err(), "certificat sans clé accepté");

        config.tls_cert = None;
        config.tls_key = Some(Utf8PathBuf::from("key.pem"));
        assert!(config.validate().is_err(), "clé sans certificat acceptée");
    }

    #[test]
    fn half_a_pair_is_refused_whatever_the_address_and_the_flag() {
        // Un certificat dont la clé a été oubliée, avec `--insecure-no-tls` : le démon servait en
        // clair, journalisait `tls=true`, et le rappel du démarrage se taisait.
        for listen in [
            Listen::Local,
            tcp([127, 0, 0, 1], 7847),
            tcp([0, 0, 0, 0], 7847),
        ] {
            for allow_plaintext in [false, true] {
                for (cert, key, missing) in [
                    (Some("cert.pem"), None, "--tls-key"),
                    (None, Some("key.pem"), "--tls-cert"),
                ] {
                    let mut config = config(listen.clone(), Some(GOOD_TOKEN));
                    config.allow_plaintext = allow_plaintext;
                    config.tls_cert = cert.map(Utf8PathBuf::from);
                    config.tls_key = key.map(Utf8PathBuf::from);
                    let refused = config.validate();
                    let said = refused.map_or_else(|it| it.to_string(), |()| "accepté".to_owned());
                    assert!(
                        said.contains(&format!("sans {missing}")),
                        "{listen:?}, clair affirmé : {allow_plaintext}, {cert:?}/{key:?} : {said}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_wanted_plaintext_deployments_still_start() {
        // Le bouclage derrière un tunnel, et le conteneur qui l'affirme : sans aucun certificat,
        // les deux sont voulus, avec ou sans le drapeau pour le premier.
        for allow_plaintext in [false, true] {
            let mut local = config(tcp([127, 0, 0, 1], 7847), Some(GOOD_TOKEN));
            local.allow_plaintext = allow_plaintext;
            assert!(local.validate().is_ok());
            assert!(local.tls().is_none());
        }
        let mut container = config(tcp([0, 0, 0, 0], 7847), Some(GOOD_TOKEN));
        container.allow_plaintext = true;
        assert!(container.validate().is_ok());
        assert!(container.serves_plaintext_off_loopback());
    }

    #[test]
    fn refuses_plaintext_off_loopback_unless_it_is_stated_explicitly() {
        // Le cas du conteneur : `0.0.0.0` y est la seule adresse atteignable, et ce qui
        // confine est la publication de port de l'hôte — invisible depuis le démon.
        let mut config = config(tcp([0, 0, 0, 0], 7847), Some(GOOD_TOKEN));
        assert!(
            config.validate().is_err(),
            "le clair hors bouclage doit être refusé par défaut"
        );

        config.allow_plaintext = true;
        assert!(
            config.validate().is_ok(),
            "l'affirmation explicite doit être acceptée"
        );
    }

    #[test]
    fn stating_it_explicitly_still_does_not_waive_the_token() {
        // Le drapeau lève l'exigence de TLS, jamais celle du jeton.
        let mut config = config(tcp([0, 0, 0, 0], 7847), None);
        config.allow_plaintext = true;
        assert!(config.validate().is_err());
    }

    #[test]
    fn plaintext_off_loopback_is_reported_so_it_can_be_warned_about() {
        let mut plaintext = config(tcp([0, 0, 0, 0], 7847), Some(GOOD_TOKEN));
        plaintext.allow_plaintext = true;
        assert!(plaintext.serves_plaintext_off_loopback());

        // Sur le bouclage, rien à signaler : le trafic ne quitte pas la machine.
        let local = config(tcp([127, 0, 0, 1], 7847), Some(GOOD_TOKEN));
        assert!(!local.serves_plaintext_off_loopback());

        // Avec TLS non plus.
        let mut secured = config(tcp([192, 168, 1, 10], 7847), Some(GOOD_TOKEN));
        secured.tls_cert = Some(Utf8PathBuf::from("cert.pem"));
        secured.tls_key = Some(Utf8PathBuf::from("key.pem"));
        assert!(!secured.serves_plaintext_off_loopback());
    }

    // ------------------------------------------------------- ce qui doit être accepté

    #[test]
    fn accepts_the_local_socket_without_anything() {
        // Les permissions du système de fichiers suffisent : qui peut ouvrir la socket peut
        // déjà lire le store.
        assert!(config(Listen::Local, None).validate().is_ok());
    }

    #[test]
    fn accepts_loopback_tcp_with_a_token() {
        assert!(
            config(tcp([127, 0, 0, 1], 8080), Some(GOOD_TOKEN))
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn accepts_a_public_listener_with_a_token_and_tls() {
        let mut config = config(tcp([192, 168, 1, 10], 8080), Some(GOOD_TOKEN));
        config.tls_cert = Some(Utf8PathBuf::from("cert.pem"));
        config.tls_key = Some(Utf8PathBuf::from("key.pem"));
        assert!(config.validate().is_ok());
    }

    #[test]
    fn loopback_detection_matches_the_address() {
        assert!(Listen::Local.is_loopback());
        assert!(tcp([127, 0, 0, 1], 1).is_loopback());
        assert!(!tcp([0, 0, 0, 0], 1).is_loopback());
        assert!(!tcp([192, 168, 1, 10], 1).is_loopback());
    }

    // ------------------------------------------------------- génération de jeton

    #[test]
    fn generated_tokens_are_long_enough_and_unpredictable() {
        let first = generate_token().unwrap();
        let second = generate_token().unwrap();

        assert_eq!(first.len(), MIN_TOKEN_LEN);
        assert_ne!(first, second, "deux jetons identiques");
        assert!(first.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn generated_tokens_avoid_visually_confusable_characters() {
        // Un jeton se recopie à la main : `0`/`O` et `1`/`I` sont exclus de l'alphabet.
        for _ in 0..50 {
            let token = generate_token().unwrap();
            for confusable in ['I', 'L', 'O', 'U'] {
                assert!(!token.contains(confusable), "{token} contient {confusable}");
            }
        }
    }

    #[test]
    fn a_generated_token_passes_validation() {
        let config = config(tcp([127, 0, 0, 1], 8080), Some(&generate_token().unwrap()));
        assert!(config.validate().is_ok());
    }
}
