//! Le serveur mis à l'épreuve **par une vraie connexion TCP**.
//!
//! ## Pourquoi ces tests existent en plus des tests unitaires
//!
//! Les tests unitaires de `mailfake` couvrent des fonctions pures : découper une commande,
//! développer un ensemble d'UID. Ils ne disent rien du serveur, qui n'a jamais reçu un octet.
//!
//! Et pour un harnais, c'est la seule chose qui compte. **Une panne qui ne se déclenche pas
//! est pire que pas de panne** : elle ferait passer le client de l'étape 3 pour correct alors
//! que rien ne l'a éprouvé. Chaque [`Fault`] a donc ici un test qui vérifie qu'elle produit
//! bien le comportement fautif annoncé — et pas seulement qu'elle est acceptée en
//! configuration.
//!
//! ## Le client de test compte les octets
//!
//! Il lit les littéraux `{n}` en comptant n octets, jamais « jusqu'à la parenthèse ». C'est
//! une condition de validité : un client qui lirait par délimiteur ne verrait pas la
//! différence entre un littéral correct et un littéral tronqué, donc il ne pourrait pas
//! prouver que la panne fonctionne.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use mailfake::{Config, Fault, Mailbox, Message, Omission, Server};

/// Un client IMAP minimal, écrit pour ces tests seulement.
struct Client {
    reader: BufReader<TcpStream>,
    stream: TcpStream,
    tag: u32,
}

/// Un morceau de réponse : une ligne, ou les octets d'un littéral.
#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Line(String),
    Literal(Vec<u8>),
}

impl Client {
    fn connect(server: &Server) -> Self {
        let stream = TcpStream::connect(server.address()).expect("connexion au serveur de test");
        // Court exprès : plusieurs pannes font que rien n'arrivera jamais, et un test qui
        // attend trente secondes pour le constater est un test qu'on désactive.
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("délai de lecture");
        Self {
            reader: BufReader::new(stream.try_clone().expect("dupliquer le socket")),
            stream,
            tag: 0,
        }
    }

    /// Lit une ligne, sans le `CRLF`. `None` si la connexion est fermée ou muette.
    fn line(&mut self) -> Option<String> {
        let mut raw = Vec::new();
        match self.reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        while raw.last().is_some_and(|it| *it == b'\n' || *it == b'\r') {
            raw.pop();
        }
        Some(String::from_utf8_lossy(&raw).into_owned())
    }

    /// Envoie une commande étiquetée et rend son étiquette.
    fn send(&mut self, command: &str) -> String {
        self.tag += 1;
        let tag = format!("a{}", self.tag);
        write!(self.stream, "{tag} {command}\r\n").expect("écriture de la commande");
        self.stream.flush().expect("vidage");
        tag
    }

    /// Lit jusqu'à la réponse étiquetée, en comptant les littéraux.
    ///
    /// Rend tous les morceaux, la ligne étiquetée comprise. S'arrête aussi quand la connexion
    /// se ferme — ce qui est le cas normal sous plusieurs pannes, et le test le vérifie alors
    /// à l'absence de ligne étiquetée.
    fn collect(&mut self, tag: &str) -> Vec<Piece> {
        let mut out = Vec::new();
        loop {
            let Some(line) = self.line() else { return out };
            let literal = literal_length(&line);
            let tagged = line.starts_with(&format!("{tag} "));
            out.push(Piece::Line(line));

            if let Some(length) = literal {
                let mut bytes = vec![0_u8; length];
                match self.reader.read_exact(&mut bytes) {
                    // **Compté, jamais délimité.** C'est ce qui rend la troncature visible.
                    Ok(()) => out.push(Piece::Literal(bytes)),
                    Err(_) => return out,
                }
            }
            if tagged {
                return out;
            }
        }
    }

    /// S'authentifie avec les identifiants de [`Config::with_inbox`].
    fn login(&mut self) -> Vec<Piece> {
        let tag = self.send("LOGIN marie@exemple.fr secret");
        self.collect(&tag)
    }
}

/// La longueur annoncée par un `{n}` en fin de ligne.
fn literal_length(line: &str) -> Option<usize> {
    let inner = line.rsplit_once('{')?.1.strip_suffix('}')?;
    inner.parse().ok()
}

/// Les lignes d'une réponse, à plat.
fn lines(pieces: &[Piece]) -> Vec<String> {
    pieces
        .iter()
        .filter_map(|it| match it {
            Piece::Line(line) => Some(line.clone()),
            Piece::Literal(_) => None,
        })
        .collect()
}

/// Les littéraux d'une réponse.
fn literals(pieces: &[Piece]) -> Vec<Vec<u8>> {
    pieces
        .iter()
        .filter_map(|it| match it {
            Piece::Literal(bytes) => Some(bytes.clone()),
            Piece::Line(_) => None,
        })
        .collect()
}

/// Vrai si une des lignes contient le fragment.
fn has(pieces: &[Piece], fragment: &str) -> bool {
    lines(pieces).iter().any(|it| it.contains(fragment))
}

/// Les en-têtes de réponse `FETCH`, et rien d'autre.
///
/// `contains("FETCH")` ne suffit pas, et c'est un piège dans lequel la première version de ce
/// fichier est tombée : la ligne étiquetée `a4 OK UID FETCH terminé` contient le mot aussi.
/// Elle n'a pas de littéral, donc en extraire une longueur paniquait — dans le test, pas dans
/// le serveur.
fn fetch_heads(pieces: &[Piece]) -> Vec<String> {
    lines(pieces)
        .into_iter()
        .filter(|it| it.starts_with("* ") && it.contains(" FETCH ("))
        .collect()
}

// ---------------------------------------------------------------------------
// Le chemin correct. Sans lui, aucun test de panne ne veut rien dire : un
// serveur qui échoue toujours « réussirait » toutes les pannes.
// ---------------------------------------------------------------------------

