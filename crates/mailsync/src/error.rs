//! Les erreurs de la moisson.
//!
//! ## Pourquoi elles distinguent autant de cas
//!
//! Une synchronisation échoue de dix façons, et **la conduite à tenir n'est pas la même** :
//! un identifiant refusé demande une action de l'utilisateur, une coupure réseau demande de
//! réessayer plus tard, un serveur hors spécification demande un rapport de bug. Un seul
//! `SyncFailed(String)` obligerait l'appelant à relire un message pour décider, ce qui est la
//! définition d'une erreur mal typée.

use camino::Utf8PathBuf;

/// Ce qui peut mal se passer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Le réseau, ou le socket.
    ///
    /// **Réessayable.** C'est le câble débranché, le serveur qui raccroche, le délai dépassé.
    #[error("erreur réseau : {0}")]
    Network(#[from] std::io::Error),

    /// Le nom d'hôte du compte n'est pas un nom valide pour TLS.
    #[error("nom d'hôte invalide pour TLS : {host}")]
    InvalidHost {
        /// L'hôte refusé.
        host: String,
    },

    /// TLS n'a pas pu être établi.
    ///
    /// **Jamais contourné.** Un échec de vérification de certificat est un échec de
    /// synchronisation, pas un avertissement : accepter un certificat non vérifié rendrait
    /// tout le reste sans objet.
    #[error("échec TLS : {reason}")]
    Tls {
        /// Ce que la couche TLS a refusé.
        reason: String,
    },

    /// Le serveur a refusé l'authentification.
    ///
    /// **Pas réessayable sans intervention.** Un mot de passe applicatif révoqué, un
    /// consentement OAuth2 expiré. Le message du serveur est conservé parce qu'il est la seule
    /// indication utile — et il ne contient pas de secret, seulement un refus.
    #[error("authentification refusée : {reason}")]
    AuthRefused {
        /// Ce que le serveur a répondu.
        reason: String,
    },

    /// Le serveur a refusé une commande.
    #[error("le serveur a refusé {command} : {reason}")]
    Refused {
        /// La commande refusée.
        command: String,
        /// Le texte du refus.
        reason: String,
    },

    /// La réponse du serveur ne suit pas la RFC.
    ///
    /// Le cas que `mailfake` provoque exprès : un littéral tronqué, une longueur qui ne
    /// correspond pas, une réponse `FETCH` sans UID.
    #[error("réponse hors spécification : {reason}")]
    Malformed {
        /// Ce qui n'allait pas.
        reason: String,
    },

    /// La connexion s'est arrêtée : fermée par le serveur, ou muette au-delà du délai de lecture.
    ///
    /// **Réessayable, et distincte de [`Error::Malformed`].** Un serveur qui raccroche ou qui tarde
    /// n'a rien dit de faux. Les confondre faisait compter un refus de dépôt dans « Envoyés » pour
    /// une simple coupure, et annonçait « ne pas réessayer » pour un câble débranché.
    #[error("connexion perdue : {reason}")]
    Disconnected {
        /// Ce qui s'est arrêté.
        reason: String,
    },

    /// Un littéral annoncé dépasse le plafond.
    ///
    /// **C'est une défense, pas une limite fonctionnelle.** `{4294967295}` d'un serveur
    /// compromis ne doit pas faire allouer quatre gigaoctets avant qu'on s'aperçoive que rien
    /// ne suit. Voir [`crate::MESSAGE_LIMIT`].
    #[error("littéral de {announced} octets annoncé, plafond {limit}")]
    LiteralTooLarge {
        /// La taille annoncée.
        announced: u64,
        /// Le plafond.
        limit: usize,
    },

    /// Le serveur n'a pas annoncé une capacité indispensable.
    #[error("capacité absente : {capability}")]
    MissingCapability {
        /// La capacité qu'on attendait.
        capability: String,
    },

    /// Le compte n'a pas de serveur, ou n'est pas un compte IMAP.
    #[error("le compte {account} n'est pas synchronisable : {reason}")]
    NotSyncable {
        /// L'identifiant du compte.
        account: i64,
        /// Pourquoi.
        reason: String,
    },

    /// Le message à déposer par `APPEND` n'a pas la taille annoncée au serveur : la connexion est
    /// abandonnée au milieu du littéral, et le serveur n'a rien rangé.
    #[error("le message à déposer fait {actual} octets pour {announced} annoncés")]
    SizeMismatch {
        /// La taille annoncée dans `{n}`.
        announced: u64,
        /// Ce que la source a réellement donné — au plus un octet de plus que l'annonce, la
        /// lecture s'arrêtant là.
        actual: u64,
    },

    /// Le message à déposer par `APPEND` ne se lit pas — un blob abîmé. Comme
    /// [`Error::SizeMismatch`], la connexion est abandonnée au milieu du littéral.
    #[error("le message à déposer ne se lit pas : {source}")]
    Unreadable {
        /// La cause.
        source: std::io::Error,
    },

    /// Le store a refusé une écriture.
    #[error("le store a refusé : {0}")]
    Store(#[from] mailcore::Error),

    /// Une lecture ou une écriture de fichier.
    #[error("{path} : {source}")]
    Io {
        /// Le chemin fautif.
        path: Utf8PathBuf,
        /// La cause.
        source: std::io::Error,
    },
}

impl Error {
    /// Vrai si réessayer plus tard a une chance de marcher.
    ///
    /// ## À quoi ça sert d'y répondre
    ///
    /// Une synchronisation périodique doit distinguer « le réseau était coupé » de « le mot de
    /// passe est faux ». Le premier se réessaie en silence ; le second doit remonter à
    /// l'utilisateur **une fois** et ne plus être retenté, sinon on tape sur un serveur avec
    /// un mauvais mot de passe jusqu'à se faire bloquer le compte.
    ///
    /// ## Le store n'est pas d'un seul bloc
    ///
    /// Un `database is locked` est l'erreur réessayable par excellence : quelqu'un d'autre
    /// écrivait, et il a fini depuis. La ranger avec les refus définitifs faisait abandonner un
    /// compte pour une contention qui n'existait plus une seconde plus tard.
    ///
    /// Trouvé le 2026-09-09 par le banc du critère 4, avec cinq moissons concurrentes sur le
    /// même store : l'une échouait après les 5 s de `busy_timeout`, et son échec était classé
    /// « ne pas réessayer ». Un schéma cassé ou une contrainte violée, eux, restent définitifs.
    #[must_use]
    pub fn retryable(&self) -> bool {
        match self {
            Self::Network(_) | Self::Disconnected { .. } | Self::Io { .. } | Self::Tls { .. } => {
                true
            }
            Self::Store(source) => source.is_locked(),
            Self::AuthRefused { .. }
            | Self::Refused { .. }
            | Self::Malformed { .. }
            | Self::LiteralTooLarge { .. }
            | Self::SizeMismatch { .. }
            | Self::Unreadable { .. }
            | Self::MissingCapability { .. }
            | Self::NotSyncable { .. }
            | Self::InvalidHost { .. } => false,
        }
    }

    /// Pourquoi le compte n'a pas pu être joint, **quand on en est sûr**.
    ///
    /// `NO` à l'authentification n'est pas toujours un mauvais mot de passe : un serveur en panne ou
    /// trop sollicité répond `NO [UNAVAILABLE]` ou `NO [LIMIT]` (RFC 5530), et Gmail dit « trop de
    /// connexions » sous `[ALERT]`. Accuser le mot de passe ferait le changer pour rien.
    #[must_use]
    pub fn unreached(&self) -> Unreached {
        match self {
            Self::AuthRefused { reason } if blames_the_secret(reason) => Unreached::Refused,
            Self::Network(_) | Self::Disconnected { .. } => Unreached::Network,
            Self::Tls { .. } => Unreached::Insecure,
            _ => Unreached::Other,
        }
    }

    /// Ce qu'un journal a le droit de dire de cette erreur.
    ///
    /// ## Jamais le texte du serveur
    ///
    /// Le journal de la coquille est fait pour être joint à un rapport public — `docs/PRIVACY.md`
    /// §8 —, et un refus cite souvent la boîte : « Mailbox doesn't exist: Dossier ». Le nom que
    /// l'utilisateur a choisi partait donc dans le fichier. Le `Display` complet reste ce que
    /// l'écran montre ; ici, l'espèce de l'erreur, la commande, et un code de réponse **connu**.
    #[must_use]
    pub fn for_log(&self) -> String {
        match self {
            Self::Network(source) => format!("réseau : {:?}", source.kind()),
            Self::InvalidHost { .. } => "nom d'hôte invalide".to_owned(),
            Self::Tls { .. } => "échec TLS".to_owned(),
            Self::AuthRefused { .. } => "authentification refusée".to_owned(),
            Self::Refused { command, reason } => {
                let code = response_code(reason).unwrap_or("aucun code");
                format!("refus de {} ({code})", command_name(command))
            }
            Self::Malformed { .. } => "réponse hors spécification".to_owned(),
            Self::Unreadable { source } | Self::Io { source, .. } => {
                format!("lecture ou écriture : {:?}", source.kind())
            }
            // Les autres sont composées ici, de nombres et de phrases à nous.
            Self::Disconnected { .. }
            | Self::LiteralTooLarge { .. }
            | Self::MissingCapability { .. }
            | Self::NotSyncable { .. }
            | Self::SizeMismatch { .. }
            | Self::Store(_) => self.to_string(),
        }
    }

    /// Vrai si c'est un **refus du serveur** — un `NO` ou un `BAD` étiqueté.
    ///
    /// ## La seule erreur dont on sait ce que le serveur a fait
    ///
    /// Un refus est une réponse : la commande n'a pas eu lieu. Tout le reste — une coupure, une
    /// réponse illisible, une connexion fermée — laisse **inconnu** ce que le serveur a exécuté.
    /// Le déplacement ne tranche que sur la première ; une coupure laisse la ligne dans son état
    /// et le passage suivant demande au serveur. Se fier à [`Error::retryable`] ou à
    /// [`Error::Network`] serait faux d'un système à l'autre : un processus tué donne un `RST`
    /// sous Windows, donc une erreur réseau, et une fin de flux propre sous Linux, donc
    /// [`Error::Disconnected`] — la leçon du critère 2 de la phase 3, trouvée par la CI.
    #[must_use]
    pub const fn is_refusal(&self) -> bool {
        matches!(self, Self::Refused { .. })
    }

    /// Vrai si c'est un refus qui porte ce code de réponse : `has_code("TRYCREATE")` pour
    /// `NO [TRYCREATE] …`. La casse est ignorée, comme le permet la RFC 3501.
    #[must_use]
    pub fn has_code(&self, code: &str) -> bool {
        let Self::Refused { reason, .. } = self else {
            return false;
        };
        reason
            .to_ascii_uppercase()
            .contains(&format!("[{}", code.to_ascii_uppercase()))
    }
}

/// Ce qu'une erreur dit d'un compte. Voir [`Error::unreached`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreached {
    /// Le serveur a refusé le mot de passe, ou l'autorisation.
    Refused,
    /// Pas de réponse : le réseau, ou un serveur éteint.
    Network,
    /// La connexion n'a pas pu être sécurisée.
    Insecure,
    /// Autre chose, ou on ne sait pas.
    Other,
}

