//! Un serveur IMAP de test **qui sait répondre faux**.
//!
//! ## Pourquoi ça existe, alors qu'un Dovecot en conteneur tient debout
//!
//! Un Dovecot répond correctement. C'est utile pour l'interopérabilité, et ça ne suffit pas :
//! la règle du `CLAUDE.md` sur le parsing d'entrée hostile demande des tests **sur des cas
//! malformés**, et un serveur correct ne sait pas répondre de travers.
//!
//! Les pannes qu'on trouve chez un fournisseur — un littéral tronqué, un `UIDVALIDITY` qui
//! change entre deux `SELECT`, une capacité annoncée puis refusée — arrivent une fois, sans
//! reproduction possible, et se débuguent sur des captures. Ici, elles deviennent des
//! [`Fault`], donc des tests.
//!
//! ## Pourquoi rien n'est réutilisé
//!
//! Le crate n'a aucune dépendance IMAP, et c'est le point : **une bibliothèque IMAP refuserait
//! d'émettre ce qu'on veut émettre.** Un littéral dont la longueur annoncée ne correspond pas
//! aux octets qui suivent est exactement ce qu'une bibliothèque correcte empêche d'écrire.
//! Tout le protocole sortant est donc écrit à la main, sur `std::net`.
//!
//! Pas d'async non plus : un fil par connexion, et le harnais de test de Rust n'a alors rien à
//! monter. Un serveur de test qui demande un exécuteur pour démarrer est un serveur de test
//! qu'on n'utilise pas.
//!
//! ## Ce qu'il parle
//!
//! Le sous-ensemble d'IMAP4rev1 qu'une synchronisation demande, plus `CONDSTORE`, `QRESYNC`,
//! `LIST-STATUS` (RFC 5819) et `IDLE` (RFC 2177) : `CAPABILITY`, `LOGIN`, `AUTHENTICATE`,
//! `LIST`, `LSUB`, `SELECT`, `EXAMINE`, `STATUS`, `UID FETCH`, `ENABLE`, `IDLE`, `NOOP`,
//! `LOGOUT`. Et les écritures que le client émet : `UID STORE` pour `\Seen`, `APPEND` pour la
//! copie dans « Envoyés » (littéral synchronisant), et depuis le
//! déplacement côté serveur (`docs/design-deplacement.md`) `UID MOVE` (RFC 6851), `UID COPY`,
//! `UID EXPUNGE` (RFC 4315) et `CREATE`. Et deux recherches :
//! `UID SEARCH HEADER`, par laquelle la poussée retrouve une copie par son `Message-ID`, et
//! `UID SEARCH UID`, qui confirme qu'une copie n'est plus là.
//!
//! **`EXPUNGE` et `CLOSE` sont servis, et purgent vraiment** — alors que le client ne doit
//! jamais les émettre. C'est la seule façon qu'un test « le message qu'un autre client a marqué
//! supprimé survit » puisse tomber : un serveur qui les ignorerait le rendrait vert quoi que
//! fasse le client. Chaque commande reçue est au journal ([`Server::commands`]), pour vérifier
//! aussi ce qui **n'a pas** été envoyé.
//!
//! ## Aussi strict qu'un vrai serveur
//!
//! Une indulgence ici est un défaut qu'on ne verra qu'en production. Un `FETCH` ne rend donc que
//! ce qui a été demandé ; `ENABLE` est refusé boîte ouverte (RFC 5161 §3.1) ; `CHANGEDSINCE` est
//! refusé sans `CONDSTORE` ; un changement de drapeau monte le `MODSEQ`, et un `UID STORE` le dit
//! même en `.SILENT` (RFC 7162 §3.1.3) ; une ligne de commande au-delà de [`LINE_MAX`] est refusée.
//!
//! **Pas de TLS.** Il écoute sur le bouclage, dans un test, et monter une autorité de
//! certification jetable n'éprouverait que `rustls`. Le mode de chiffrement se vérifie sur un
//! vrai serveur, à l'étape 3.
//!
//! ## Comment on s'en sert
//!
//! ```no_run
//! let server = mailfake::Server::start(mailfake::Config::with_inbox()).unwrap();
//! let address = server.address();
//! // …monter un client sur `address`, puis laisser tomber `server` pour l'arrêter.
//! ```

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub mod sentinel;
mod session;
pub mod stranger;
mod wire;

pub use session::CONTINUATION;

/// La plus longue ligne de commande acceptée, en octets, sans le `CRLF`.
///
/// La RFC 2683 §3.2.1.5 demande à un serveur d'en accepter 8 000 ; ne pas aller au-delà est ce qui
/// montre un client qui compte sur mieux.
pub const LINE_MAX: usize = 8_000;

/// Un message servi par le serveur.
#[derive(Debug, Clone)]
pub struct Message {
    /// L'UID, tel que le serveur l'annonce. Non nul, croissant dans un dossier.
    pub uid: u32,
    /// Les drapeaux, en toutes lettres : `\Seen`, `\Flagged`…
    pub flags: Vec<String>,
    /// Le `MODSEQ` de cette copie.
    pub modseq: u64,
    /// Les octets RFC 5322 bruts.
    ///
    /// **Pas de normalisation à l'écriture.** Un test doit pouvoir servir un message dont les
    /// fins de ligne sont fausses ou dont un en-tête est illisible ; c'est le client qui doit
    /// s'en sortir, pas le serveur qui doit l'en protéger.
    pub body: Vec<u8>,
}