#[test]
fn the_greeting_announces_the_capabilities() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);

    let greeting = client.line().expect("pas de salut");
    assert!(greeting.starts_with("* OK [CAPABILITY "), "{greeting}");
    assert!(greeting.contains("IMAP4rev1"), "{greeting}");
    assert!(greeting.contains("CONDSTORE"), "{greeting}");
}

#[test]
fn login_succeeds_with_the_right_credentials() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();

    let reply = client.login();
    assert!(has(&reply, "OK LOGIN"), "{:?}", lines(&reply));
}

#[test]
fn login_fails_with_the_wrong_password() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();

    let tag = client.send("LOGIN marie@exemple.fr pas-le-bon");
    let reply = client.collect(&tag);
    assert!(has(&reply, "NO"), "{:?}", lines(&reply));
}

#[test]
fn selecting_before_authenticating_is_refused() {
    // Un serveur qui pardonne cache au client qu'il a émis ses commandes dans le mauvais
    // ordre — et le fournisseur, lui, ne pardonnera pas.
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();

    let tag = client.send("SELECT INBOX");
    let reply = client.collect(&tag);
    assert!(has(&reply, "BAD"), "{:?}", lines(&reply));
}

#[test]
fn list_returns_the_mailbox_with_its_delimiter() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();

    let tag = client.send("LIST \"\" *");
    let reply = client.collect(&tag);
    assert!(
        has(&reply, "* LIST (\\HasNoChildren) \"/\" \"INBOX\""),
        "{:?}",
        lines(&reply)
    );
    assert!(has(&reply, "OK LIST"), "{:?}", lines(&reply));
}

#[test]
fn select_announces_uidvalidity_uidnext_and_highest_modseq() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();

    let tag = client.send("SELECT INBOX");
    let reply = client.collect(&tag);
    assert!(has(&reply, "* 3 EXISTS"), "{:?}", lines(&reply));
    assert!(has(&reply, "[UIDVALIDITY 1000]"), "{:?}", lines(&reply));
    assert!(has(&reply, "[UIDNEXT 4]"), "{:?}", lines(&reply));
    assert!(has(&reply, "[HIGHESTMODSEQ 3]"), "{:?}", lines(&reply));
}

#[test]
fn selecting_an_unknown_mailbox_is_refused() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();

    let tag = client.send("SELECT \"Boîte inventée\"");
    let reply = client.collect(&tag);
    assert!(has(&reply, "NO"), "{:?}", lines(&reply));
}

#[test]
fn uid_fetch_returns_bodies_whose_length_matches_the_announcement() {
    // Le test de référence du littéral : la longueur annoncée et le nombre d'octets lus
    // doivent coïncider. Tout le reste du fichier en dépend.
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("UID FETCH 1:* (UID FLAGS BODY[])");
    let reply = client.collect(&tag);

    let bodies = literals(&reply);
    assert_eq!(bodies.len(), 3, "{:?}", lines(&reply));
    for (index, line) in fetch_heads(&reply).iter().enumerate() {
        let declared = literal_length(line).expect("longueur annoncée");
        assert_eq!(
            declared,
            bodies[index].len(),
            "longueur annoncée et octets lus divergent"
        );
    }
    assert!(bodies[0].starts_with(b"From: Marie"), "corps inattendu");
    assert!(has(&reply, "OK UID FETCH"), "{:?}", lines(&reply));
}

#[test]
fn uid_fetch_of_one_uid_returns_only_that_one() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("UID FETCH 2 (UID BODY[])");
    let reply = client.collect(&tag);
    assert_eq!(literals(&reply).len(), 1, "{:?}", lines(&reply));
    assert!(has(&reply, "UID 2"), "{:?}", lines(&reply));
}

#[test]
fn changed_since_filters_on_modseq() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("ENABLE CONDSTORE");
    let reply = client.collect(&tag);
    assert!(has(&reply, "* ENABLED CONDSTORE"), "{:?}", lines(&reply));
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    // Les MODSEQ valent 1, 2, 3 : au-delà de 2, il ne reste que le troisième.
    let tag = client.send("UID FETCH 1:* (UID BODY[]) (CHANGEDSINCE 2)");
    let reply = client.collect(&tag);
    assert_eq!(literals(&reply).len(), 1, "{:?}", lines(&reply));
    assert!(has(&reply, "UID 3"), "{:?}", lines(&reply));
}

#[test]
fn fetch_by_sequence_number_is_refused() {
    // Le serveur refuse ce que la synchronisation ne doit jamais émettre.
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("FETCH 1 (BODY[])");
    let reply = client.collect(&tag);
    assert!(has(&reply, "BAD"), "{:?}", lines(&reply));
}

#[test]
fn a_mailbox_name_with_spaces_survives_the_round_trip() {
    // `[Gmail]/Tous les messages` est le cas ordinaire, pas la curiosité.
    let name = "[Gmail]/Tous les messages";
    let config = Config::with_inbox().with_mailboxes(vec![Mailbox::new(
        name,
        7,
        vec![Message::simple(1, "a")],
    )]);
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();

    let tag = client.send(&format!("SELECT \"{name}\""));
    let reply = client.collect(&tag);
    assert!(has(&reply, "[UIDVALIDITY 7]"), "{:?}", lines(&reply));
}

#[test]
fn an_unparsable_line_gets_an_answer_rather_than_silence() {
    // Ne rien répondre laisserait le client attendre pour toujours — c'est un blocage, pas
    // une erreur, et c'est bien plus dur à diagnostiquer.
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();

    write!(client.stream, "\r\n").expect("écriture");
    client.stream.flush().expect("vidage");
    assert_eq!(client.line().as_deref(), Some("* BAD ligne illisible"));
}

#[test]
fn logout_says_bye_and_closes() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();

    let tag = client.send("LOGOUT");
    let reply = client.collect(&tag);
    assert!(has(&reply, "* BYE"), "{:?}", lines(&reply));
    assert!(has(&reply, "OK LOGOUT"), "{:?}", lines(&reply));
    assert!(client.line().is_none(), "la connexion est restée ouverte");
}