/// Vrai si ce refus d'authentification parle du secret. Sans code de réponse, c'est son sens ordinaire ;
/// avec un code, seuls ceux qui le disent comptent.
fn blames_the_secret(reason: &str) -> bool {
    if !reason.trim_start().starts_with('[') {
        return true;
    }
    matches!(
        response_code(reason),
        Some("AUTHENTICATIONFAILED" | "AUTHORIZATIONFAILED" | "EXPIRED")
    )
}

/// Le code de réponse d'un refus, s'il est **de cette liste** : un serveur écrit ce qu'il veut
/// entre crochets.
fn response_code(reason: &str) -> Option<&'static str> {
    const KNOWN: [&str; 24] = [
        "ALERT",
        "ALREADYEXISTS",
        "AUTHENTICATIONFAILED",
        "AUTHORIZATIONFAILED",
        "BADCHARSET",
        "CANNOT",
        "CLIENTBUG",
        "CONTACTADMIN",
        "CORRUPTION",
        "EXPIRED",
        "EXPUNGEISSUED",
        "INUSE",
        "LIMIT",
        "NONEXISTENT",
        "NOPERM",
        "OVERQUOTA",
        "PRIVACYREQUIRED",
        "READ-ONLY",
        "SERVERBUG",
        "THROTTLED",
        "TOOBIG",
        "TRYCREATE",
        "UNAVAILABLE",
        "UNKNOWN-CTE",
    ];
    let code = reason.trim_start().strip_prefix('[')?;
    let code = code.split([']', ' ']).next()?;
    KNOWN.into_iter().find(|it| it.eq_ignore_ascii_case(code))
}