impl Message {
    /// Un message minimal mais valide, pour les cas où le contenu n'est pas le sujet du test.
    #[must_use]
    pub fn simple(uid: u32, subject: &str) -> Self {
        let body = format!(
            "From: Marie <marie@exemple.fr>\r\n\
             To: Jean <jean@exemple.fr>\r\n\
             Subject: {subject}\r\n\
             Date: Tue, 1 Sep 2026 10:00:00 +0200\r\n\
             Message-ID: <{uid}@exemple.fr>\r\n\
             \r\n\
             Bonjour.\r\n"
        );
        Self {
            uid,
            flags: Vec::new(),
            modseq: u64::from(uid),
            body: body.into_bytes(),
        }
    }
}

/// Une boîte, telle que le serveur la présente.
#[derive(Debug, Clone)]
pub struct Mailbox {
    /// Le nom **en octets**, tel qu'il partira sur le fil.
    ///
    /// Des octets et non une `String` : un test doit pouvoir servir un nom qui n'est pas de
    /// l'UTF-7 modifié valide, ce qu'une chaîne Rust ne permettrait pas d'exprimer.
    pub name: Vec<u8>,
    /// Le séparateur de hiérarchie annoncé dans `LIST`.
    pub delimiter: u8,
    /// `UIDVALIDITY`.
    pub uidvalidity: u32,
    /// Les messages, dans l'ordre des numéros de séquence.
    pub messages: Vec<Message>,
    /// Faux pour une boîte que `LSUB` ne rendra pas.
    pub subscribed: bool,
    /// Ce qui a été purgé, et à quel `MODSEQ`.
    ///
    /// ## Pourquoi une purge se mémorise au lieu de simplement retirer le message
    ///
    /// C'est toute la difficulté que `QRESYNC` résout. Un message retiré de `messages` a
    /// disparu **sans laisser de trace** : un client qui revient ne peut le découvrir qu'en
    /// redemandant la liste complète des UID. Un serveur qui sert `QRESYNC` garde au contraire
    /// l'historique de ses purges, avec le `MODSEQ` auquel chacune a eu lieu, pour pouvoir
    /// répondre « voici ce qui est parti depuis ce point ».
    ///
    /// Un test de reprise doit donc pouvoir exprimer les deux : le message n'est plus dans
    /// `messages`, **et** son départ est daté ici.
    pub expunged: Vec<(u32, u64)>,
    /// Les attributs annoncés dans `LIST`, en toutes lettres.
    ///
    /// ## Pourquoi ils sont configurables
    ///
    /// Les attributs `SPECIAL-USE` de la RFC 6154 — `\Sent`, `\Trash`, `\All` — sont ce qu'un
    /// client doit croire **avant** le nom : un utilisateur qui a renommé sa corbeille
    /// `Poubelle` a un dossier qu'aucune heuristique de nom ne reconnaît.
    ///
    /// Un serveur de test qui n'annoncerait jamais d'attribut ne permettrait donc de tester
    /// que le repli, jamais le chemin principal.
    pub attributes: Vec<String>,
    /// Le plancher de `UIDNEXT` : aucun UID déjà donné ne sera redonné.
    ///
    /// ## Pourquoi un plancher, depuis le déplacement côté serveur
    ///
    /// `UIDNEXT` se calculait sur les messages présents. Purger le dernier le faisait **reculer**,
    /// et la copie suivante reprenait un UID déjà donné — ce qu'aucun serveur ne fait (RFC 3501
    /// §2.3.1.1 : les UID sont strictement croissants dans une boîte). Un test de reprise après
    /// coupure, qui cherche une copie « au-delà de l'`UIDNEXT` d'avant », passerait alors à côté.
    pub next_uid: u32,
    /// Vrai pour une boîte que ce compte ne peut ouvrir qu'en lecture : un `SELECT` y répond
    /// `OK [READ-ONLY]` (RFC 3501 §6.3.1), et toute écriture y est refusée — mais un `COPY`
    /// **depuis** elle reste permis.
    ///
    /// ## Pourquoi c'est configurable
    ///
    /// Une boîte partagée, ou dont l'administrateur a retiré le droit de supprimer. Le serveur
    /// le dit **avant** toute écriture, dans la réponse au `SELECT`. Un client qui ne lit pas ce
    /// code copie, puis découvre à la purge qu'il ne peut pas retirer le message de la source :
    /// un doublon que rien ne termine. Sans cette boîte, le cas n'existerait qu'en production.
    pub read_only: bool,
}

impl Mailbox {
    /// Une boîte nommée, avec les messages donnés.
    #[must_use]
    pub fn new(name: &str, uidvalidity: u32, messages: Vec<Message>) -> Self {
        Self {
            name: name.as_bytes().to_vec(),
            delimiter: b'/',
            uidvalidity,
            messages,
            subscribed: true,
            expunged: Vec::new(),
            attributes: vec!["\\HasNoChildren".to_owned()],
            next_uid: 1,
            read_only: false,
        }
    }

    /// La même, ouvrable en lecture seulement — voir [`Mailbox::read_only`].
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Ajoute un attribut `LIST`, typiquement un `SPECIAL-USE`.
    #[must_use]
    pub fn with_attribute(mut self, attribute: &str) -> Self {
        self.attributes.push(attribute.to_owned());
        self
    }