// ---------------------------------------------------------------------------
// Les pannes. Une par test, et chacune vérifie le comportement **fautif**,
// pas seulement que la configuration a été acceptée.
// ---------------------------------------------------------------------------

#[test]
fn a_truncated_literal_sends_fewer_bytes_than_announced_then_hangs_up() {
    let config = Config::with_inbox().with_fault(Fault::TruncatedLiteral { uid: 1, sent: 10 });
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("UID FETCH 1 (UID BODY[])");
    let reply = client.collect(&tag);

    let head = fetch_heads(&reply)
        .into_iter()
        .next()
        .expect("aucune réponse FETCH");
    let declared = literal_length(&head).expect("longueur annoncée");
    assert!(declared > 10, "la longueur annoncée devait rester entière");
    // `read_exact` échoue sur une connexion fermée avant la fin : le littéral n'est donc pas
    // rendu du tout, et c'est la preuve que la troncature est passée. Un client qui lirait
    // « jusqu'à la parenthèse » ne verrait aucune différence.
    assert!(
        literals(&reply).is_empty(),
        "le littéral complet est arrivé : la troncature n'a pas eu lieu"
    );
    assert!(
        !has(&reply, "OK UID FETCH"),
        "le serveur a terminé sa réponse alors qu'il devait raccrocher"
    );
}

#[test]
fn an_announced_length_may_exceed_the_bytes_that_follow() {
    // Le client attend des octets qui ne viendront jamais. C'est la panne qui bloque un
    // client naïf plutôt que de le faire échouer.
    let config =
        Config::with_inbox().with_fault(Fault::LiteralLengthMismatch { uid: 1, delta: 50 });
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("UID FETCH 1 (UID BODY[])");
    let reply = client.collect(&tag);

    let head = fetch_heads(&reply)
        .into_iter()
        .next()
        .expect("aucune réponse FETCH");
    let declared = literal_length(&head).expect("longueur annoncée");
    let real = Message::simple(1, "facture").body.len();
    assert_eq!(declared, real + 50, "l'écart annoncé n'a pas été appliqué");
}

#[test]
fn an_announced_length_may_fall_short_of_the_bytes_that_follow() {
    // Le miroir du cas précédent : le client prend la fin du corps pour de la syntaxe IMAP.
    let config =
        Config::with_inbox().with_fault(Fault::LiteralLengthMismatch { uid: 1, delta: -20 });
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("UID FETCH 1 (UID BODY[])");
    let reply = client.collect(&tag);

    let head = fetch_heads(&reply)
        .into_iter()
        .next()
        .expect("aucune réponse FETCH");
    let declared = literal_length(&head).expect("longueur annoncée");
    let real = Message::simple(1, "facture").body.len();
    assert_eq!(declared, real - 20);
    // Les octets en trop sont bien partis : ils polluent le flux après le littéral.
    let literal = literals(&reply).into_iter().next().expect("littéral");
    assert_eq!(
        literal.len(),
        declared,
        "le client a lu la longueur annoncée"
    );
}

#[test]
fn uidvalidity_changes_between_two_selects() {
    // Ce qu'un serveur fait après une restauration de sauvegarde : tous les UID connus
    // deviennent faux d'un coup.
    let config = Config::with_inbox().with_fault(Fault::UidvalidityChangesOnSelect);
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();

    let first = {
        let tag = client.send("SELECT INBOX");
        uidvalidity(&client.collect(&tag))
    };
    let second = {
        let tag = client.send("SELECT INBOX");
        uidvalidity(&client.collect(&tag))
    };
    assert_ne!(first, second, "UIDVALIDITY n'a pas bougé");
}

#[test]
fn uidvalidity_is_stable_without_the_fault() {
    // Le contrôle du test précédent. Sans lui, un serveur qui changerait toujours
    // d'UIDVALIDITY passerait pour correct.
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();

    let first = {
        let tag = client.send("SELECT INBOX");
        uidvalidity(&client.collect(&tag))
    };
    let second = {
        let tag = client.send("SELECT INBOX");
        uidvalidity(&client.collect(&tag))
    };
    assert_eq!(first, second);
}

/// La valeur de `[UIDVALIDITY n]` dans une réponse de `SELECT`.
fn uidvalidity(pieces: &[Piece]) -> u32 {
    lines(pieces)
        .iter()
        .find_map(|line| {
            let inner = line.split_once("[UIDVALIDITY ")?.1;
            inner.split_once(']')?.0.parse().ok()
        })
        .expect("aucun UIDVALIDITY dans la réponse")
}

#[test]
fn a_server_may_announce_condstore_then_refuse_it() {
    // **Le test du chemin de repli.** Un repli qu'on n'exécute jamais n'existe pas.
    let config = Config::without_condstore().with_fault(Fault::AdvertisesCondstoreThenRefuses);
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);

    let greeting = client.line().expect("salut");
    assert!(greeting.contains("CONDSTORE"), "l'annonce doit être là");
    client.login();

    let tag = client.send("ENABLE CONDSTORE");
    let reply = client.collect(&tag);
    assert!(has(&reply, "NO"), "{:?}", lines(&reply));

    let tag = client.send("SELECT INBOX");
    client.collect(&tag);
    let tag = client.send("UID FETCH 1:* (UID) (CHANGEDSINCE 1)");
    let reply = client.collect(&tag);
    assert!(has(&reply, "BAD"), "{:?}", lines(&reply));
}

