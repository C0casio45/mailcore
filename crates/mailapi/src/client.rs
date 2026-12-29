//! Un client JSON-RPC vers un démon, bloquant et sans dépendance.
//!
//! Il vit ici parce que `mailapi` est **le contrat**, et qu'un contrat qui fournit les types
//! sans fournir de quoi les transporter oblige chaque client à réécrire la même centaine de
//! lignes. Elle a déjà été écrite deux fois — dans l'outillage de mesure et dans un test
//! d'intégration — ce qui est le signe habituel qu'elle doit être écrite une fois.
//!
//! ## Bloquant, et sans arbre de dépendances
//!
//! `std::net::TcpStream` et rien d'autre. Pas de `reqwest` : un client généreux en pool, en
//! interception et en nouvelle tentative masquerait ce qui part réellement sur le fil, et
//! `mailapi` ne dépend d'aucun runtime — c'est ce qui lui permet d'être tiré par une CLI
//! synchrone comme par un front asynchrone qui l'appellera depuis un fil bloquant.
//!
//! ## Pas de TLS, et c'est une contrainte assumée
//!
//! Ce client parle en clair. Il **refuse** d'envoyer un jeton à un hôte non local, parce que
//! ce serait envoyer le secret d'une boîte mail en clair sur un réseau — la symétrie exacte
//! de la règle que le démon s'applique à lui-même (critère 10).
//!
//! Ça ne restreint rien dans le déploiement recommandé : `docs/ARCHITECTURE.md` conseille un
//! tunnel déjà chiffré et authentifié, qui ramène le cas distant au cas local. Le client
//! parle alors à `127.0.0.1` et le tunnel fait le chiffrement. Un client TLS natif viendra
//! avec le front, qui en a besoin pour son propre compte.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::jsonrpc;

/// Le port par défaut du démon.
pub const DEFAULT_PORT: u16 = 7847;

/// Délai de lecture d'une réponse.
///
/// Trois minutes : `store.wait` est un long-poll qui peut légitimement dormir deux minutes,
/// et couper avant lui transformerait un abonnement qui marche en erreur périodique.
const READ_TIMEOUT: Duration = Duration::from_secs(180);

/// Combien de temps une écriture peut ne pas avancer pendant un dépôt.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

/// Taille maximale d'une réponse acceptée.
///
/// 64 Mio : bien au-delà d'un corps de message assaini, et assez bas pour qu'un démon en
/// panne ne fasse pas gonfler le client sans fin.
const MAX_RESPONSE: usize = 64 * 1024 * 1024;

/// Ce qui peut mal se passer en parlant au démon.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// L'adresse ne peut pas être résolue.
    #[error("l'adresse du service mailcore n'est pas valable : {0}")]
    Address(String),

    /// Le client refuse d'envoyer un jeton en clair hors de la machine.
    ///
    /// Voir le module : c'est la même règle que celle que le démon s'applique.
    #[error(
        "refus d'envoyer le jeton en clair à {0}, qui n'est pas une adresse locale. \
         Monter un tunnel chiffré et viser 127.0.0.1, ou attendre le client TLS."
    )]
    WouldSendTokenInClear(String),

    /// Le démon est injoignable.
    #[error("le service mailcore ne répond pas sur {address}")]
    Unreachable {
        /// L'adresse tentée.
        address: String,
        /// La cause système.
        #[source]
        source: std::io::Error,
    },

    /// Échec d'entrée/sortie une fois la connexion établie.
    #[error("erreur de transport")]
    Io(#[from] std::io::Error),

    /// Le démon a refusé la requête.
    #[error("{}", status_message(*.0))]
    Status(u16),

    /// Le fichier dépasse [`crate::MAX_ATTACHMENT`]. Dit avant d'envoyer le premier octet.
    #[error("ce fichier dépasse {} Mio, la limite", crate::MAX_ATTACHMENT / 1_048_576)]
    TooLarge,

    /// Le fichier n'a plus la taille annoncée : quelqu'un l'écrit pendant qu'on l'envoie.
    #[error("le fichier a changé pendant l'envoi : réessayez quand plus rien ne l'écrit")]
    Changed,

    /// Le démon ne sait pas rendre les pièces jointes : il est plus ancien que ce client.
    #[error("le serveur doit être mis à jour pour ouvrir les pièces jointes")]
    Outdated,

    /// Le démon n'a pas, ou plus, cette pièce.
    #[error("cette pièce jointe n'existe plus sur le serveur")]
    MissingPart,

    /// La pièce dépasse [`crate::MAX_ATTACHMENT`] : dite par le démon, ou annoncée par lui.
    #[error(
        "cette pièce jointe dépasse {} Mio, la limite",
        crate::MAX_ATTACHMENT / 1_048_576
    )]
    PartTooLarge,

    /// Les octets reçus ne sont pas ceux qui étaient annoncés. **Rien n'est rendu** : une pièce
    /// tronquée ressemble à une pièce.
    #[error("la pièce jointe est arrivée incomplète : réessayez")]
    Incomplete,

    /// Le téléchargement n'avance plus, ou dure depuis trop longtemps.
    #[error("le téléchargement de la pièce jointe n'avance plus")]
    TooSlow,

    /// L'appelant a renoncé.
    #[error("téléchargement annulé")]
    Cancelled,

    /// La réponse n'est pas exploitable.
    #[error("le service mailcore a répondu autre chose que prévu")]
    Malformed,

    /// Le démon a rendu une erreur JSON-RPC.
    #[error("{}", .0.message)]
    Rpc(jsonrpc::Error),
}