    /// `UIDNEXT` : un de plus que le plus grand UID **jamais donné**, au minimum 1.
    ///
    /// Le plus grand des deux : celui des messages présents, et le plancher [`Mailbox::next_uid`]
    /// que les purges et les copies font monter.
    #[must_use]
    pub fn uidnext(&self) -> u32 {
        self.messages
            .iter()
            .map(|it| it.uid)
            .max()
            .map_or(1, |it| it.saturating_add(1))
            .max(self.next_uid)
    }

    /// `HIGHESTMODSEQ` : le plus grand `MODSEQ`, ou 1 pour une boîte vide.
    ///
    /// **Les purges comptent.** Une suppression fait avancer le `MODSEQ` d'une boîte : c'est
    /// même la seule chose qui permet à un client de savoir qu'il doit redemander. Un serveur
    /// de test qui n'en tiendrait pas compte laisserait le client conclure « rien n'a changé »
    /// et ne jamais découvrir la purge — et le test de purge passerait en ne testant rien.
    #[must_use]
    pub fn highest_modseq(&self) -> u64 {
        let live = self.messages.iter().map(|it| it.modseq).max();
        let gone = self.expunged.iter().map(|&(_, modseq)| modseq).max();
        live.into_iter().chain(gone).max().unwrap_or(1)
    }

    /// Purge un message : il quitte la boîte, et son départ est daté.
    ///
    /// Le `MODSEQ` de la purge est pris au-dessus de tout ce que la boîte a déjà, pour que le
    /// `HIGHESTMODSEQ` avance — sans quoi le client n'aurait aucune raison de revenir.
    #[must_use]
    pub fn expunge(mut self, uid: u32) -> Self {
        self.purge(|it| it.uid == uid);
        self
    }

    /// Purge les messages que `pick` désigne, et rend leurs numéros de séquence **tels qu'ils
    /// sont annoncés**, un par un : chaque `* n EXPUNGE` renumérote ceux qui suivent.
    ///
    /// Le plancher de `UIDNEXT` monte au-dessus de tout UID purgé, et chaque départ est daté par un
    /// `MODSEQ` neuf — voir [`Mailbox::expunged`].
    pub(crate) fn purge(&mut self, mut pick: impl FnMut(&Message) -> bool) -> Vec<usize> {
        let mut announced = Vec::new();
        let mut index = 0;
        while index < self.messages.len() {
            if pick(&self.messages[index]) {
                let uid = self.messages[index].uid;
                self.next_uid = self.uidnext().max(uid.saturating_add(1));
                let modseq = self.highest_modseq().saturating_add(1);
                self.messages.remove(index);
                self.expunged.push((uid, modseq));
                announced.push(index + 1);
            } else {
                index += 1;
            }
        }
        announced
    }

    /// Pose ou retire des drapeaux sur un message, et rend son `MODSEQ` neuf si quelque chose a
    /// changé. Un drapeau déjà là n'est ni doublé, ni un changement.
    pub(crate) fn change_flags(&mut self, uid: u32, flags: &[String], add: bool) -> Option<u64> {
        let modseq = self.highest_modseq().saturating_add(1);
        let message = self.messages.iter_mut().find(|it| it.uid == uid)?;
        let mut changed = false;
        for flag in flags {
            let present = message.flags.iter().any(|it| it.eq_ignore_ascii_case(flag));
            if add && !present {
                message.flags.push(flag.clone());
            } else if !add && present {
                message.flags.retain(|it| !it.eq_ignore_ascii_case(flag));
            }
            changed |= add != present;
        }
        if changed {
            message.modseq = modseq;
        }
        changed.then_some(modseq)
    }

    /// Ajoute une copie d'un message, sous un UID neuf, et rend cet UID.
    pub(crate) fn append_copy(&mut self, message: &Message) -> u32 {
        let uid = self.uidnext();
        let modseq = self.highest_modseq().saturating_add(1);
        self.messages.push(Message {
            uid,
            flags: message.flags.clone(),
            modseq,
            body: message.body.clone(),
        });
        self.next_uid = uid.saturating_add(1);
        uid
    }
}