#[test]
fn a_server_without_condstore_omits_highest_modseq() {
    // Le chemin de repli légitime : le serveur ne prétend rien, et le client doit s'en
    // sortir par plages d'UID.
    let server = Server::start(Config::without_condstore()).expect("démarrage");
    let mut client = Client::connect(&server);
    let greeting = client.line().expect("salut");
    assert!(!greeting.contains("CONDSTORE"));
    client.login();

    let tag = client.send("SELECT INBOX");
    let reply = client.collect(&tag);
    assert!(!has(&reply, "HIGHESTMODSEQ"), "{:?}", lines(&reply));
    assert!(has(&reply, "[UIDNEXT 4]"), "{:?}", lines(&reply));
}

#[test]
fn the_connection_can_be_cut_in_the_middle_of_a_response() {
    // Le câble débranché. La coupure tombe à l'intérieur du salut, donc pas à une frontière
    // propre : c'est ce que le budget d'octets achète.
    let config = Config::with_inbox().with_fault(Fault::ClosesAfter { after: 12 });
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);

    let first = client.line();
    assert!(
        first.is_none_or(|it| it.len() <= 12),
        "le serveur a écrit plus que son budget"
    );
    assert!(client.line().is_none(), "la connexion devait être fermée");
}

#[test]
fn login_can_be_refused_outright() {
    let config = Config::with_inbox().with_fault(Fault::RefusesLogin);
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();

    let reply = client.login();
    assert!(has(&reply, "NO"), "{:?}", lines(&reply));

    // Et l'état n'a pas changé : ce qui suit doit rester refusé.
    let tag = client.send("SELECT INBOX");
    let reply = client.collect(&tag);
    assert!(has(&reply, "BAD"), "{:?}", lines(&reply));
}

#[test]
fn a_sequence_number_may_point_outside_the_mailbox() {
    // Un client qui indexe par numéro de séquence écrira le message au mauvais endroit.
    // C'est la raison pour laquelle la synchronisation ne doit jamais s'y appuyer.
    let config = Config::with_inbox().with_fault(Fault::ImpossibleSequenceNumber);
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("UID FETCH 1 (UID BODY[])");
    let reply = client.collect(&tag);
    let head = fetch_heads(&reply)
        .into_iter()
        .next()
        .expect("aucune réponse FETCH");
    let sequence: usize = head
        .split_whitespace()
        .nth(1)
        .and_then(|it| it.parse().ok())
        .expect("numéro de séquence");
    assert!(sequence > 3, "le numéro devait sortir de la boîte : {head}");
    // L'UID, lui, reste juste — c'est ce sur quoi le client doit s'appuyer.
    assert!(has(&reply, "UID 1"), "{:?}", lines(&reply));
}

#[test]
fn the_same_uid_may_arrive_twice_in_one_response() {
    // Vu chez des serveurs sous charge. Le client doit être idempotent, pas surpris.
    let config = Config::with_inbox().with_fault(Fault::DuplicateUid { uid: 2 });
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    client.collect(&tag);

    let tag = client.send("UID FETCH 1:* (UID BODY[])");
    let reply = client.collect(&tag);

    let twos = lines(&reply)
        .iter()
        .filter(|it| it.contains("UID 2 "))
        .count();
    assert_eq!(twos, 2, "{:?}", lines(&reply));
    assert_eq!(
        literals(&reply).len(),
        4,
        "quatre corps pour trois messages"
    );
}

#[test]
fn a_mailbox_name_that_is_not_valid_utf8_is_served_as_is() {
    // Le nom part en octets. Un serveur qui le ferait passer par une chaîne Rust le
    // remplacerait par des caractères de remplacement, ce qui désamorcerait le cas.
    let raw: Vec<u8> = vec![b'I', b'N', b'&', 0xFF, 0xFE, b'X'];
    let config = Config::with_inbox().with_mailboxes(vec![Mailbox {
        name: raw.clone(),
        ..Mailbox::new("x", 3, Vec::new())
    }]);
    let server = Server::start(config).expect("démarrage");

    // Lu en octets, sans passer par `Client` : tout l'intérêt est de ne pas convertir.
    let mut stream = TcpStream::connect(server.address()).expect("connexion");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("délai");
    let mut reader = BufReader::new(stream.try_clone().expect("dupliquer"));
    let mut greeting = Vec::new();
    reader.read_until(b'\n', &mut greeting).expect("salut");
    write!(stream, "a1 LOGIN marie@exemple.fr secret\r\n").expect("login");
    let mut ok = Vec::new();
    reader.read_until(b'\n', &mut ok).expect("réponse");
    write!(stream, "a2 LIST \"\" *\r\n").expect("list");
    let mut listing = Vec::new();
    reader.read_until(b'\n', &mut listing).expect("liste");

    let found = listing
        .windows(raw.len())
        .any(|window| window == raw.as_slice());
    assert!(
        found,
        "le nom n'est pas ressorti octet pour octet : {listing:?}"
    );
}

#[test]
fn two_clients_are_served_at_the_same_time() {
    // Servir en série est le défaut qui a bloqué le harnais du critère 8 pendant une
    // exécution entière : un client qui ouvre et attend retenait la boucle pour tout le
    // monde. Ici, le premier client ne finit jamais sa session.
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut idle = Client::connect(&server);
    idle.line();

    let mut busy = Client::connect(&server);
    busy.line();
    busy.login();
    let tag = busy.send("SELECT INBOX");
    let reply = busy.collect(&tag);
    assert!(has(&reply, "OK"), "le deuxième client a été bloqué");
}

// ---------------------------------------------------------------------------
// Les écritures du déplacement côté serveur. Chaque règle que le client doit tenir —
// jamais `EXPUNGE`, jamais un second `COPY` — n'est vérifiable que si ce serveur fait
// vraiment ce que la commande dit, y compris quand c'est destructeur.
// ---------------------------------------------------------------------------

/// Une `INBOX` de trois messages et une `Trash` vide, avec les extensions demandées.
fn two_boxes(config: Config) -> Config {
    config.with_mailboxes(vec![
        Mailbox::new(
            "INBOX",
            1_000,
            vec![
                Message::simple(1, "facture"),
                Message::simple(2, "devis"),
                Message::simple(3, "relance"),
            ],
        ),
        Mailbox::new("Trash", 2_000, Vec::new()).with_attribute("\\Trash"),
    ])
}

