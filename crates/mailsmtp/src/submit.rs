//! Le transport réel : la connexion chiffrée branchée sur la file d'envoi.
//!
//! ## Ce module ne lit aucun secret
//!
//! Il en **reçoit** un. C'est la même règle que `mailsync` : le trousseau du système est
//! l'affaire de `mailauth`, et le brancher ici mettrait `keyring` dans l'arbre de dépendances de
//! tous les tests SMTP — y compris ceux d'un compte à mot de passe applicatif, qui n'en a pas
//! besoin.
//!
//! Conséquence à connaître : un jeton OAuth2 est **rafraîchi par l'appelant**, avant de
//! construire le [`Submitter`]. Il peut pourtant être refusé avant son échéance — révoqué, ou
//! l'horloge de la machine a reculé. L'appelant donne alors de quoi en obtenir un autre, par
//! [`Submitter::renewing`], et l'authentification est retentée **une** fois.
//! Un envoi long — une pièce jointe de 25 Mo sur une liaison
//! montante ordinaire — peut dépasser la validité du jeton, et c'est à la connexion qu'il est
//! vérifié, pas pendant le transfert. Le cas n'a donc pas de conséquence : le jeton sert à
//! l'`AUTH`, qui a lieu avant le premier octet du message.
//!
//! ## La frontière du doute est appelée ici, et à un seul endroit
//!
//! [`Transport::deliver`] doit appeler son rappel entre l'acceptation du `DATA` et le point
//! final. C'est la ligne entre [`Client::open_data`] et [`Client::finish_data`], et c'est pour
//! elle que ces deux fonctions sont séparées.
//!
//! [`Client::open_data`]: crate::Client::open_data
//! [`Client::finish_data`]: crate::Client::finish_data

use std::io::{Read, Write};

use mailcore::{Outgoing, Server};

use crate::client::{Client, Credential};
use crate::error::{Error, Result};
use crate::queue::Transport;

/// De quoi remettre un message à un serveur de soumission.
///
/// Vit le temps d'un envoi : il n'y a **pas de connexion réutilisée entre deux messages**. Deux
/// raisons, dans cet ordre :
///
/// **Le doute ne doit pas se propager.** Une connexion partagée dont le serveur ferme au milieu
/// d'un message rendrait le suivant douteux aussi ; un envoi par connexion borne le doute au
/// message qui l'a rencontré.
///
/// **Le coût est celui d'une poignée de main TLS par message**, et un utilisateur envoie
/// quelques messages par heure. C'est le sens inverse de la moisson IMAP, où une connexion sert
/// des milliers de messages et où la réutiliser est ce qui rend la synchronisation possible.
///
/// `renew` rend un jeton neuf à la place de celui qui vient d'être refusé, ou `None`.
pub struct Submitter<'a> {
    /// Le serveur de soumission du compte.
    pub server: &'a Server,
    /// Le secret, déjà rafraîchi. Voir la documentation du module.
    pub credential: Credential<'a>,
    /// De quoi remplacer un jeton refusé. Voir [`Submitter::renewing`].
    renew: Option<Renew<'a>>,
}

/// Rend un jeton neuf à la place de celui qu'on lui donne, ou `None`.
type Renew<'a> = &'a mut Exchange<'a>;

impl std::fmt::Debug for Submitter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Submitter")
            .field("server", self.server)
            .field("credential", &self.credential)
            .finish_non_exhaustive()
    }
}

impl<'a> Submitter<'a> {
    /// Un transport vers ce serveur, avec ce secret.
    #[must_use]
    pub const fn new(server: &'a Server, credential: Credential<'a>) -> Self {
        Self {
            server,
            credential,
            renew: None,
        }
    }

    /// Avec de quoi remplacer un jeton d'accès que le serveur refuse.
    ///
    /// `renew` n'est appelé qu'une fois par remise, sur un refus **définitif** d'un jeton. Jamais
    /// pour un mot de passe : insister fait bloquer le compte.
    #[must_use]
    pub fn renewing(mut self, renew: Renew<'a>) -> Self {
        self.renew = Some(renew);
        self
    }
}

/// Rend le jeton qui remplace celui que le serveur vient de refuser, s'il y en a un.
type Exchange<'a> = dyn FnMut(&str) -> Option<String> + 'a;