/// Une façon de mal répondre.
///
/// Chaque variante est une panne observée chez un vrai fournisseur, ou une malveillance qu'un
/// serveur compromis pourrait tenter. Aucune n'est théorique.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// Annonce `{n}` puis n'envoie que `sent` octets, et raccroche.
    ///
    /// La panne la plus vicieuse du lot : un client qui lit « jusqu'à la parenthèse » au lieu
    /// de compter les octets se retrouve à attendre pour toujours, ou à prendre la réponse
    /// suivante pour la fin du message.
    TruncatedLiteral {
        /// L'UID dont le corps sera tronqué.
        uid: u32,
        /// Combien d'octets partiront réellement.
        sent: usize,
    },

    /// Annonce une longueur de littéral fausse, puis envoie le corps entier.
    ///
    /// `delta` est ajouté à la longueur réelle : positif, le client attend des octets qui ne
    /// viendront pas ; négatif, il prend la fin du corps pour de la syntaxe IMAP.
    LiteralLengthMismatch {
        /// L'UID visé.
        uid: u32,
        /// L'écart annoncé.
        delta: i64,
    },

    /// Change `UIDVALIDITY` à chaque `SELECT`.
    ///
    /// Ce qu'un serveur fait après une restauration de sauvegarde. Tous les UID connus
    /// deviennent faux d'un coup, et un client qui ne le remarque pas retélécharge — ou
    /// pire, croit avoir déjà tout.
    UidvalidityChangesOnSelect,

    /// Ne dit pas l'`UIDVALIDITY` au `SELECT`.
    ///
    /// La RFC 3501 l'exige, et un serveur qui l'omet ne promet donc aucun UID stable : rien ne doit
    /// y être écrit en désignant un message par son numéro.
    OmitsUidvalidity,

    /// Annonce `CONDSTORE` dans `CAPABILITY`, puis refuse `ENABLE` et `CHANGEDSINCE`.
    ///
    /// **C'est le test du chemin de repli.** Un repli qu'on n'exécute jamais n'existe pas, et
    /// celui-là ne s'exécutera que le jour d'une panne — donc jamais en développement, si on
    /// ne le provoque pas.
    AdvertisesCondstoreThenRefuses,

    /// Ferme la connexion après avoir écrit `after` octets, sans rien terminer.
    ///
    /// Le câble débranché au milieu d'une moisson. Le store doit rester cohérent, et la
    /// reprise doit repartir de ce qui est validé.
    ClosesAfter {
        /// Nombre d'octets écrits avant la coupure.
        after: usize,
    },

    /// Refuse l'authentification, avec un `NO` sec.
    RefusesLogin,

    /// Rend un `FETCH` dont le numéro de séquence ne correspond à rien.
    ///
    /// Un client qui indexe par numéro de séquence plutôt que par UID écrira le message au
    /// mauvais endroit. C'est la raison pour laquelle la synchronisation ne doit jamais
    /// s'appuyer sur un numéro de séquence.
    ImpossibleSequenceNumber,

    /// Rend deux fois le même UID dans une même réponse `FETCH`.
    ///
    /// Vu chez des serveurs sous charge. Le client doit être idempotent, pas surpris.
    DuplicateUid {
        /// L'UID qui sortira deux fois.
        uid: u32,
    },

    /// Annonce `LIST-STATUS` dans `CAPABILITY`, puis refuse le `RETURN (STATUS …)`.
    ///
    /// La même panne que [`Fault::AdvertisesCondstoreThenRefuses`], sur l'extension dont
    /// dépend le raccourci du critère 3. Elle vérifie ce qui compte : un refus ne doit pas
    /// faire échouer la synchronisation, il doit la faire retomber sur l'`EXAMINE` par
    /// dossier, avec le même résultat.
    AdvertisesListStatusThenRefuses,

    /// Annonce `IDLE` dans `CAPABILITY`, puis refuse la commande.
    ///
    /// La même famille que [`Fault::AdvertisesCondstoreThenRefuses`]. Un `IDLE` refusé doit
    /// faire retomber le veilleur sur la synchronisation périodique, pas éteindre le compte :
    /// `IDLE` est du confort, la sync périodique est le mécanisme.
    AdvertisesIdleThenRefuses,

    /// Accepte l'`IDLE`, envoie la demande de continuation, puis **ne dit plus rien**.
    ///
    /// Le cas normal d'une boîte tranquille, et celui qui doit rester arrêtable : sans
    /// tranches d'attente, un démon posé là attendrait le prochain message pour s'éteindre.
    IdleStaysSilent,

    /// Refuse la commande par un `NO`, sans rien exécuter, à chaque fois.
    ///
    /// `command` est le nom de la commande en majuscules, sous-commande comprise pour `UID`, sous
    /// la forme de [`Fault::CutAfterExecuting`]. Deux emplois :
    ///
    /// - `"APPEND"` : un quota plein, un dossier où l'on ne peut pas déposer. Le refus arrive **à
    ///   la place** du `+` : le client n'a pas à envoyer le message pour l'apprendre ;
    /// - les commandes du déplacement : une boîte où l'on peut lire et copier mais pas supprimer,
    ///   ce qui rend observable un refus **après** une écriture — la copie existe, la purge est
    ///   refusée.
    RefusesCommand {
        /// La commande visée.
        command: String,
    },

    /// Refuse par un `NO` le `SELECT` et l'`EXAMINE` d'une boîte, à chaque fois — une boîte dont
    /// les droits ont changé. Les autres s'ouvrent normalement.
    RefusesMailbox {
        /// Le nom de la boîte, tel que le client l'envoie.
        name: String,
    },

    /// Répond au `RETURN (STATUS …)`, mais pour une boîte sur deux.
    ///
    /// **La RFC 5819 §2 l'autorise explicitement** : le serveur peut omettre le `STATUS`
    /// d'une boîte qu'il n'a pas pu ouvrir. Un client qui prendrait « pas de `STATUS` » pour
    /// « rien à faire » cesserait de moissonner ces boîtes-là, en silence, et personne ne le
    /// verrait avant d'avoir perdu du courrier.
    PartialListStatus,

    /// Exécute la commande, puis coupe la connexion **avant la réponse étiquetée**. Une fois.
    ///
    /// La panne d'une écriture faite chez le serveur dont le client n'a jamais su qu'elle l'était :
    /// un `UID COPY` exécuté, réponse perdue. [`Fault::ClosesAfter`] est un budget d'octets et ne
    /// sait pas viser ce moment-là. Les réponses non étiquetées partent — un `UID MOVE` annonce
    /// ses purges avant de conclure —, l'étiquetée non.
    ///
    /// `command` est le nom de la commande en majuscules, sous-commande comprise pour `UID` :
    /// `"UID COPY"`, `"UID MOVE"`, `"UID STORE"`, `"UID EXPUNGE"`. **À un coup** : la connexion
    /// suivante sert normalement, c'est ce qui permet d'écrire la reprise.
    CutAfterExecuting {
        /// La commande visée.
        command: String,
    },

    /// Exécute la commande, puis conclut par un `NO` au lieu d'un `OK`. Une fois.
    ///
    /// L'échec partiel que la RFC 6851 §3.3 permet à `MOVE` : chaque message est déplacé **ou**
    /// intact, même sous un `NO`. Le cas extrême est celui-ci — tout a bougé, et le serveur dit
    /// non. Un client qui lirait ce `NO` comme « rien n'a bougé » rendrait le message à une
    /// liste source qui ne l'a plus.
    RefusesAfterExecuting {
        /// La commande visée, sous la forme de [`Fault::CutAfterExecuting`].
        command: String,
    },

    /// Conclut par un `OK` **sans rien exécuter**. Une fois.
    ///
    /// Un serveur qui ment sur une écriture : un `UID MOVE` qui ne déplace rien, un
    /// `UID EXPUNGE` qui ne purge rien — faute du droit de supprimer, ou parce qu'un autre client
    /// a retiré `\Deleted` entre la marque et la purge. Un client qui croirait le `OK` sur parole
    /// oublierait une copie que le serveur a encore, et aucune moisson ne la lui rendrait.
    AnswersOkWithoutExecuting {
        /// La commande visée, sous la forme de [`Fault::CutAfterExecuting`].
        command: String,
    },

    /// `UID COPY` ne copie que **le premier** UID de l'ensemble, et conclut `OK` avec un
    /// `COPYUID` qui ne cite que lui. Une fois.
    ///
    /// La RFC 3501 §6.4.7 veut un `COPY` atomique ; `COPYUID` (RFC 4315) dit exactement ce qui a
    /// été copié. Un client qui purgerait tout l'ensemble sur la foi du `OK` perdrait les messages
    /// que le `COPYUID` ne cite pas.
    CopiesPartOfTheSet,

    /// `CREATE` d'une boîte qui existe répond un `NO` **sans** `[ALREADYEXISTS]`, à chaque fois.
    ///
    /// La RFC 5530 est récente pour un vieux serveur : un client qui ne reconnaît « existe déjà »
    /// qu'à ce code refuse un dossier que le serveur a bel et bien.
    CreateExistsWithoutCode,

    /// `UID COPY` et `UID MOVE` copient, et concluent `OK` **sans `COPYUID`**, à chaque fois — même
    /// sous `UIDPLUS`.
    ///
    /// La RFC 4315 le permet : une boîte dont les UID ne sont pas persistants répond
    /// `[UIDNOTSTICKY]` et ne dit rien de la copie. Le client ne sait alors pas **où** est sa
    /// copie, ni même s'il y en a une : il doit la chercher avant de purger, et ne jamais la
    /// refaire sur la foi d'une recherche qui n'a rien trouvé.
    CopiesWithoutCopyUid,

    /// Annonce un `RFC822.SIZE` faux de `delta` octets pour **tous** les messages, à chaque fois.
    /// Le corps, lui, est rendu tel quel.
    ///
    /// Un serveur qui compte ses fins de ligne autrement qu'il ne les rend, ou qui garde une
    /// taille d'avant une conversion. Un client qui filtre par taille avant de comparer des
    /// contenus ne trouve alors jamais la copie qu'il cherche — et la relecture du 2026-12-04 a
    /// montré qu'il la refaisait, un doublon de plus à chaque passage.
    MisreportsSize {
        /// L'écart ajouté à la taille réelle.
        delta: i64,
    },

    /// Dit ces lignes non étiquetées **avant** de répondre à la commande, à chaque fois.
    ///
    /// La RFC 3501 §7 permet au serveur de parler de lui-même à tout moment : un `FETCH` de
    /// drapeaux ou un `EXISTS` parce qu'une autre session vient d'agir. Sur `"IDLE"`, les lignes
    /// partent avant le `+`.
    Interjects {
        /// La commande visée, sous la forme de [`Fault::CutAfterExecuting`].
        command: String,
        /// Les lignes, telles qu'elles partiront.
        lines: Vec<String>,
    },

    /// Ne rend pas le corps d'un message demandé, et conclut quand même par `OK`.
    ///
    /// `BODY[]` est un `nstring` (RFC 3501 §9) : un serveur dont le stockage est abîmé répond
    /// `NIL`, une chaîne vide, ou rien du tout pour cet UID.
    OmitsBody {
        /// L'UID visé.
        uid: u32,
        /// Ce qui part à la place.
        how: Omission,
        /// Vrai pour une seule fois : la demande suivante est servie normalement.
        once: bool,
    },

    /// Refuse par un `NO` tout `UID FETCH` de corps qui porte sur ce message, à chaque fois. Les
    /// messages qui le précèdent dans l'ensemble sont rendus avant le refus.
    RefusesFetchOf {
        /// L'UID visé.
        uid: u32,
        /// Le texte du refus, après `NO`.
        text: String,
    },

    /// Ne dit rien de ce message dans un `UID FETCH` qui ne demande pas de corps, et conclut par `OK`
    /// — un index du serveur en retard sur son stockage. `UID SEARCH UID` le trouve toujours.
    ForgetsInFetch {
        /// L'UID visé.
        uid: u32,
    },

    /// [`Fault::RefusesMailbox`], avec un refus qui dit ce texte : un vrai serveur y cite la boîte.
    RefusesMailboxSaying {
        /// Le nom de la boîte, tel que le client l'envoie.
        name: String,
        /// Le texte du refus, après `NO`.
        text: String,
    },

    /// Rend ce corps en **chaîne citée** au lieu d'un littéral — l'autre forme d'un `nstring`.
    /// Un corps qui porte une fin de ligne ne peut pas l'être et reste un littéral.
    QuotesBody {
        /// L'UID visé.
        uid: u32,
    },

    /// Écrit les noms de `LIST` et de `STATUS` en littéral `{n}` : un nom y est un `astring`.
    ListsNamesAsLiterals,

    /// Annonce ce `HIGHESTMODSEQ`, quoi que contiennent les boîtes — ce que fait un serveur dont
    /// les index ont été reconstruits, y compris **en reculant**.
    AnnouncesModseq {
        /// La valeur annoncée.
        value: u64,
    },
}