/// Ce qu'un statut HTTP veut dire ici. Le jeton n'est accusé que quand c'est lui.
fn status_message(status: u16) -> String {
    match status {
        401 => "le démon refuse le jeton : `mail daemon login` en dépose un autre".to_owned(),
        404 | 405 => "le service mailcore est trop ancien : mettez-le à jour".to_owned(),
        413 => "la demande est trop grosse pour le service mailcore".to_owned(),
        other => format!("le service mailcore a répondu {other}"),
    }
}

/// Ce qu'un téléchargement accepte d'attendre et de recevoir.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Sans un seul octet nouveau. Couvre aussi le temps que le démon met à décoder la pièce.
    pub stall: Duration,
    /// Du début à la fin : un goutte-à-goutte ne déclenche jamais le premier.
    pub total: Duration,
    /// La plus grosse pièce acceptée, en octets. Jamais plus que [`crate::MAX_ATTACHMENT`].
    pub bytes: u64,
}

impl Default for Limits {
    /// Une minute sans rien, une demi-heure en tout — 100 Mo à 60 Ko/s.
    fn default() -> Self {
        Self {
            stall: Duration::from_secs(60),
            total: Duration::from_secs(30 * 60),
            bytes: crate::MAX_ATTACHMENT,
        }
    }
}

/// À quel rythme un téléchargement regarde s'il est annulé.
const TICK: Duration = Duration::from_millis(100);

/// Taille maximale du bloc d'en-têtes d'une pièce.
const MAX_HEAD: usize = 16 * 1024;

/// Une lecture qui sait s'arrêter : annulée, muette, ou trop longue.
struct Bounded<'a> {
    stream: BufReader<TcpStream>,
    cancelled: &'a AtomicBool,
    limits: Limits,
    started: Instant,
    last: Instant,
}

impl Bounded<'_> {
    /// Lit ce qui arrive, dans `into`. Zéro : le démon a fermé.
    fn read(&mut self, into: &mut [u8]) -> Result<usize> {
        use std::io::ErrorKind as Kind;
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if self.started.elapsed() >= self.limits.total
                || self.last.elapsed() >= self.limits.stall
            {
                return Err(Error::TooSlow);
            }
            match self.stream.read(into) {
                Ok(read) => {
                    self.last = Instant::now();
                    return Ok(read);
                }
                // Windows dit `TimedOut` là où Unix dit `WouldBlock`.
                Err(source)
                    if matches!(
                        source.kind(),
                        Kind::WouldBlock | Kind::TimedOut | Kind::Interrupted
                    ) => {}
                // Un processus tué produit une réinitialisation sous Windows et une fin de flux
                // sous Linux : c'est le même fait, donc la même réponse.
                Err(source)
                    if matches!(
                        source.kind(),
                        Kind::ConnectionReset | Kind::ConnectionAborted | Kind::UnexpectedEof
                    ) =>
                {
                    return Ok(0);
                }
                Err(source) => return Err(Error::Io(source)),
            }
        }
    }

    /// Le statut et les en-têtes, bornés : un démon qui en enverrait sans fin est arrêté.
    fn head(&mut self) -> Result<(u16, Vec<(String, String)>)> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            if head.len() >= MAX_HEAD || self.read(&mut byte)? == 0 {
                return Err(Error::Malformed);
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&head);
        let mut lines = head.lines();
        let status = lines
            .next()
            .filter(|line| line.starts_with("HTTP/1."))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .ok_or(Error::Malformed)?;
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        Ok((status, headers))
    }
}