/// Le nom d'une commande, sans ses arguments : un nom de boîte en est un.
fn command_name(command: &str) -> &str {
    let name = command.split_whitespace().next().unwrap_or("?");
    if name
        .bytes()
        .all(|it| it.is_ascii_alphabetic() || it == b'-')
    {
        name
    } else {
        "?"
    }
}

/// Le résultat de la moisson.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_cable_is_retryable_but_a_bad_password_is_not() {
        // Réessayer sur un mauvais mot de passe fait bloquer le compte chez le fournisseur.
        let cut = Error::Network(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert!(cut.retryable());

        let refused = Error::AuthRefused {
            reason: "NO".to_owned(),
        };
        assert!(!refused.retryable());
    }

    #[test]
    fn a_closed_connection_is_retryable() {
        let closed = Error::Disconnected {
            reason: "le serveur a fermé la connexion".to_owned(),
        };
        assert!(closed.retryable());
        assert!(!closed.is_refusal());
    }

    #[test]
    fn the_log_form_keeps_the_kind_and_drops_what_the_server_wrote() {
        let refused = |reason: &str| {
            Error::Refused {
                command: "EXAMINE Dossier-Secret".to_owned(),
                reason: reason.to_owned(),
            }
            .for_log()
        };
        assert_eq!(
            refused("[NONEXISTENT] Mailbox doesn't exist: Dossier-Secret"),
            "refus de EXAMINE (NONEXISTENT)"
        );
        // Un code inventé, ou un nom entre crochets, n'est pas recopié.
        assert_eq!(
            refused("[Dossier-Secret] non"),
            "refus de EXAMINE (aucun code)"
        );
        for error in [
            Error::Malformed {
                reason: "Dossier-Secret".to_owned(),
            },
            Error::AuthRefused {
                reason: "Dossier-Secret".to_owned(),
            },
            Error::Tls {
                reason: "Dossier-Secret".to_owned(),
            },
        ] {
            assert!(!error.for_log().contains("Secret"), "{}", error.for_log());
        }
    }

    #[test]
    fn a_malformed_response_is_not_retryable() {
        // Un serveur hors spécification le restera à la prochaine tentative : réessayer
        // n'est pas une correction, c'est une boucle.
        let error = Error::Malformed {
            reason: "littéral tronqué".to_owned(),
        };
        assert!(!error.retryable());
    }

    /// Un serveur en panne refuse aussi l'authentification : ce n'est pas le mot de passe.
    #[test]
    fn only_a_refusal_that_blames_the_secret_is_said_to() {
        for (reason, expected) in [
            (
                "[AUTHENTICATIONFAILED] Invalid credentials (Failure)",
                Unreached::Refused,
            ),
            ("LOGIN failed.", Unreached::Refused),
            (
                "{\"status\":\"400\"} — [AUTHENTICATIONFAILED]",
                Unreached::Refused,
            ),
            ("[EXPIRED] Password expired", Unreached::Refused),
            (
                "[UNAVAILABLE] Temporary authentication failure",
                Unreached::Other,
            ),
            (
                "[ALERT] Too many simultaneous connections. (Failure)",
                Unreached::Other,
            ),
            ("[LIMIT] Trop de tentatives", Unreached::Other),
            ("[UN-CODE-INCONNU] ?", Unreached::Other),
        ] {
            let refused = Error::AuthRefused {
                reason: reason.to_owned(),
            };
            assert_eq!(refused.unreached(), expected, "{reason}");
        }
        let cut = Error::Network(std::io::ErrorKind::TimedOut.into());
        assert_eq!(cut.unreached(), Unreached::Network);
        let stranger = Error::Tls {
            reason: "certificat inconnu".to_owned(),
        };
        assert_eq!(stranger.unreached(), Unreached::Insecure);
        let refused = Error::Refused {
            command: "SELECT".to_owned(),
            reason: "LOGIN failed.".to_owned(),
        };
        assert_eq!(refused.unreached(), Unreached::Other);
    }
}