/// Ce que rend [`Fault::OmitsBody`] à la place du corps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Omission {
    /// `BODY[] NIL`.
    Nil,
    /// `BODY[] ""`.
    Empty,
    /// Aucune réponse pour cet UID.
    Absent,
}

/// Ce que le serveur annonce et ce qu'il fait.
#[derive(Debug, Clone)]
pub struct Config {
    /// Les boîtes servies.
    pub mailboxes: Vec<Mailbox>,
    /// L'identifiant attendu par `LOGIN`.
    pub username: String,
    /// Le mot de passe attendu par `LOGIN`.
    pub password: String,
    /// Vrai pour annoncer et honorer `CONDSTORE`.
    pub condstore: bool,
    /// Vrai pour annoncer et honorer `QRESYNC`.
    ///
    /// ## Pourquoi c'est un drapeau distinct de `condstore`
    ///
    /// La RFC 7162 dit que `QRESYNC` implique `CONDSTORE`, pas l'inverse. Un serveur qui
    /// suit les `MODSEQ` sans savoir rejouer les purges existe — c'est le cas majoritaire —
    /// et le chemin de repli par balayage doit rester testable pour lui.
    pub qresync: bool,
    /// Le jeton d'accès attendu par `AUTHENTICATE XOAUTH2`.
    ///
    /// `None` : le serveur n'annonce pas `AUTH=XOAUTH2` et refuse la commande. C'est le cas
    /// d'un serveur qui ne connaît que le mot de passe, et un client doit le voir avant
    /// d'essayer.
    pub access_token: Option<String>,
    /// Vrai pour annoncer `SASL-IR`.
    ///
    /// ## Pourquoi c'est configurable
    ///
    /// Avec `SASL-IR`, la réponse initiale tient dans la commande. Sans, il faut un
    /// aller-retour de continuation — et **c'est le chemin qu'un client oublie d'écrire**,
    /// parce que Google annonce `SASL-IR` et que tout marche jusqu'au serveur qui ne
    /// l'annonce pas.
    pub sasl_ir: bool,
    /// Vrai pour annoncer `LIST-EXTENDED` et `LIST-STATUS`, et honorer le `RETURN (STATUS …)`.
    ///
    /// ## Pourquoi c'est configurable
    ///
    /// Les cinq serveurs du corpus réel l'annoncent tous — mesuré le 2026-09-08. C'est
    /// précisément pourquoi le serveur qui ne l'annonce pas doit exister ici : sans lui, le
    /// chemin dossier par dossier ne serait plus jamais exercé, et il resterait celui de tout
    /// serveur plus ancien.
    pub list_status: bool,
    /// Vrai pour annoncer et honorer `IDLE` (RFC 2177).
    pub idle: bool,
    /// Ce que le serveur annonce dès qu'un client se met en `IDLE`.
    ///
    /// ## Pourquoi l'événement est immédiat et non différé
    ///
    /// Un serveur de test qui attendrait N millisecondes avant de parler demanderait un fil de
    /// plus, ou un délai de lecture sur sa propre session — donc du temps réel dans une suite
    /// de tests, ce qui les rend lents et intermittents. Ce que le client doit savoir faire ne
    /// dépend pas du délai : lire l'événement, sortir de l'`IDLE` par un `DONE`, et moissonner.
    ///
    /// Le cas « le serveur se tait » a sa panne à lui, [`Fault::IdleStaysSilent`], et c'est
    /// celle qui exerce l'attente par tranches.
    pub idle_announces: Option<String>,
    /// Vrai pour annoncer et honorer `UIDPLUS` (RFC 4315) : `UID EXPUNGE` et `COPYUID`.
    ///
    /// Annoncé en dur jusqu'au déplacement côté serveur, sans être servi. Configurable parce que
    /// le repli sans `MOVE` en dépend, et qu'un serveur qui n'a ni l'un ni l'autre doit exister
    /// ici : c'est celui où le client doit **refuser** plutôt que de purger à l'aveugle.
    pub uidplus: bool,
    /// Vrai pour annoncer et honorer `MOVE` (RFC 6851).
    pub move_ext: bool,
    /// Annonce `X-GM-EXT-1`, comme Gmail — qui range lui-même ce qu'on envoie par son SMTP, et
    /// dont les dossiers sont des étiquettes.
    pub gmail: bool,
    /// Les pannes à provoquer.
    pub faults: Vec<Fault>,
}