/// Connecté, authentifié, `INBOX` sélectionnée en écriture.
fn selected(server: &Server) -> Client {
    let mut client = Client::connect(server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    let reply = client.collect(&tag);
    assert!(has(&reply, "OK"), "{:?}", lines(&reply));
    client
}

/// Les UID d'une boîte, chez le serveur.
fn uids(server: &Server, name: &str) -> Vec<u32> {
    server
        .mailbox(name)
        .expect("boîte connue")
        .messages
        .iter()
        .map(|it| it.uid)
        .collect()
}

#[test]
fn select_is_read_write_and_examine_read_only() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    assert!(has(&client.collect(&tag), "[READ-WRITE]"));
    let tag = client.send("EXAMINE INBOX");
    assert!(has(&client.collect(&tag), "[READ-ONLY]"));
}

#[test]
fn the_log_keeps_every_command_without_tag_and_masks_the_secret() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID EXPUNGE 2");
    client.collect(&tag);

    let log = server.commands();
    assert_eq!(log[0], "LOGIN <masqué>", "{log:?}");
    assert!(
        log.iter().all(|it| !it.contains("secret")),
        "le mot de passe est au journal : {log:?}"
    );
    assert!(log.contains(&"SELECT INBOX".to_owned()), "{log:?}");
    // Sans étiquette, et avec son nom complet : un `UID EXPUNGE` ne passe jamais pour un nu.
    assert!(log.contains(&"UID EXPUNGE 2".to_owned()), "{log:?}");
    assert!(!log.iter().any(|it| it == "EXPUNGE"), "{log:?}");
}

#[test]
fn a_plain_expunge_purges_every_deleted_message_and_uid_expunge_only_the_named() {
    // Le message 1 est marqué supprimé « par un autre client » ; on marque le 2.
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    for uid in [1, 2] {
        let tag = client.send(&format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)"));
        assert!(has(&client.collect(&tag), "OK"));
    }

    // `UID EXPUNGE 2` : le 1 reste, malgré son `\Deleted`.
    let tag = client.send("UID EXPUNGE 2");
    let reply = client.collect(&tag);
    assert!(has(&reply, "* 2 EXPUNGE"), "{:?}", lines(&reply));
    assert_eq!(uids(&server, "INBOX"), vec![1, 3]);

    // Le contrôle inverse : `EXPUNGE` nu emporte le message de l'autre client.
    let tag = client.send("EXPUNGE");
    let reply = client.collect(&tag);
    assert!(has(&reply, "* 1 EXPUNGE"), "{:?}", lines(&reply));
    assert_eq!(uids(&server, "INBOX"), vec![3]);
}

#[test]
fn close_purges_in_silence() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID STORE 1 +FLAGS.SILENT (\\Deleted)");
    client.collect(&tag);
    let tag = client.send("CLOSE");
    let reply = client.collect(&tag);
    assert!(!has(&reply, "EXPUNGE"), "CLOSE ne dit rien de sa purge");
    assert_eq!(uids(&server, "INBOX"), vec![2, 3], "et purge quand même");
}

#[test]
fn uidnext_never_goes_back_after_the_last_uid_is_purged() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID STORE 3 +FLAGS.SILENT (\\Deleted)");
    client.collect(&tag);
    let tag = client.send("UID EXPUNGE 3");
    client.collect(&tag);

    assert_eq!(uids(&server, "INBOX"), vec![1, 2]);
    assert_eq!(server.mailbox("INBOX").expect("INBOX").uidnext(), 4);
    let tag = client.send("STATUS INBOX (UIDNEXT UIDVALIDITY MESSAGES)");
    let reply = client.collect(&tag);
    assert!(
        has(&reply, "UIDNEXT 4"),
        "l'UID 3 serait redonné : {:?}",
        lines(&reply)
    );
    assert!(has(&reply, "MESSAGES 2"), "{:?}", lines(&reply));
}

#[test]
fn uid_move_moves_atomically_and_announces_copyuid() {
    let server = Server::start(two_boxes(Config::with_inbox().with_move())).expect("démarrage");
    let greeting = {
        let mut client = Client::connect(&server);
        client.line().expect("salut")
    };
    assert!(greeting.contains(" MOVE"), "{greeting}");

    let mut client = selected(&server);
    let tag = client.send("UID MOVE 2 \"Trash\"");
    let reply = client.collect(&tag);
    assert!(
        has(&reply, "* OK [COPYUID 2000 2 1]"),
        "{:?}",
        lines(&reply)
    );
    assert!(has(&reply, "* 2 EXPUNGE"), "{:?}", lines(&reply));
    assert_eq!(uids(&server, "INBOX"), vec![1, 3]);
    assert_eq!(uids(&server, "Trash"), vec![1]);
}

#[test]
fn uid_move_is_refused_by_a_server_that_does_not_announce_it() {
    let server = Server::start(two_boxes(Config::with_inbox())).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID MOVE 2 \"Trash\"");
    assert!(has(&client.collect(&tag), "BAD"));
    assert_eq!(uids(&server, "INBOX"), vec![1, 2, 3], "rien n'a bougé");
}