/// Ouvre une connexion et s'y authentifie, en remplaçant une fois un jeton refusé.
///
/// Le second essai se fait sur une connexion **neuve** : beaucoup de serveurs ferment après un
/// refus. Et il a lieu avant `MAIL FROM`, donc rien du message n'est parti.
fn authenticated<S: Read + Write>(
    connect: &mut dyn FnMut() -> Result<Client<S>>,
    username: &str,
    credential: Credential<'_>,
    renew: Option<&mut Exchange<'_>>,
) -> Result<Client<S>> {
    let mut client = connect()?;
    let refused = match client.auth(username, credential) {
        Ok(()) => return Ok(client),
        Err(refused) => refused,
    };
    drop(client);
    let (Error::AuthRefused { .. }, Credential::Bearer(token), Some(renew)) =
        (&refused, credential, renew)
    else {
        return Err(refused);
    };
    let Some(fresh) = renew(token).filter(|it| it != token) else {
        return Err(refused);
    };
    tracing::info!("jeton refusé par le serveur d'envoi : remplacé, un second essai");
    let mut client = connect()?;
    client.auth(username, Credential::Bearer(&fresh))?;
    Ok(client)
}

impl Transport for Submitter<'_> {
    /// Le dialogue complet, avec la frontière du doute au bon endroit.
    ///
    /// # Errors
    ///
    /// Ce que le serveur, le réseau ou TLS refuse. **L'étape portée par l'erreur décide de la
    /// suite** : voir [`Error::may_have_been_sent`].
    ///
    /// [`Error::may_have_been_sent`]: crate::Error::may_have_been_sent
    fn deliver(
        &mut self,
        job: &Outgoing,
        body: &mut dyn std::io::Read,
        frontier: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        let server = self.server;
        self.deliver_over(&mut || crate::tls::connect(server), job, body, frontier)
    }
}

impl Submitter<'_> {
    /// La remise, sur la connexion que `connect` ouvre.
    ///
    /// Séparée de [`Transport::deliver`] pour une seule chose : `tls::connect` refuse le clair, et
    /// un serveur de test n'a pas de certificat que le système accepte. Tout le reste est le code de
    /// production.
    fn deliver_over<S: Read + Write>(
        &mut self,
        connect: &mut dyn FnMut() -> Result<Client<S>>,
        job: &Outgoing,
        body: &mut dyn Read,
        frontier: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        let server = self.server;
        let mut client = authenticated(
            connect,
            &server.username,
            self.credential,
            // Réemprunté, pas pris : le transport peut servir une autre remise.
            match &mut self.renew {
                Some(renew) => Some(&mut **renew),
                None => None,
            },
        )?;

        converse(&mut client, job, body, frontier)?;
        tracing::info!(
            job = job.id.0,
            host = %server.host,
            recipients = job.recipients.len(),
            "message remis au serveur de soumission"
        );
        Ok(())
    }
}