impl Config {
    /// Une configuration correcte : une `INBOX` de trois messages, `CONDSTORE` actif.
    #[must_use]
    pub fn with_inbox() -> Self {
        Self {
            mailboxes: vec![Mailbox::new(
                "INBOX",
                1_000,
                vec![
                    Message::simple(1, "facture"),
                    Message::simple(2, "devis"),
                    Message::simple(3, "relance"),
                ],
            )],
            username: "marie@exemple.fr".to_owned(),
            password: "secret".to_owned(),
            condstore: true,
            qresync: false,
            access_token: None,
            sasl_ir: true,
            list_status: true,
            idle: true,
            idle_announces: None,
            uidplus: true,
            move_ext: false,
            gmail: false,
            faults: Vec::new(),
        }
    }

    /// Avec `MOVE` : un déplacement est une commande, atomique, sans purge.
    #[must_use]
    pub fn with_move(mut self) -> Self {
        self.move_ext = true;
        self
    }

    /// Sans `UIDPLUS` : ni `UID EXPUNGE`, ni `COPYUID`.
    #[must_use]
    pub fn without_uidplus(mut self) -> Self {
        self.uidplus = false;
        self
    }

    /// Un serveur qui annonce `X-GM-EXT-1`, comme Gmail.
    #[must_use]
    pub fn as_gmail(mut self) -> Self {
        self.gmail = true;
        self
    }