#[test]
fn uid_copy_says_copyuid_in_its_tagged_reply_only_with_uidplus() {
    let server = Server::start(two_boxes(Config::with_inbox())).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID COPY 1,3 \"Trash\"");
    let reply = client.collect(&tag);
    assert!(
        has(&reply, &format!("{tag} OK [COPYUID 2000 1,3 1,2]")),
        "{:?}",
        lines(&reply)
    );
    assert_eq!(uids(&server, "INBOX"), vec![1, 2, 3], "COPY ne retire rien");
    assert_eq!(uids(&server, "Trash"), vec![1, 2]);

    let plain =
        Server::start(two_boxes(Config::with_inbox().without_uidplus())).expect("démarrage");
    let greeting = Client::connect(&plain).line().expect("salut");
    assert!(!greeting.contains("UIDPLUS"), "{greeting}");
    let mut client = selected(&plain);
    let tag = client.send("UID COPY 1 \"Trash\"");
    let reply = client.collect(&tag);
    assert!(has(&reply, "OK"), "{:?}", lines(&reply));
    assert!(!has(&reply, "COPYUID"), "{:?}", lines(&reply));
    let tag = client.send("UID EXPUNGE 1");
    assert!(
        has(&client.collect(&tag), "BAD"),
        "UID EXPUNGE sans UIDPLUS"
    );
}

#[test]
fn a_copy_to_an_unknown_mailbox_asks_to_create_it() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID COPY 1 \"Archives\"");
    assert!(has(&client.collect(&tag), "NO [TRYCREATE]"));

    let tag = client.send("CREATE \"Archives\"");
    assert!(has(&client.collect(&tag), &format!("{tag} OK")));
    let tag = client.send("CREATE \"Archives\"");
    assert!(has(&client.collect(&tag), "NO [ALREADYEXISTS]"));

    let tag = client.send("UID COPY 1 \"Archives\"");
    assert!(has(&client.collect(&tag), "OK"));
    assert_eq!(uids(&server, "Archives"), vec![1]);
}

#[test]
fn a_cut_after_executing_applies_the_command_once_and_loses_only_the_reply() {
    let config = two_boxes(Config::with_inbox()).with_fault(Fault::CutAfterExecuting {
        command: "UID COPY".to_owned(),
    });
    let server = Server::start(config).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID COPY 2 \"Trash\"");
    let reply = client.collect(&tag);
    assert!(
        !lines(&reply).iter().any(|it| it.starts_with(&tag)),
        "la réponse étiquetée est arrivée : {:?}",
        lines(&reply)
    );
    assert_eq!(uids(&server, "Trash"), vec![1], "la copie a eu lieu");

    // À un coup : la connexion suivante est servie normalement.
    let mut again = selected(&server);
    let tag = again.send("UID COPY 3 \"Trash\"");
    assert!(has(&again.collect(&tag), "OK [COPYUID"));
    assert_eq!(uids(&server, "Trash"), vec![1, 2]);
}

#[test]
fn a_refused_command_is_logged_and_changes_nothing() {
    let config = Config::with_inbox().with_fault(Fault::RefusesCommand {
        command: "UID EXPUNGE".to_owned(),
    });
    let server = Server::start(config).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID STORE 1 +FLAGS.SILENT (\\Deleted)");
    client.collect(&tag);
    let tag = client.send("UID EXPUNGE 1");
    assert!(has(&client.collect(&tag), "NO"));
    assert_eq!(uids(&server, "INBOX"), vec![1, 2, 3]);
    assert!(server.commands().contains(&"UID EXPUNGE 1".to_owned()));
}

#[test]
fn a_read_only_mailbox_answers_read_only_to_select_refuses_writes_and_still_copies() {
    let config = Config::with_inbox().with_mailboxes(vec![
        Mailbox::new("INBOX", 1_000, vec![Message::simple(1, "facture")]).read_only(),
        Mailbox::new("Trash", 2_000, Vec::new()),
    ]);
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("SELECT INBOX");
    let reply = client.collect(&tag);
    assert!(
        has(&reply, &format!("{tag} OK [READ-ONLY]")),
        "{:?}",
        lines(&reply)
    );
    let tag = client.send("UID STORE 1 +FLAGS.SILENT (\\Deleted)");
    assert!(has(&client.collect(&tag), &format!("{tag} NO")));
    // Copier **depuis** une boîte en lecture seule reste permis : c'est ce qui rend le piège
    // possible — la copie part, la purge est refusée.
    let tag = client.send("UID COPY 1 \"Trash\"");
    assert!(has(&client.collect(&tag), &format!("{tag} OK")));
    assert_eq!(uids(&server, "Trash"), vec![1]);
    assert_eq!(uids(&server, "INBOX"), vec![1]);
}

#[test]
fn an_ok_without_executing_changes_nothing_once() {
    let config =
        two_boxes(Config::with_inbox().with_move()).with_fault(Fault::AnswersOkWithoutExecuting {
            command: "UID MOVE".to_owned(),
        });
    let server = Server::start(config).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID MOVE 2 \"Trash\"");
    assert!(has(&client.collect(&tag), &format!("{tag} OK")));
    assert_eq!(
        uids(&server, "INBOX"),
        vec![1, 2, 3],
        "le MOVE a été exécuté"
    );
    assert!(uids(&server, "Trash").is_empty());

    // À un coup.
    let tag = client.send("UID MOVE 2 \"Trash\"");
    client.collect(&tag);
    assert_eq!(uids(&server, "INBOX"), vec![1, 3]);
}

#[test]
fn a_partial_copy_copies_the_first_uid_and_says_only_it() {
    let config = two_boxes(Config::with_inbox()).with_fault(Fault::CopiesPartOfTheSet);
    let server = Server::start(config).expect("démarrage");
    let mut client = selected(&server);
    let tag = client.send("UID COPY 2:3 \"Trash\"");
    let reply = client.collect(&tag);
    assert!(
        has(&reply, &format!("{tag} OK [COPYUID 2000 2 1]")),
        "{:?}",
        lines(&reply)
    );
    assert_eq!(uids(&server, "Trash"), vec![1], "un seul message copié");

    let tag = client.send("UID COPY 2:3 \"Trash\"");
    let reply = client.collect(&tag);
    assert!(has(&reply, "[COPYUID 2000 2,3 2,3]"), "{:?}", lines(&reply));
}