/// L'enveloppe, la frontière, le corps : tout ce qui suit l'authentification.
///
/// **L'ordre de cette fonction est le critère 2.** Elle est générique sur le flux pour que les tests
/// — `exactly_once`, `refus`, `lignes` — l'exercent en clair sur le bouclage, au lieu d'en réécrire
/// chacun une copie : la frontière déplacée après le corps les laissait tous verts.
///
/// # Errors
///
/// Ce que le serveur ou le réseau refuse, avec l'étape. Voir [`Transport::deliver`].
pub fn converse<S: Read + Write>(
    client: &mut Client<S>,
    job: &Outgoing,
    body: &mut dyn Read,
    frontier: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    // La taille est annoncée : un serveur qui connaît la limite refuse **avant** le
    // transfert. Sans elle, 25 Mo montent pour se faire refuser à la fin.
    //
    // Elle vient de la ligne de file et **non du corps** : depuis que le corps est un flux,
    // sa longueur n'est connue qu'après l'avoir lu — donc trop tard. Voir la migration v7.
    // Zéro veut dire « inconnue » pour une ligne écrite avant cette migration, et
    // `mail_from` ne l'annonce alors pas.
    let size = Some(job.size).filter(|it| *it > 0);
    client.mail_from(&job.sender, size)?;

    if job.recipients.is_empty() {
        // Le protocole refuse un `DATA` sans destinataire, mais avec un message qui ne dit
        // rien. Le dire ici, avant, et sans étape : rien n'est parti.
        return Err(Error::Unsendable {
            reason: "aucun destinataire dans l'enveloppe".to_owned(),
        });
    }
    for recipient in &job.recipients {
        client.rcpt_to(recipient)?;
    }

    client.open_data()?;

    // **La frontière.** Après cette ligne, le serveur peut avoir le message ; avant, il a
    // une transaction vide qu'il abandonnera à son propre délai.
    //
    // Une erreur ici renonce **sans** écrire le point final, et c'est le contrat de
    // `Transport::deliver` : sans la frontière sur le disque, envoyer serait indéfendable.
    // La connexion est fermée par le destructeur ; le serveur voit une coupure et abandonne.
    frontier()?;

    client.finish_data_from(body)?;
    client.quit();
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{Submitter, authenticated};
    use crate::client::{Client, Credential};
    use crate::error::Error;
    use mailcore::{AuthKind, Security, Server};

    fn server() -> Server {
        Server {
            host: "smtp.exemple.fr".to_owned(),
            port: 465,
            username: "marie@exemple.fr".to_owned(),
            auth: AuthKind::Password,
            security: Security::Tls,
        }
    }

    #[test]
    fn the_debug_output_never_carries_the_secret() {
        // `Submitter` porte un secret, et il dérive `Debug`. Un `tracing::debug!(?submitter)`
        // ailleurs dans le programme le mettrait dans un journal — `docs/PRIVACY.md` §8. Ce
        // test est ce qui empêche `Credential` de devenir affichable en clair sans qu'on le
        // remarque.
        let server = server();
        let it = Submitter::new(&server, Credential::Password("mot-de-passe-tres-secret"));
        let shown = format!("{it:?}");
        assert!(
            !shown.contains("mot-de-passe-tres-secret"),
            "le secret apparaît dans le Debug : {shown}"
        );
    }

    /// Une connexion dont les réponses sont écrites d'avance, et qui note ce qu'on lui dit.
    struct Wire(
        std::io::Cursor<Vec<u8>>,
        std::rc::Rc<std::cell::RefCell<Vec<u8>>>,
    );

    impl std::io::Read for Wire {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl std::io::Write for Wire {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.1.borrow_mut().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// S'authentifie contre un serveur dont chaque connexion répond à l'`AUTH` par la réponse de
    /// même rang. Rend l'issue, le nombre de connexions et le nombre de renouvellements.
    fn attempt(
        replies: &[&str],
        credential: Credential<'_>,
        fresh: Option<&str>,
    ) -> (crate::Result<()>, usize, usize) {
        let said = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut connections = 0;
        let mut renewed = 0;
        let outcome = authenticated(
            &mut || {
                let script = format!(
                    "250-x\r\n250 AUTH PLAIN XOAUTH2\r\n{}\r\n",
                    replies[connections]
                );
                connections += 1;
                let mut client = Client::over(Wire(
                    std::io::Cursor::new(script.into_bytes()),
                    std::rc::Rc::clone(&said),
                ));
                client.ehlo("exemple.fr")?;
                Ok(client)
            },
            "marie",
            credential,
            Some(&mut |_: &str| {
                renewed += 1;
                fresh.map(str::to_owned)
            }),
        );
        assert!(!String::from_utf8_lossy(&said.borrow()).contains("MAIL"));
        (outcome.map(|_| ()), connections, renewed)
    }

    #[test]
    fn a_refused_token_is_replaced_once_and_only_once() {
        let no = "535 5.7.8 refusé";
        let token = Credential::Bearer("ancien");

        let (outcome, connections, renewed) = attempt(&[no, "235 ok"], token, Some("neuf"));
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!((connections, renewed), (2, 1));

        // Le neuf refusé aussi : c'est le compte, et insister le ferait bloquer.
        let (outcome, connections, renewed) = attempt(&[no, no], token, Some("neuf"));
        assert!(matches!(outcome, Err(Error::AuthRefused { .. })));
        assert_eq!((connections, renewed), (2, 1));

        // Le même jeton rendu, ou aucun : rien de neuf à présenter.
        for fresh in [Some("ancien"), None] {
            let (outcome, connections, _) = attempt(&[no], token, fresh);
            assert!(matches!(outcome, Err(Error::AuthRefused { .. })));
            assert_eq!(connections, 1);
        }
    }

    #[test]
    fn a_password_or_a_passing_trouble_never_asks_for_a_new_token() {
        let (outcome, connections, renewed) =
            attempt(&["535 non"], Credential::Password("mdp"), Some("neuf"));
        assert!(matches!(outcome, Err(Error::AuthRefused { .. })));
        assert_eq!((connections, renewed), (1, 0));

        let (outcome, connections, renewed) =
            attempt(&["454 plus tard"], Credential::Bearer("bon"), Some("neuf"));
        assert!(matches!(outcome, Err(Error::Transient { .. })));
        assert_eq!((connections, renewed), (1, 0));
    }

    /// Les commandes reçues, puis les corps acceptés.
    type Served = (Vec<String>, Vec<String>);

    /// Un serveur SMTP sur le bouclage, qui sert `connections` connexions et n'accepte que le jeton
    /// `bon`. Rend les commandes reçues et les corps acceptés.
    fn smtp(connections: usize) -> (u16, std::thread::JoinHandle<Served>) {
        use base64::Engine as _;
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let good = base64::engine::general_purpose::STANDARD
            .encode("user=marie@exemple.fr\x01auth=Bearer bon\x01\x01");
        let handle = std::thread::spawn(move || {
            let (mut commands, mut bodies) = (Vec::new(), Vec::new());
            for _ in 0..connections {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(120)))
                    .unwrap();
                let mut out = stream.try_clone().unwrap();
                let mut lines = std::io::BufReader::new(stream).lines();
                out.write_all(b"220 pret\r\n").unwrap();
                while let Some(Ok(line)) = lines.next() {
                    let reply = match line.split(' ').next().unwrap() {
                        "EHLO" => "250-x\r\n250 AUTH XOAUTH2",
                        "AUTH" if line.ends_with(&good) => "235 ok",
                        "AUTH" => "535 5.7.8 jeton perime",
                        "DATA" => {
                            out.write_all(b"354 vas-y\r\n").unwrap();
                            let body: Vec<String> = lines
                                .by_ref()
                                .map_while(std::result::Result::ok)
                                .take_while(|it| it != ".")
                                .collect();
                            bodies.push(body.join("\n"));
                            "250 pris"
                        }
                        _ => "250 ok",
                    };
                    commands.push(line.split(' ').next().unwrap().to_owned());
                    let _ = out.write_all(format!("{reply}\r\n").as_bytes());
                }
            }
            (commands, bodies)
        });
        (port, handle)
    }

    /// [`Submitter`], en clair sur le bouclage.
    struct Plain<'a>(Submitter<'a>, u16);

    impl crate::queue::Transport for Plain<'_> {
        fn deliver(
            &mut self,
            job: &mailcore::Outgoing,
            body: &mut dyn std::io::Read,
            frontier: &mut dyn FnMut() -> crate::Result<()>,
        ) -> crate::Result<()> {
            let port = self.1;
            self.0.deliver_over(
                &mut || {
                    let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                    let mut client = Client::greet(stream)?;
                    client.ehlo("exemple.fr")?;
                    Ok(client)
                },
                job,
                body,
                frontier,
            )
        }
    }

    #[test]
    fn the_production_path_delivers_once_after_replacing_a_refused_token() {
        // Le chemin de production, du store au serveur, moins la seule poignée de main TLS. Aucun
        // test ne remettait un message par `Submitter`.
        let dir = tempfile::tempdir().unwrap();
        let store =
            mailcore::Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let writer = store.writer().unwrap();
        let account = writer
            .upsert_account(mailcore::AccountKind::Imap.as_str(), "compte")
            .unwrap();
        writer.commit().unwrap();
        let raw = b"Subject: essai\r\n\r\ncorps\r\n";
        let blob = store.blobs().put(raw).unwrap().hash;
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned(), "luc@ailleurs.fr".to_owned()],
                raw.len() as u64,
                1_000,
                None,
            )
            .unwrap();
        let job = store.outgoing(id).unwrap().unwrap();

        let (port, handle) = smtp(2);
        let server = Server {
            auth: AuthKind::OAuth2,
            ..server()
        };
        let mut renew = |refused: &str| {
            assert_eq!(refused, "perime");
            Some("bon".to_owned())
        };
        let submitter = Submitter::new(&server, Credential::Bearer("perime")).renewing(&mut renew);
        let outcome =
            crate::queue::deliver_one(&store, &mut Plain(submitter, port), &job, 2_000).unwrap();

        assert_eq!(outcome, crate::Outcome::Sent);
        let (commands, bodies) = handle.join().unwrap();
        assert_eq!(
            commands,
            [
                "EHLO", "AUTH", "EHLO", "AUTH", "MAIL", "RCPT", "RCPT", "DATA", "QUIT"
            ]
        );
        assert_eq!(bodies, ["Subject: essai\n\ncorps"]);
        let line = store.outgoing(id).unwrap().unwrap();
        assert_eq!((line.state, line.attempts), (mailcore::SendState::Sent, 1));
    }
}