    /// La même, sans `CONDSTORE` : c'est le serveur qui force le chemin de repli.
    #[must_use]
    pub fn without_condstore() -> Self {
        Self {
            condstore: false,
            ..Self::with_inbox()
        }
    }

    /// La même, avec `QRESYNC` : les purges arrivent en `VANISHED`, sans balayage.
    #[must_use]
    pub fn with_qresync() -> Self {
        Self {
            condstore: true,
            qresync: true,
            ..Self::with_inbox()
        }
    }

    /// Un serveur qui n'accepte que `XOAUTH2`, avec ce jeton d'accès.
    ///
    /// Le mot de passe reste configuré mais `LOGIN` sera refusé : c'est ce que fait Google
    /// depuis qu'il a retiré l'authentification par mot de passe. Un client qui essaierait
    /// `LOGIN` doit le découvrir ici, pas en production.
    #[must_use]
    pub fn with_oauth(token: &str) -> Self {
        Self {
            access_token: Some(token.to_owned()),
            ..Self::with_inbox()
        }
    }

    /// Sans `SASL-IR` : la réponse initiale doit passer par une continuation.
    #[must_use]
    pub fn without_sasl_ir(mut self) -> Self {
        self.sasl_ir = false;
        self
    }

    /// Sans `LIST-STATUS` : chaque dossier coûte son `EXAMINE`, comme avant la RFC 5819.
    #[must_use]
    pub fn without_list_status(mut self) -> Self {
        self.list_status = false;
        self
    }

    /// Sans `IDLE` : le courrier n'arrive que si on le demande.
    #[must_use]
    pub fn without_idle(mut self) -> Self {
        self.idle = false;
        self
    }

    /// Un serveur qui annonce cette ligne dès qu'un client se met en `IDLE`.
    #[must_use]
    pub fn announcing_on_idle(mut self, line: &str) -> Self {
        self.idle_announces = Some(line.to_owned());
        self
    }

    /// Ajoute une panne.
    #[must_use]
    pub fn with_fault(mut self, fault: Fault) -> Self {
        self.faults.push(fault);
        self
    }

    /// Remplace les boîtes.
    #[must_use]
    pub fn with_mailboxes(mut self, mailboxes: Vec<Mailbox>) -> Self {
        self.mailboxes = mailboxes;
        self
    }

    /// Le `HIGHESTMODSEQ` **annoncé** pour une boîte : le sien, sauf sous
    /// [`Fault::AnnouncesModseq`].
    pub(crate) fn announced_modseq(&self, mailbox: &Mailbox) -> u64 {
        self.faults
            .iter()
            .find_map(|it| match it {
                Fault::AnnouncesModseq { value } => Some(*value),
                _ => None,
            })
            .unwrap_or_else(|| mailbox.highest_modseq())
    }

    /// Vrai si cette panne est demandée.
    pub(crate) fn has(&self, fault: &Fault) -> bool {
        self.faults.contains(fault)
    }

    /// La première panne qui satisfait le prédicat.
    pub(crate) fn find(&self, mut pick: impl FnMut(&Fault) -> bool) -> Option<&Fault> {
        self.faults.iter().find(|it| pick(it))
    }
}

/// L'état mutable partagé par les connexions.
///
/// Une seule chose y mute pour l'instant, et elle a une raison d'être :
/// [`Fault::UidvalidityChangesOnSelect`] doit rendre une valeur **différente à chaque
/// `SELECT`**, ce qu'un état immuable ne peut pas exprimer.
#[derive(Debug)]
pub(crate) struct State {
    pub(crate) config: Config,
    /// Le nombre de `SELECT` servis, pour faire dériver `UIDVALIDITY`.
    pub(crate) selects: u32,
    /// Les commandes reçues, dans l'ordre, sans étiquette — voir [`Server::commands`].
    pub(crate) log: Vec<String>,
    /// La validité de la prochaine boîte créée par `CREATE`.
    pub(crate) next_validity: u32,
}