#[test]
fn a_created_mailbox_takes_the_server_delimiter_and_an_old_server_says_no_without_code() {
    let mut inbox = Mailbox::new("INBOX", 1_000, Vec::new());
    inbox.delimiter = b'.';
    let config = Config::with_inbox()
        .with_mailboxes(vec![inbox])
        .with_fault(Fault::CreateExistsWithoutCode);
    let server = Server::start(config).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("CREATE \"Archives\"");
    assert!(has(&client.collect(&tag), &format!("{tag} OK")));
    assert_eq!(
        server.mailbox("Archives").expect("créée").delimiter,
        b'.',
        "une boîte créée a le séparateur du serveur"
    );

    let tag = client.send("CREATE \"Archives\"");
    let reply = client.collect(&tag);
    assert!(has(&reply, &format!("{tag} NO")), "{:?}", lines(&reply));
    assert!(!has(&reply, "ALREADYEXISTS"), "{:?}", lines(&reply));
}

#[test]
fn body_marks_seen_under_select_but_peek_and_examine_do_not() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let seen = |server: &Server, uid: u32| {
        server
            .mailbox("INBOX")
            .expect("INBOX")
            .messages
            .iter()
            .find(|it| it.uid == uid)
            .expect("message")
            .flags
            .iter()
            .any(|it| it == "\\Seen")
    };
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let tag = client.send("EXAMINE INBOX");
    client.collect(&tag);
    let tag = client.send("UID FETCH 1 (UID BODY[])");
    client.collect(&tag);
    assert!(!seen(&server, 1), "EXAMINE a marqué lu");

    let tag = client.send("SELECT INBOX");
    client.collect(&tag);
    let tag = client.send("UID FETCH 2 (UID BODY.PEEK[])");
    client.collect(&tag);
    assert!(!seen(&server, 2), "BODY.PEEK[] a marqué lu");

    let tag = client.send("UID FETCH 3 (UID BODY[])");
    client.collect(&tag);
    assert!(seen(&server, 3), "BODY[] sous SELECT doit marquer lu");
}

// ---------------------------------------------------------------------------
// Aussi strict qu'un vrai serveur. Chaque panne a son contrôle : sans elle, la
// même commande reçoit la réponse conforme.
// ---------------------------------------------------------------------------

/// Envoie une commande et rend ses morceaux.
fn ask(client: &mut Client, command: &str) -> Vec<Piece> {
    let tag = client.send(command);
    client.collect(&tag)
}

#[test]
fn a_fetch_returns_only_what_was_asked() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    assert_eq!(
        fetch_heads(&ask(&mut client, "UID FETCH 1 (UID)")),
        vec!["* 1 FETCH (UID 1)"]
    );
    assert_eq!(
        fetch_heads(&ask(&mut client, "UID FETCH 1 (UID FLAGS)")),
        vec!["* 1 FETCH (UID 1 FLAGS ())"]
    );
    let sized = fetch_heads(&ask(&mut client, "UID FETCH 1 (UID RFC822.SIZE)"));
    assert!(sized[0].contains("RFC822.SIZE"), "{sized:?}");
    assert!(!sized[0].contains("FLAGS"), "{sized:?}");
    // `CHANGEDSINCE` demande le `MODSEQ` implicitement.
    let since = fetch_heads(&ask(
        &mut client,
        "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 2)",
    ));
    assert_eq!(since, vec!["* 3 FETCH (UID 3 FLAGS () MODSEQ (3))"]);
}

#[test]
fn enable_is_refused_once_a_mailbox_is_selected() {
    let server = Server::start(Config::with_qresync()).expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    assert!(has(&ask(&mut client, "ENABLE QRESYNC"), "* ENABLED"));
    ask(&mut client, "EXAMINE INBOX");
    let late = ask(&mut client, "ENABLE QRESYNC");
    assert!(has(&late, "BAD"), "{:?}", lines(&late));
}

#[test]
fn changed_since_is_refused_without_condstore() {
    let server = Server::start(Config::without_condstore()).expect("démarrage");
    let mut client = selected(&server);
    let refused = ask(&mut client, "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 1)");
    assert!(has(&refused, "BAD"), "{:?}", lines(&refused));
    assert!(fetch_heads(&refused).is_empty());
}

#[test]
fn a_silent_store_raises_the_modseq_and_says_so_under_condstore_only() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut plain = selected(&server);
    // Sans `ENABLE`, le silence est le silence — et le `MODSEQ` monte quand même.
    let reply = ask(&mut plain, "UID STORE 1 +FLAGS.SILENT (\\Seen)");
    assert!(fetch_heads(&reply).is_empty(), "{:?}", lines(&reply));
    assert_eq!(server.mailbox("INBOX").unwrap().messages[0].modseq, 4);

    let mut client = Client::connect(&server);
    client.line();
    client.login();
    ask(&mut client, "ENABLE CONDSTORE");
    ask(&mut client, "SELECT INBOX");
    let reply = ask(&mut client, "UID STORE 2 +FLAGS.SILENT (\\Seen)");
    assert_eq!(
        fetch_heads(&reply),
        vec!["* 2 FETCH (UID 2 MODSEQ (5))"],
        "{:?}",
        lines(&reply)
    );
    // Rien n'a changé : le `MODSEQ` ne bouge pas, et rien n'est dit.
    let again = ask(&mut client, "UID STORE 2 +FLAGS.SILENT (\\Seen)");
    assert!(fetch_heads(&again).is_empty(), "{:?}", lines(&again));
    assert_eq!(server.mailbox("INBOX").unwrap().highest_modseq(), 5);
}

#[test]
fn a_body_that_marks_seen_raises_the_modseq() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    ask(&mut client, "UID FETCH 1 (UID BODY.PEEK[])");
    assert_eq!(server.mailbox("INBOX").unwrap().highest_modseq(), 3);
    let reply = ask(&mut client, "UID FETCH 1 (UID BODY[])");
    assert!(has(&reply, "FLAGS (\\Seen)"), "{:?}", lines(&reply));
    assert_eq!(server.mailbox("INBOX").unwrap().highest_modseq(), 4);
}