/// Alias de commodité.
pub type Result<T> = std::result::Result<T, Error>;

/// Une connexion vers l'API d'un démon.
///
/// La connexion est **réutilisée** d'un appel à l'autre. Ouvrir un TCP par requête ajouterait
/// une poignée de main à chaque appel, ce qui se verrait sur une liste paginée.
pub struct Client {
    stream: BufReader<TcpStream>,
    host: String,
    token: String,
    next_id: u64,
}

/// Écrit à la main : dérivé, il afficherait le jeton, qui ouvre tout le démon.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("host", &self.host)
            .field("next_id", &self.next_id)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Ouvre une connexion vers `host` — `hôte:port`, le port valant [`DEFAULT_PORT`] s'il
    /// est omis.
    ///
    /// # Errors
    ///
    /// [`Error::WouldSendTokenInClear`] si l'hôte n'est pas local, [`Error::Unreachable`] si
    /// le démon ne répond pas.
    pub fn connect(host: &str, token: &str) -> Result<Self> {
        let target = if host.contains(':') {
            host.to_owned()
        } else {
            format!("{host}:{DEFAULT_PORT}")
        };

        let address = target
            .to_socket_addrs()
            .map_err(|_| Error::Address(target.clone()))?
            .next()
            .ok_or_else(|| Error::Address(target.clone()))?;

        // La règle, avant d'ouvrir quoi que ce soit : on ne met pas un secret de boîte mail
        // sur le fil en clair. Vérifiée sur l'adresse **résolue**, pas sur le nom : un nom
        // qui pointe ailleurs que sur la machine n'est pas local, quoi qu'il ressemble.
        if !address.ip().is_loopback() {
            return Err(Error::WouldSendTokenInClear(address.to_string()));
        }

        let stream = TcpStream::connect(address).map_err(|source| Error::Unreachable {
            address: target.clone(),
            source,
        })?;
        // Sans ça, Nagle retient un petit écrit jusqu'à l'acquittement du précédent.
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;

        Ok(Self {
            stream: BufReader::new(stream),
            host: target,
            token: token.to_owned(),
            next_id: 1,
        })
    }

    /// Appelle une méthode et rend son résultat.
    ///
    /// # Errors
    ///
    /// [`Error::Rpc`] si le démon rend une erreur de protocole, les autres variantes si le
    /// transport échoue.
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        // **Avant d'écrire, jamais après** : rien n'est parti, donc rouvrir ne peut pas faire deux
        // envois d'un `outbox.send`. Une panne survenue ensuite reste une panne.
        if self.is_stale() {
            self.stream = Self::connect(&self.host, &self.token)?.stream;
        }

        let id = self.next_id;
        self.next_id += 1;

        let body = serde_json::to_string(&serde_json::json!({
            "jsonrpc": jsonrpc::VERSION,
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|_| Error::Malformed)?;

        let request = format!(
            "POST /api HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nContent-Length: {len}\r\n\r\n{body}",
            host = self.host,
            token = self.token,
            len = body.len(),
        );

        self.stream.get_mut().write_all(request.as_bytes())?;
        self.stream.get_mut().flush()?;

        let (status, payload) = self.read_response()?;
        if status != 200 {
            return Err(Error::Status(status));
        }

        let value: Value = serde_json::from_str(&payload).map_err(|_| Error::Malformed)?;
        // Une réponse dépareillée veut dire que le flux est désynchronisé : tout ce qui
        // suivrait serait faux sans qu'on le voie.
        if value.get("id") != Some(&Value::from(id)) {
            return Err(Error::Malformed);
        }
        if let Some(error) = value.get("error") {
            return Err(Error::Rpc(
                serde_json::from_value(error.clone()).map_err(|_| Error::Malformed)?,
            ));
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Vrai si le démon a refermé la connexion pendant qu'elle ne servait pas — il redémarre, ou il
    /// ferme ce qui se tait trop longtemps. Des octets que personne n'a demandés valent autant : la
    /// réponse suivante serait dépareillée.
    fn is_stale(&self) -> bool {
        let stream = self.stream.get_ref();
        if !self.stream.buffer().is_empty() || stream.set_nonblocking(true).is_err() {
            return true;
        }
        let quiet = matches!(
            stream.peek(&mut [0]),
            Err(source) if source.kind() == std::io::ErrorKind::WouldBlock
        );
        stream.set_nonblocking(false).is_err() || !quiet
    }

    /// Appelle une méthode et désérialise son résultat.
    ///
    /// # Errors
    ///
    /// Comme [`Client::call`], plus [`Error::Malformed`] si le résultat ne correspond pas au
    /// type attendu — ce qui veut dire que le démon ne parle pas la même version du contrat.
    pub fn typed<T: serde::de::DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T> {
        serde_json::from_value(self.call(method, params)?).map_err(|_| Error::Malformed)
    }

    /// Dépose les octets d'un fichier chez le démon, et rend de quoi les joindre.
    ///
    /// `size` est la taille annoncée. Rien n'est tenu en mémoire : le fichier coule vers la socket.
    ///
    /// **La connexion est consommée.** Un dépôt interrompu laisse un flux dont personne ne sait plus
    /// où il en est ; la rendre inutilisable est plus sûr que de compter sur l'appelant.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] et [`Error::Changed`] pour le fichier, les autres variantes pour le
    /// transport.
    pub fn deposit(mut self, source: &mut dyn Read, size: u64) -> Result<crate::dto::Deposited> {
        if size > crate::MAX_ATTACHMENT {
            return Err(Error::TooLarge);
        }
        // Un tunnel mort accepte des octets jusqu'à remplir son tampon, puis plus rien.
        self.stream
            .get_ref()
            .set_write_timeout(Some(WRITE_TIMEOUT))?;
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/octet-stream\r\nContent-Length: {size}\r\n\
             Connection: close\r\n\r\n",
            path = crate::ATTACHMENTS_PATH,
            host = self.host,
            token = self.token,
        );

        let sent = self.stream.get_mut().write_all(head.as_bytes());
        let copied = sent.and_then(|()| {
            let mut bounded = (&mut *source).take(size);
            std::io::copy(&mut bounded, self.stream.get_mut())
        });
        match copied {
            Ok(copied) if copied < size => return Err(Error::Changed),
            Ok(_) => {}
            // Le démon a pu refuser et fermer pendant qu'on écrivait : sa réponse dit pourquoi, et
            // « connexion réinitialisée » ne le dirait pas.
            Err(source) => {
                return match self.read_response() {
                    Ok((status, _)) if status != 200 => Err(Error::Status(status)),
                    _ => Err(Error::Io(source)),
                };
            }
        }
        // Un octet de plus que prévu : ce qui est parti est un début de fichier.
        if source.read(&mut [0])? > 0 {
            return Err(Error::Changed);
        }

        let (status, payload) = self.read_response()?;
        if status != 200 {
            return Err(Error::Status(status));
        }
        let deposited: crate::dto::Deposited =
            serde_json::from_str(&payload).map_err(|_| Error::Malformed)?;
        if deposited.size != size {
            return Err(Error::Malformed);
        }
        Ok(deposited)
    }

    /// Télécharge les octets d'une pièce jointe d'un message reçu.
    ///
    /// `part` est le rang dans la liste de `messages.get`, à partir de zéro. `cancelled` est
    /// regardé dix fois par seconde : un autre fil peut renoncer à tout moment.
    ///
    /// **Le démon n'est pas cru sur parole** : la taille annoncée est exigée et plafonnée avant le
    /// premier octet, la mémoire suit ce qui est réellement reçu, et une pièce plus courte ou plus
    /// longue qu'annoncé n'est pas rendue.
    ///
    /// **La connexion est consommée**, comme par [`Client::deposit`].
    ///
    /// # Errors
    ///
    /// [`Error::Outdated`] si le démon ne connaît pas cette route, [`Error::MissingPart`],
    /// [`Error::PartTooLarge`], [`Error::Incomplete`], [`Error::TooSlow`], [`Error::Cancelled`], ou
    /// une erreur de transport.
    pub fn download(
        mut self,
        message: i64,
        part: usize,
        limits: Limits,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u8>> {
        self.stream
            .get_ref()
            .set_write_timeout(Some(WRITE_TIMEOUT))?;
        self.stream
            .get_ref()
            .set_read_timeout(Some(TICK.min(limits.stall)))?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
             Accept-Encoding: identity\r\nConnection: close\r\n\r\n",
            path = crate::part_path(message, part),
            host = self.host,
            token = self.token,
        );
        self.stream.get_mut().write_all(request.as_bytes())?;
        self.stream.get_mut().flush()?;

        let now = Instant::now();
        let mut incoming = Bounded {
            stream: self.stream,
            cancelled,
            limits,
            started: now,
            last: now,
        };
        let (status, headers) = incoming.head()?;
        let header = |name: &str| {
            headers
                .iter()
                .find(|(it, _)| it == name)
                .map(|(_, value)| value.as_str())
        };

        // Le jeton d'abord : la couche qui le vérifie est devant la route, donc sans sa marque.
        if status == 401 {
            return Err(Error::Status(status));
        }
        // La marque avant le statut : voir `PART_HEADER`.
        if header(crate::PART_HEADER).is_none() {
            return Err(match status {
                200..=299 | 404 | 405 => Error::Outdated,
                other => Error::Status(other),
            });
        }
        match status {
            200 => {}
            404 => return Err(Error::MissingPart),
            413 => return Err(Error::PartTooLarge),
            other => return Err(Error::Status(other)),
        }
        if header("transfer-encoding").is_some() || header("content-encoding").is_some() {
            return Err(Error::Malformed);
        }
        // Deux longueurs annoncées, ou une illisible : ni l'une ni l'autre ne vaut.
        let mut lengths = headers.iter().filter(|(it, _)| it == "content-length");
        let announced: u64 = match (lengths.next(), lengths.next()) {
            (Some((_, value)), None) => value.parse().map_err(|_| Error::Malformed)?,
            _ => return Err(Error::Malformed),
        };
        if announced > crate::MAX_ATTACHMENT.min(limits.bytes) {
            return Err(Error::PartTooLarge);
        }
        let announced = usize::try_from(announced).map_err(|_| Error::PartTooLarge)?;

        // Jamais la taille annoncée d'un coup : elle ne coûte rien à écrire.
        let mut bytes = Vec::new();
        let mut chunk = vec![0; 64 * 1024];
        while bytes.len() < announced {
            let room = chunk.len().min(announced - bytes.len());
            match incoming.read(&mut chunk[..room])? {
                0 => return Err(Error::Incomplete),
                read => bytes.extend_from_slice(&chunk[..read]),
            }
        }
        // Le démon ferme après le dernier octet (`Connection: close`). Un octet de plus veut dire
        // que la taille annoncée était fausse, donc que ce qui précède est un début de fichier.
        incoming.limits.stall = incoming.limits.stall.min(Duration::from_secs(2));
        match incoming.read(&mut [0]) {
            Ok(0) | Err(Error::TooSlow | Error::Io(_)) => Ok(bytes),
            Ok(_) => Err(Error::Incomplete),
            Err(other) => Err(other),
        }
    }

    /// Lit une réponse HTTP : statut et corps.
    ///
    /// Le corps se lit par sa `Content-Length`, exactement, pour que la connexion reste
    /// utilisable ensuite.
    fn read_response(&mut self) -> Result<(u16, String)> {
        let mut line = String::new();
        if self.stream.read_line(&mut line)? == 0 {
            return Err(Error::Malformed);
        }
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .ok_or(Error::Malformed)?;

        let mut length = None;
        loop {
            let mut header = String::new();
            let read = self.stream.read_line(&mut header)?;
            if read == 0 || header == "\r\n" || header == "\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse::<usize>().ok();
            }
        }

        let body = match length {
            None | Some(0) => String::new(),
            Some(len) if len > MAX_RESPONSE => return Err(Error::Malformed),
            Some(len) => {
                let mut buffer = vec![0u8; len];
                self.stream.read_exact(&mut buffer)?;
                String::from_utf8(buffer).map_err(|_| Error::Malformed)?
            }
        };
        Ok((status, body))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_never_displayed() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let client = Client::connect(&host, "un-jeton-secret").unwrap();
        let said = format!("{client:?} {client:#?}");
        assert!(!said.contains("un-jeton-secret"), "{said}");
        // Le contrôle inverse : c'est bien le client qui est affiché.
        assert!(said.contains(&host), "{said}");
    }

    #[test]
    fn a_non_local_host_is_refused_before_anything_is_sent() {
        // La garantie : le refus arrive **avant** l'ouverture de la socket, donc le jeton ne
        // part jamais, même partiellement.
        let error = Client::connect("192.0.2.1:7847", "un-jeton-secret").unwrap_err();
        assert!(matches!(error, Error::WouldSendTokenInClear(_)));
        // Et le message ne recopie pas le jeton qu'il vient de refuser d'envoyer.
        assert!(!error.to_string().contains("un-jeton-secret"));
    }

    #[test]
    fn the_refusal_says_what_to_do_instead() {
        let error = Client::connect("203.0.113.7:7847", "jeton").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("tunnel"), "{message}");
        assert!(message.contains("127.0.0.1"), "{message}");
    }

    #[test]
    fn a_loopback_host_gets_past_the_check_and_fails_on_connection() {
        // Rien n'écoute : l'erreur doit être « injoignable », pas « refusé ». C'est ce qui
        // distingue une règle de sécurité d'un démon éteint, et un utilisateur a besoin de
        // savoir lequel des deux le concerne.
        let error = Client::connect("127.0.0.1:1", "jeton").unwrap_err();
        assert!(matches!(error, Error::Unreachable { .. }), "{error:?}");
    }

    #[test]
    fn the_default_port_is_used_when_none_is_given() {
        // Pas de port dans l'adresse : le défaut s'applique, et la vérification de localité
        // aussi.
        let error = Client::connect("localhost", "jeton").unwrap_err();
        assert!(
            matches!(error, Error::Unreachable { .. } | Error::Address(_)),
            "{error:?}"
        );
    }

    #[test]
    fn an_unresolvable_host_is_named_as_such() {
        let error = Client::connect("hote.invalide.qui.nexiste.pas:7847", "jeton").unwrap_err();
        assert!(matches!(error, Error::Address(_)), "{error:?}");
    }

    /// Un faux démon : lit la demande, écrit ce que `answer` écrit, et ferme.
    fn liar(answer: impl FnOnce(&mut TcpStream) + Send + 'static) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while request.read_line(&mut line).unwrap_or(0) > 2 {
                line.clear();
            }
            answer(&mut stream);
        });
        address
    }

    /// Lit une demande entière et rend son identifiant.
    fn asked(stream: &mut BufReader<TcpStream>) -> Value {
        let (mut line, mut length) = (String::new(), 0);
        while stream.read_line(&mut line).unwrap() > 2 {
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.trim().parse().unwrap();
            }
            line.clear();
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()["id"].clone()
    }

    #[test]
    fn a_connection_closed_while_idle_is_reopened_before_anything_is_sent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (closed, is_closed) = std::sync::mpsc::channel();
        let daemon = std::thread::spawn(move || {
            // Deux demandes sur la première connexion : une connexion vivante est réutilisée.
            for turns in [2, 1] {
                let mut stream = BufReader::new(listener.accept().unwrap().0);
                for _ in 0..turns {
                    let body = serde_json::json!({"jsonrpc": "2.0", "id": asked(&mut stream),
                        "result": turns})
                    .to_string();
                    write!(
                        stream.get_mut(),
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
                drop(stream);
                closed.send(()).unwrap();
            }
        });

        let mut client = Client::connect(&address, "jeton").unwrap();
        assert_eq!(client.call("a", Value::Null).unwrap(), 2);
        assert_eq!(client.call("b", Value::Null).unwrap(), 2);
        is_closed.recv().unwrap();
        // La fermeture est faite ; le système la remet à ce bout-ci quand il veut.
        let deadline = Instant::now() + Duration::from_secs(300);
        while !client.is_stale() {
            assert!(Instant::now() < deadline, "fermeture jamais vue");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.call("c", Value::Null).unwrap(), 1);
        daemon.join().unwrap();
    }

    const QUICK: Limits = Limits {
        stall: Duration::from_millis(300),
        total: Duration::from_millis(1_500),
        bytes: crate::MAX_ATTACHMENT,
    };

    /// Pour ce qui n'est pas une affaire de temps : avec [`QUICK`], une machine chargée répondait
    /// « trop lent » à la place du refus attendu.
    const PATIENT: Limits = Limits {
        stall: Duration::from_secs(60),
        total: Duration::from_secs(120),
        bytes: crate::MAX_ATTACHMENT,
    };

    fn fetch(host: &str, limits: Limits) -> Result<Vec<u8>> {
        Client::connect(host, "jeton")?.download(7, 1, limits, &AtomicBool::new(false))
    }

    /// Une réponse conforme, à la taille annoncée près.
    fn part(announced: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\n{}: 1\r\nContent-Length: {announced}\r\n\r\n",
            crate::PART_HEADER
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn answered(raw: Vec<u8>) -> Result<Vec<u8>> {
        fetch(
            &liar(move |stream| {
                let _ = stream.write_all(&raw);
            }),
            PATIENT,
        )
    }

    #[test]
    fn an_honest_part_is_returned_whole() {
        // Le témoin de tous les refus qui suivent : le même faux démon, sans le mensonge.
        assert_eq!(answered(part("5", b"bytes")).unwrap(), b"bytes");
        assert_eq!(answered(part("0", b"")).unwrap(), b"");
    }

    #[test]
    fn a_wrong_length_never_yields_a_truncated_file() {
        for (announced, body) in [("9", &b"court"[..]), ("3", &b"trop long"[..])] {
            let error = answered(part(announced, body)).unwrap_err();
            assert!(
                matches!(error, Error::Incomplete),
                "{announced} : {error:?}"
            );
        }
    }

    #[test]
    fn a_size_beyond_the_limit_is_refused_before_the_body() {
        let huge = (crate::MAX_ATTACHMENT + 1).to_string();
        let error = answered(part(&huge, b"")).unwrap_err();
        assert!(matches!(error, Error::PartTooLarge), "{error:?}");
        // À la limite exacte, c'est le corps manquant qui est refusé : la borne n'est pas trop basse.
        let exact = crate::MAX_ATTACHMENT.to_string();
        let error = answered(part(&exact, b"x")).unwrap_err();
        assert!(matches!(error, Error::Incomplete), "{error:?}");
    }

    #[test]
    fn a_length_that_is_absent_double_or_unreadable_is_refused() {
        let marked = |rest: &str| {
            format!(
                "HTTP/1.1 200 OK\r\n{}: 1\r\n{rest}\r\nabc",
                crate::PART_HEADER
            )
            .into_bytes()
        };
        for raw in [
            marked(""),
            marked("Content-Length: 3\r\nContent-Length: 2\r\n"),
            marked("Content-Length: -3\r\n"),
            marked("Content-Length: 3\r\nTransfer-Encoding: chunked\r\n"),
        ] {
            let error = answered(raw).unwrap_err();
            assert!(matches!(error, Error::Malformed), "{error:?}");
        }
    }

    #[test]
    fn an_endless_answer_is_stopped() {
        // Des en-têtes sans fin : arrêtés par la taille, bien avant l'échéance.
        let started = Instant::now();
        let error = fetch(
            &liar(|stream| {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
                while stream.write_all(b"X-Bruit: encore\r\n").is_ok() {}
            }),
            PATIENT,
        )
        .unwrap_err();
        assert!(matches!(error, Error::Malformed), "{error:?}");
        assert!(started.elapsed() < PATIENT.total);

        // Un corps sans fin derrière une petite annonce : jamais plus que l'annonce en mémoire.
        let error = fetch(
            &liar(|stream| {
                let _ = stream.write_all(&part("10", b""));
                while stream.write_all(&[7; 4096]).is_ok() {}
            }),
            PATIENT,
        )
        .unwrap_err();
        assert!(matches!(error, Error::Incomplete), "{error:?}");
    }

    #[test]
    fn a_silent_or_dripping_daemon_does_not_hold_the_thread() {
        let started = Instant::now();
        let error = fetch(
            &liar(|stream| {
                let _ = stream.write_all(&part("10", b"abc"));
                // Muet, la connexion ouverte, jusqu'à ce que le client parte.
                let _ = std::io::Read::read(stream, &mut [0]);
            }),
            Limits {
                stall: QUICK.stall,
                ..PATIENT
            },
        )
        .unwrap_err();
        assert!(matches!(error, Error::TooSlow), "{error:?}");
        // Le silence l'a arrêté, pas l'échéance totale.
        assert!(started.elapsed() < PATIENT.total);

        // Un octet toutes les 50 ms n'est jamais muet une minute : seule l'échéance totale l'arrête.
        let started = Instant::now();
        let error = fetch(
            &liar(|stream| {
                let _ = stream.write_all(&part("1000", b""));
                while stream.write_all(b"x").is_ok() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }),
            Limits {
                stall: PATIENT.stall,
                ..QUICK
            },
        )
        .unwrap_err();
        assert!(matches!(error, Error::TooSlow), "{error:?}");
        assert!(started.elapsed() >= QUICK.total);
    }

    #[test]
    fn a_download_can_be_given_up() {
        let host = liar(|stream| {
            let _ = stream.write_all(&part("10", b"abc"));
            // Muet jusqu'à ce que le client parte : seule l'annulation peut finir l'appel.
            let _ = std::io::Read::read(stream, &mut [0]);
        });
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let other = std::sync::Arc::clone(&cancelled);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            other.store(true, Ordering::Relaxed);
        });
        let error = Client::connect(&host, "jeton")
            .unwrap()
            .download(7, 1, PATIENT, &cancelled)
            .unwrap_err();
        assert!(matches!(error, Error::Cancelled), "{error:?}");
    }

    #[test]
    fn an_older_daemon_is_named_as_such_and_nothing_else_is() {
        // Sans front, il répond 404. Avec un front, il rend sa page d'accueil en 200 : c'est le
        // cas dangereux, celui qui enregistrerait du HTML sous le nom d'une facture.
        for raw in [
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 6\r\n\r\n<html>",
        ] {
            let error = answered(raw.into()).unwrap_err();
            assert!(matches!(error, Error::Outdated), "{error:?}");
            assert!(error.to_string().contains("mis à jour"));
        }

        // Le même 404, marqué : la pièce manque, le démon est à jour.
        let missing = format!(
            "HTTP/1.1 404 Not Found\r\n{}: 1\r\nContent-Length: 0\r\n\r\n",
            crate::PART_HEADER
        );
        let error = answered(missing.into()).unwrap_err();
        assert!(matches!(error, Error::MissingPart), "{error:?}");
        // Et un jeton refusé reste un jeton refusé.
        let refused = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
        let error = answered(refused.into()).unwrap_err();
        assert!(matches!(error, Error::Status(401)), "{error:?}");
    }

    #[test]
    fn a_caller_can_ask_for_less_than_the_limit() {
        let small = |bytes| {
            let limits = Limits { bytes, ..PATIENT };
            let host = liar(|stream| {
                let _ = stream.write_all(&part("5", b"bytes"));
            });
            Client::connect(&host, "jeton")
                .unwrap()
                .download(7, 1, limits, &AtomicBool::new(false))
        };
        assert_eq!(small(5).unwrap(), b"bytes");
        let error = small(4).unwrap_err();
        assert!(matches!(error, Error::PartTooLarge), "{error:?}");
    }
}