/// Un serveur en écoute sur le bouclage.
///
/// L'arrêter est un `drop`. Ce qui rend ça sûr est décrit sur [`Server::drop`].
#[derive(Debug)]
pub struct Server {
    address: SocketAddr,
    stopping: Arc<AtomicBool>,
    state: Arc<Mutex<State>>,
}

impl Server {
    /// Démarre le serveur sur un port éphémère du bouclage.
    ///
    /// # Errors
    ///
    /// L'erreur d'`io` si le socket ne peut pas être ouvert. **Jamais de panique** : un test
    /// qui n'arrive pas à monter son serveur doit échouer sur un message, pas sur un
    /// `unwrap`.
    pub fn start(config: Config) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let address = listener.local_addr()?;
        let stopping = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(State {
            config,
            selects: 0,
            log: Vec::new(),
            next_validity: 7_000,
        }));

        let flag = Arc::clone(&stopping);
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            let state = shared;
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                let state = Arc::clone(&state);
                // **Un fil par connexion.** Servir en série est le défaut qui a bloqué le
                // harnais du critère 8 pendant une exécution entière : un client qui ouvre et
                // attend retient la boucle pour tout le monde.
                std::thread::spawn(move || {
                    if let Err(error) = session::serve(stream, &state) {
                        // Un client qui raccroche au milieu est le comportement **attendu**
                        // de plusieurs pannes. Ça se trace, ça ne se signale pas.
                        tracing::debug!(%error, "session mailfake terminée");
                    }
                });
            }
        });

        tracing::debug!(%address, "mailfake en écoute");
        Ok(Self {
            address,
            stopping,
            state,
        })
    }

    /// L'adresse à donner au client.
    #[must_use]
    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    /// Les commandes reçues, toutes connexions confondues, dans l'ordre d'arrivée.
    ///
    /// Le nom en majuscules suivi des arguments tels que reçus, **sans l'étiquette** : `UID COPY
    /// 3 "Trash"`, `EXPUNGE`. Un `UID EXPUNGE` ne peut donc jamais passer pour un `EXPUNGE` nu.
    ///
    /// **Les arguments de `LOGIN` et `AUTHENTICATE` sont masqués** au point d'écriture : un
    /// journal de test finit dans la sortie d'un échec, et un mot de passe de test y est une
    /// mauvaise habitude qui se recopie.
    ///
    /// ## Pourquoi un journal
    ///
    /// Le déplacement côté serveur a des règles qui portent sur ce qui **n'est pas** envoyé —
    /// jamais `EXPUNGE`, jamais `CLOSE`, jamais un second `COPY`. Un état final correct ne le
    /// prouve pas : il faut lire ce que le serveur a reçu.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        session::lock(&self.state).log.clone()
    }

    /// L'état d'une boîte **chez le serveur**, au moment de l'appel.
    ///
    /// Pour regarder le résultat d'une écriture là où il compte, plutôt que de le déduire d'une
    /// seconde moisson — qui le relirait par le code même qu'on cherche à vérifier.
    #[must_use]
    pub fn mailbox(&self, name: &str) -> Option<Mailbox> {
        session::lock(&self.state)
            .config
            .mailboxes
            .iter()
            .find(|it| it.name == name.as_bytes())
            .cloned()
    }
}

impl Drop for Server {
    /// Arrête la boucle d'acceptation.
    ///
    /// `TcpListener::accept` bloque, donc lever un drapeau ne suffit pas : il faut réveiller
    /// le fil. Une connexion vers soi-même le fait, et la première chose que le fil regarde
    /// en sortant d'`accept` est le drapeau — il rend la main sans servir cette connexion.
    ///
    /// L'échec est ignoré, et il le faut : si le socket est déjà fermé, il n'y a rien à
    /// réveiller, et paniquer dans un `drop` masquerait l'échec du test qui l'a déclenché.
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn uidnext_is_one_past_the_highest_uid() {
        let mailbox = Mailbox::new(
            "INBOX",
            1,
            vec![Message::simple(3, "a"), Message::simple(9, "b")],
        );
        assert_eq!(mailbox.uidnext(), 10);
    }

    #[test]
    fn an_empty_mailbox_still_has_a_uidnext() {
        // Un `UIDNEXT` de zéro n'existe pas : les UID commencent à 1.
        assert_eq!(Mailbox::new("Vide", 1, Vec::new()).uidnext(), 1);
    }

    #[test]
    fn uidnext_does_not_overflow_on_the_last_possible_uid() {
        // Un serveur peut légitimement servir l'UID maximal. Additionner sans saturation
        // paniquerait en debug, dans le serveur de test — soit exactement là où un test
        // deviendrait illisible.
        let mailbox = Mailbox::new("INBOX", 1, vec![Message::simple(u32::MAX, "a")]);
        assert_eq!(mailbox.uidnext(), u32::MAX);
    }

    #[test]
    fn a_mailbox_name_may_be_invalid_utf8() {
        // Ce que `Vec<u8>` autorise et qu'une `String` interdirait.
        let mailbox = Mailbox {
            name: vec![0x49, 0x26, 0xFF, 0xFE],
            ..Mailbox::new("x", 1, Vec::new())
        };
        assert!(String::from_utf8(mailbox.name.clone()).is_err());
    }
}