#[test]
fn a_command_line_too_long_is_refused_and_not_executed() {
    let server = Server::start(Config::with_inbox()).expect("démarrage");
    let mut client = selected(&server);
    let command = |length: usize| {
        let fixed = "a2 UID STORE 1 +FLAGS.SILENT (\\Seen)".len();
        let padding = ",1".repeat((length - fixed) / 2);
        format!("UID STORE 1{padding} +FLAGS.SILENT (\\Seen)")
    };
    let refused = ask(&mut client, &command(mailfake::LINE_MAX + 10));
    assert!(has(&refused, "BAD"), "{:?}", lines(&refused));
    assert!(
        server.mailbox("INBOX").unwrap().messages[0]
            .flags
            .is_empty()
    );
    // Juste en dessous, elle passe : c'est la longueur qui était refusée.
    let accepted = ask(&mut client, &command(mailfake::LINE_MAX - 10));
    assert!(has(&accepted, "OK"), "{:?}", lines(&accepted));
}

#[test]
fn a_server_may_speak_of_its_own_accord_before_answering() {
    let interjected = || {
        Config::with_inbox()
            .with_fault(Fault::Interjects {
                command: "UID FETCH".to_owned(),
                lines: vec![
                    "* 2 FETCH (FLAGS (\\Seen))".to_owned(),
                    "* 4 EXISTS".to_owned(),
                ],
            })
            .with_fault(Fault::Interjects {
                command: "IDLE".to_owned(),
                lines: vec!["* 5 EXISTS".to_owned()],
            })
    };
    let server = Server::start(interjected()).expect("démarrage");
    let mut client = selected(&server);
    let reply = lines(&ask(&mut client, "UID FETCH 1 (UID)"));
    assert_eq!(
        reply[..3],
        [
            "* 2 FETCH (FLAGS (\\Seen))",
            "* 4 EXISTS",
            "* 1 FETCH (UID 1)"
        ]
    );
    // Avant le `+`, qui vient quand même.
    client.send("IDLE");
    assert_eq!(client.line().unwrap(), "* 5 EXISTS");
    assert!(client.line().unwrap().starts_with('+'));
}

#[test]
fn a_body_may_be_omitted_in_three_ways_and_come_back() {
    for (how, expected) in [
        (Omission::Nil, Some("* 2 FETCH (UID 2 BODY[] NIL)")),
        (Omission::Empty, Some("* 2 FETCH (UID 2 BODY[] \"\")")),
        (Omission::Absent, None),
    ] {
        let server = Server::start(Config::with_inbox().with_fault(Fault::OmitsBody {
            uid: 2,
            how,
            once: true,
        }))
        .expect("démarrage");
        let mut client = selected(&server);
        let reply = ask(&mut client, "UID FETCH 1:3 (UID BODY.PEEK[])");
        assert_eq!(literals(&reply).len(), 2, "{how:?}");
        assert!(has(&reply, "OK UID FETCH"), "{how:?}");
        match expected {
            Some(line) => assert!(has(&reply, line), "{:?}", lines(&reply)),
            None => assert!(!has(&reply, "UID 2"), "{:?}", lines(&reply)),
        }
        // Une seule fois.
        let again = ask(&mut client, "UID FETCH 2 (UID BODY.PEEK[])");
        assert_eq!(literals(&again).len(), 1, "{how:?}");
    }
}

#[test]
fn one_message_may_be_refused_while_the_others_are_served() {
    let server = Server::start(Config::with_inbox().with_fault(Fault::RefusesFetchOf {
        uid: 2,
        text: "[SERVERBUG] message illisible".to_owned(),
    }))
    .expect("démarrage");
    let mut client = selected(&server);
    let reply = ask(&mut client, "UID FETCH 1:3 (UID BODY.PEEK[])");
    assert_eq!(literals(&reply).len(), 1, "le premier part avant le refus");
    assert!(has(&reply, "NO [SERVERBUG]"), "{:?}", lines(&reply));
    // Ni les autres messages, ni les demandes sans corps.
    assert_eq!(
        literals(&ask(&mut client, "UID FETCH 3 (UID BODY.PEEK[])")).len(),
        1
    );
    assert_eq!(
        fetch_heads(&ask(&mut client, "UID FETCH 1:* (UID)")).len(),
        3
    );
}

#[test]
fn a_body_may_come_as_a_quoted_string() {
    let mut config = Config::with_inbox().with_fault(Fault::QuotesBody { uid: 1 });
    config.mailboxes[0].messages[0].body = b"Subject: un \"mot\"".to_vec();
    let server = Server::start(config).expect("démarrage");
    let mut client = selected(&server);
    let reply = ask(&mut client, "UID FETCH 1 (UID BODY.PEEK[])");
    assert!(
        has(&reply, "BODY[] \"Subject: un \\\"mot\\\"\")"),
        "{:?}",
        lines(&reply)
    );
    assert!(literals(&reply).is_empty());
}

#[test]
fn a_list_name_may_be_a_literal() {
    let server = Server::start(Config::with_inbox().with_fault(Fault::ListsNamesAsLiterals))
        .expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let reply = ask(&mut client, "LIST \"\" \"*\"");
    assert_eq!(literals(&reply), vec![b"INBOX".to_vec()]);
}

#[test]
fn the_highest_modseq_may_go_back() {
    let server =
        Server::start(Config::with_inbox().with_fault(Fault::AnnouncesModseq { value: 1 }))
            .expect("démarrage");
    let mut client = Client::connect(&server);
    client.line();
    client.login();
    let reply = ask(&mut client, "SELECT INBOX");
    assert!(has(&reply, "[HIGHESTMODSEQ 1]"), "{:?}", lines(&reply));
}
